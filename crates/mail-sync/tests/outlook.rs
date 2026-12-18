//! 对着本地模拟服务走完整流程：浏览器登录（PKCE）→ 首次同步 → 无变化 → 新邮件与删除 → 令牌过期后自动刷新。

use mail_store::Store;
mod support;
use mail_sync::maildir::sync_outlook_to_dir;
use mail_sync::oauth::{OutlookConfig, begin_login};
use mail_sync::outlook::OutlookClient;
use mock_servers::{CLIENT_ID, Mailbox, graph};
use std::time::Duration;
use support::read_messages;

fn agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .http_status_as_error(false)
        .build()
        .into()
}

#[test]
fn outlook_login_and_incremental_sync() {
    let mailbox = Mailbox::new("lin@example.com", "Lin Chen");
    let samples = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../samples");
    let loaded = mailbox.load_dir(&samples).unwrap();
    let mock = graph::start(mailbox.clone(), "127.0.0.1:0").unwrap();
    let config = OutlookConfig::with_base(&mock.base_url, &mock.base_url, CLIENT_ID);

    // 登录：另一个线程扮演浏览器，打开授权页并跟随跳转回到本机回调。
    let login = begin_login(&config).unwrap();
    let url = login.authorize_url.clone();
    let browser = std::thread::spawn(move || {
        let mut res = agent().get(&url).call().unwrap();
        (
            res.status().as_u16(),
            res.body_mut().read_to_string().unwrap(),
        )
    });
    let tokens = login.finish(&config, Duration::from_secs(10)).unwrap();
    let (status, page) = browser.join().unwrap();
    assert_eq!(status, 200);
    assert!(page.contains("Signed in"));

    // 没有“存档”文件夹的邮箱照常同步其余文件夹。
    agent()
        .post(&format!("{}/mock/hide-folder/archive", mock.base_url))
        .send_empty()
        .unwrap();
    let mut client = OutlookClient::new(config, tokens).with_page_size(3);
    assert_eq!(
        client.me().unwrap(),
        ("Lin Chen".to_string(), "lin@example.com".to_string())
    );

    // 首次同步：收件箱和已发送里的全部邮件。
    let dir = tempfile::tempdir().unwrap();
    let interrupted = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        mail_sync::maildir::sync_outlook_with_progress(&mut client, dir.path(), &mut |count| {
            if count == 4 {
                panic!("模拟第二页下载中断");
            }
        })
        .unwrap();
    }));
    assert!(interrupted.is_err());
    assert_eq!(read_messages(dir.path()).len(), 3);
    let partial = Store::open(dir.path())
        .unwrap()
        .begin_folder()
        .unwrap()
        .state;
    assert!(partial.graph_next_links.contains_key("inbox"));
    assert!(!partial.delta_links.contains_key("inbox"));
    let stats = sync_outlook_to_dir(&mut client, dir.path()).unwrap();
    assert_eq!(stats.downloaded, loaded - 3);
    assert_eq!(read_messages(dir.path()).len(), loaded);
    let state = Store::open(dir.path())
        .unwrap()
        .begin_folder()
        .unwrap()
        .state;
    assert_eq!(
        state.delta_links.len(),
        mail_sync::maildir::OUTLOOK_FOLDERS.len() - 1
    );
    assert!(!state.delta_links.contains_key("archive"));

    // 下载的邮件可以解析，并能按人归组。
    let emails: Vec<_> = read_messages(dir.path())
        .iter()
        .map(|(_, raw)| mail_core::Email::parse(raw).unwrap())
        .collect();
    assert_eq!(emails.len(), loaded);

    // 没有变化时不下载。
    let dir = support::legacy_copy(dir.path(), &state);
    assert_eq!(
        sync_outlook_to_dir(&mut client, dir.path())
            .unwrap()
            .downloaded,
        0
    );

    // 归档、垃圾邮件和已删除的未读状态：旧检查点没有，同步时补上；之后随增量同步更新。
    let filed_unread = || -> std::collections::BTreeSet<String> {
        mail_store::filed_unread(dir.path())
            .unwrap()
            .into_values()
            .flatten()
            .collect()
    };
    assert!(filed_unread().is_empty());
    let junk_n = mailbox
        .deliver(b"From: spam@example.com\r\nTo: lin@example.com\r\nSubject: Win\r\nDate: Sun, 15 Mar 2026 09:00:00 +0000\r\nMessage-ID: <win@x>\r\n\r\nhi".to_vec())
        .unwrap();
    assert!(mailbox.relocate(junk_n, mock_servers::Folder::Junk));
    assert!(mailbox.set_seen(junk_n, false));
    sync_outlook_to_dir(&mut client, dir.path()).unwrap();
    let junk = mailbox
        .snapshot()
        .0
        .into_iter()
        .find(|m| m.n == junk_n)
        .unwrap();
    let expected: std::collections::BTreeSet<String> = mailbox
        .snapshot()
        .0
        .iter()
        .filter(|m| {
            matches!(
                m.folder,
                mock_servers::Folder::Archive
                    | mock_servers::Folder::Junk
                    | mock_servers::Folder::Trash
            ) && !m.seen
                && !m.deleted
        })
        .map(|m| format!("{}.eml", m.graph_id()))
        .collect();
    assert_eq!(
        expected,
        std::collections::BTreeSet::from([format!("{}.eml", junk.graph_id())])
    );
    assert_eq!(filed_unread(), expected);
    mailbox.set_seen(junk.n, true);
    sync_outlook_to_dir(&mut client, dir.path()).unwrap();
    assert!(filed_unread().is_empty());
    // 删掉的未读邮件不再留在未读记录中。
    mailbox.set_seen(junk.n, false);
    sync_outlook_to_dir(&mut client, dir.path()).unwrap();
    assert_eq!(filed_unread().len(), 1);
    assert!(mailbox.delete(junk.n));
    sync_outlook_to_dir(&mut client, dir.path()).unwrap();
    assert!(filed_unread().is_empty());

    let inbox = mailbox
        .snapshot()
        .0
        .into_iter()
        .find(|m| m.folder == mock_servers::Folder::Inbox && !m.seen)
        .unwrap();
    let key = format!("{}.eml", inbox.graph_id());
    assert!(mail_store::inbox_unread(dir.path()).unwrap().contains(&key));
    client.mark_read(&inbox.graph_id()).unwrap();
    assert!(
        mailbox
            .snapshot()
            .0
            .iter()
            .find(|m| m.n == inbox.n)
            .unwrap()
            .seen
    );
    sync_outlook_to_dir(&mut client, dir.path()).unwrap();
    assert!(!mail_store::inbox_unread(dir.path()).unwrap().contains(&key));
    // 标回未读：服务商确认它在收件箱中。
    assert!(client.set_read(&inbox.graph_id(), false).unwrap());
    let seen = |n| mailbox.snapshot().0.iter().find(|m| m.n == n).unwrap().seen;
    assert!(!seen(inbox.n));
    assert!(client.set_read(&inbox.graph_id(), true).unwrap());
    assert!(seen(inbox.n));
    if let Some(other) = mailbox
        .snapshot()
        .0
        .into_iter()
        .find(|m| m.folder != mock_servers::Folder::Inbox && !m.deleted)
    {
        assert!(!client.set_read(&other.graph_id(), other.seen).unwrap());
    }
    mailbox.set_seen(inbox.n, false);
    sync_outlook_to_dir(&mut client, dir.path()).unwrap();
    assert!(mail_store::inbox_unread(dir.path()).unwrap().contains(&key));

    // 旗标：在其他设备上加的旗标随增量同步记下；在这里加上或去掉旗标由服务商确认。
    let flagged = |dir: &std::path::Path| mail_store::flagged(dir).unwrap();
    assert!(flagged(dir.path()).is_empty());
    assert!(mailbox.set_flagged(inbox.n, true));
    sync_outlook_to_dir(&mut client, dir.path()).unwrap();
    assert!(flagged(dir.path()).contains(&key));
    assert_eq!(client.set_flagged(&inbox.graph_id(), false).unwrap(), None);
    let is_flagged = |n| {
        mailbox
            .snapshot()
            .0
            .iter()
            .find(|m| m.n == n)
            .unwrap()
            .flagged
    };
    assert!(!is_flagged(inbox.n));
    sync_outlook_to_dir(&mut client, dir.path()).unwrap();
    assert!(flagged(dir.path()).is_empty());
    assert_eq!(
        client.set_flagged(&inbox.graph_id(), true).unwrap(),
        Some("inbox")
    );
    assert!(is_flagged(inbox.n));
    // 旧检查点没有旗标记录：下次同步先列出已加旗标的邮件。
    let mut store = Store::open(dir.path()).unwrap();
    let mut update = store.begin_folder().unwrap();
    update.state.flagged.clear();
    update.commit().unwrap();
    drop(store);
    sync_outlook_to_dir(&mut client, dir.path()).unwrap();
    assert_eq!(
        flagged(dir.path()),
        std::collections::BTreeSet::from([key.clone()])
    );
    let state = Store::open(dir.path())
        .unwrap()
        .begin_folder()
        .unwrap()
        .state;
    assert!(state.flagged.contains_key("sentitems"));

    // 来了一封新邮件，删了一封旧邮件。
    let a = agent();
    a.post(&format!("{}/mock/deliver", mock.base_url))
        .send(&b"From: carol@example.com\r\nTo: lin@example.com\r\nSubject: Hello again\r\nDate: Sun, 15 Mar 2026 09:00:00 +0000\r\nMessage-ID: <again@x>\r\n\r\nhi"[..])
        .unwrap();
    a.post(&format!("{}/mock/delete/AAMkAG00000001", mock.base_url))
        .send_empty()
        .unwrap();
    let stats = sync_outlook_to_dir(&mut client, dir.path()).unwrap();
    assert_eq!((stats.downloaded, stats.removed), (1, 1));
    assert_eq!(read_messages(dir.path()).len(), loaded);
    assert!(
        read_messages(dir.path())
            .iter()
            .all(|(key, _)| key != "AAMkAG00000001.eml")
    );

    // 访问令牌失效：客户端用刷新令牌换新令牌后继续同步。
    let before = client.tokens().clone();
    a.post(&format!("{}/mock/expire-tokens", mock.base_url))
        .send_empty()
        .unwrap();
    a.post(&format!("{}/mock/deliver", mock.base_url))
        .send(&b"From: dan@example.com\r\nTo: lin@example.com\r\nSubject: After refresh\r\nMessage-ID: <after@x>\r\n\r\nhi"[..])
        .unwrap();
    let stats = sync_outlook_to_dir(&mut client, dir.path()).unwrap();
    assert_eq!(stats.downloaded, 1);
    assert_ne!(client.tokens().access_token, before.access_token);
    assert_ne!(client.tokens().refresh_token, before.refresh_token);
}

#[test]
fn forged_callback_state_is_rejected() {
    let mock = graph::start(Mailbox::new("lin@example.com", "Lin"), "127.0.0.1:0").unwrap();
    let config = OutlookConfig::with_base(&mock.base_url, &mock.base_url, CLIENT_ID);
    let login = begin_login(&config).unwrap();
    let callback = format!("{}?code=stolen&state=forged", login.redirect_uri);
    let attacker = std::thread::spawn(move || {
        let _ = agent().get(&callback).call();
    });
    let err = login.finish(&config, Duration::from_secs(10)).unwrap_err();
    attacker.join().unwrap();
    assert!(err.to_string().contains("state"), "{err}");
}
