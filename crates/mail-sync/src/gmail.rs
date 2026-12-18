//! Gmail：IMAP 收信同步与 SMTP 发信（应用专用密码登录）。
//!
//! 对外是同步接口，内部用一个单线程运行时驱动 async-imap，适合在后台线程中调用。
//!
//! Gmail 的特点与处理方式：
//! - 按 SPECIAL-USE 标记找到收件箱、已发送（\Sent）和草稿（\Drafts），不同步“所有邮件”，避免重复下载；
//! - 同一封邮件可能同时在多个文件夹里，用 `X-GM-MSGID` 作为存储键去重；
//! - 按 UID 增量同步，`UIDVALIDITY` 变化时重新同步该文件夹；
//! - 发信后 Gmail 会自动存入“已发送”，客户端不再另存。

use crate::SyncError;
use crate::compose::{ReplyDraft, build_reply};
use crate::idle_timeout::{IdleTimeout, within};
use crate::maildir::SyncStats;
use crate::send::{SendReport, SendStatus};
use async_imap::types::NameAttribute;
use async_imap::{Client, Session};
use futures_util::{StreamExt, TryStreamExt};
use mail_store::drafts::{self, ImapReplacement};
use mail_store::{FolderCounts, ImapFolderState, SpecialFolder, Store};
use std::collections::{BTreeMap, HashSet};
use std::path::Path;
use std::sync::Arc;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpStream;

/// Gmail 账号的连接配置。
#[derive(Debug, Clone)]
pub struct GmailConfig {
    pub imap_host: String,
    pub imap_port: u16,
    pub smtp_host: String,
    pub smtp_port: u16,
    /// 是否使用 TLS。真实 Gmail 必须为真；只有本机模拟服务可以为假。
    pub tls: bool,
    pub user: String,
    pub app_password: String,
    pub(crate) google_tokens: Option<crate::oauth::Tokens>,
    /// 只同步最近多少天的邮件；为空时同步全部。
    pub since_days: Option<u32>,
    /// 发送结果不明时，到“已发送”核对前的等待时间（Gmail 保存已发送需要一点时间）。
    pub verify_delay: std::time::Duration,
}

impl GmailConfig {
    /// 真实 Gmail：IMAP 993、SMTP 465，均为 TLS；默认同步最近 90 天。
    pub fn gmail(user: &str, app_password: &str) -> Self {
        Self {
            imap_host: "imap.gmail.com".into(),
            imap_port: 993,
            smtp_host: "smtp.gmail.com".into(),
            smtp_port: 465,
            tls: true,
            user: user.into(),
            app_password: app_password.into(),
            google_tokens: None,
            since_days: Some(90),
            verify_delay: std::time::Duration::from_secs(2),
        }
    }

    /// 本机模拟服务（明文）。
    pub fn plain(
        host: &str,
        imap_port: u16,
        smtp_port: u16,
        user: &str,
        app_password: &str,
    ) -> Self {
        Self {
            imap_host: host.into(),
            imap_port,
            smtp_host: host.into(),
            smtp_port,
            tls: false,
            user: user.into(),
            app_password: app_password.into(),
            google_tokens: None,
            since_days: None,
            verify_delay: std::time::Duration::ZERO,
        }
    }
}

fn runtime() -> Result<tokio::runtime::Runtime, SyncError> {
    Ok(tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?)
}

fn imap_err(e: impl std::fmt::Display) -> SyncError {
    SyncError::Protocol(format!("IMAP：{e}"))
}

/// 沿用旧目录的逻辑键：有 X-GM-MSGID 时用它（跨文件夹去重），否则用文件夹 + UIDVALIDITY + UID。
fn file_name(gm_msgid: Option<u64>, folder: &str, uid_validity: u32, uid: u32) -> String {
    match gm_msgid {
        Some(id) => format!("gm-{id}.eml"),
        None => {
            let safe: String = folder
                .chars()
                .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
                .collect();
            format!("imap-{safe}-{uid_validity}-{uid}.eml")
        }
    }
}

/// `SINCE` 搜索使用的日期，如 `1-Mar-2026`。
fn since_date(days: u32) -> String {
    let date = (time::OffsetDateTime::now_utc() - time::Duration::days(days as i64)).date();
    let month: String = date.month().to_string().chars().take(3).collect();
    format!("{}-{month}-{}", date.day(), date.year())
}

/// 同步 Gmail 的收件箱、已发送和草稿到 `dir` 下的 SQLite 邮箱。
pub fn sync_gmail_to_dir(config: &GmailConfig, dir: &Path) -> Result<SyncStats, SyncError> {
    sync_gmail_with_progress(config, dir, &mut |_| {})
}

pub fn sync_gmail_with_progress(
    config: &GmailConfig,
    dir: &Path,
    progress: &mut dyn FnMut(usize),
) -> Result<SyncStats, SyncError> {
    std::fs::create_dir_all(dir)?;
    runtime()?.block_on(sync_session(config, dir, false, progress))
}

trait ImapIo: AsyncRead + AsyncWrite + Unpin + std::fmt::Debug + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + std::fmt::Debug + Send> ImapIo for T {}
type GmailSession = Session<Box<dyn ImapIo>>;

struct Xoauth2<'a> {
    user: &'a str,
    token: &'a str,
}

impl async_imap::Authenticator for Xoauth2<'_> {
    type Response = String;

    fn process(&mut self, challenge: &[u8]) -> String {
        if challenge.is_empty() {
            format!("user={}\x01auth=Bearer {}\x01\x01", self.user, self.token)
        } else {
            String::new()
        }
    }
}

/// 连接（DNS、TCP、TLS 握手）最长等待时间。
const CONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);
/// 连接上之后，服务器多久没有任何回应就认为连接已断（Gmail 在大邮箱里搜索也远用不了这么久）。
const IDLE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);

async fn login(config: &GmailConfig) -> Result<GmailSession, SyncError> {
    let stream: Box<dyn ImapIo> = within(CONNECT_TIMEOUT, async {
        let tcp = TcpStream::connect((config.imap_host.as_str(), config.imap_port)).await?;
        Ok::<Box<dyn ImapIo>, SyncError>(if config.tls {
            Box::new(IdleTimeout::new(
                tls_connect(&config.imap_host, tcp).await?,
                IDLE_TIMEOUT,
            ))
        } else {
            Box::new(IdleTimeout::new(tcp, IDLE_TIMEOUT))
        })
    })
    .await?;
    let mut client = Client::new(stream);
    let _ = client.read_response().await;
    if let Some(tokens) = &config.google_tokens {
        return client
            .authenticate(
                "XOAUTH2",
                Xoauth2 {
                    user: &config.user,
                    token: &tokens.access_token,
                },
            )
            .await
            .map_err(|_| {
                SyncError::Auth(
                    mail_core::i18n::tr(
                        "Gmail 拒绝了登录，请重新连接 Google",
                        "Gmail refused sign-in. Reconnect Google in Mail accounts",
                    )
                    .into(),
                )
            });
    }
    client
        .login(&config.user, &config.app_password)
        .await
        .map_err(|(e, _)| {
            SyncError::Auth(mail_core::t!(
                "请检查 Gmail 地址和应用专用密码（{e}）",
                "Check the Gmail address and app password ({e})"
            ))
        })
}

async fn tls_connect(
    host: &str,
    tcp: TcpStream,
) -> Result<tokio_rustls::client::TlsStream<TcpStream>, SyncError> {
    let mut roots = tokio_rustls::rustls::RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    let config = tokio_rustls::rustls::ClientConfig::builder_with_provider(Arc::new(
        tokio_rustls::rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .map_err(|e| SyncError::Network(e.to_string()))?
    .with_root_certificates(roots)
    .with_no_client_auth();
    let name = tokio_rustls::rustls::pki_types::ServerName::try_from(host.to_string())
        .map_err(|e| SyncError::Network(e.to_string()))?;
    tokio_rustls::TlsConnector::from(Arc::new(config))
        .connect(name, tcp)
        .await
        .map_err(|e| {
            SyncError::Network(mail_core::t!(
                "TLS 握手失败：{e}",
                "TLS handshake failed: {e}"
            ))
        })
}

/// 按 SPECIAL-USE 找到的文件夹。
#[derive(Debug, Default)]
struct Folders {
    inbox: String,
    sent: Option<String>,
    drafts: Option<String>,
    /// “所有邮件”：归档的邮件在这里按 `X-GM-RAW` 筛出。
    all: Option<String>,
    junk: Option<String>,
    trash: Option<String>,
}

impl Folders {
    fn special(&self, folder: SpecialFolder) -> Option<&str> {
        match folder {
            SpecialFolder::Archive => self.all.as_deref(),
            SpecialFolder::Junk => self.junk.as_deref(),
            SpecialFolder::Trash => self.trash.as_deref(),
        }
    }
}

/// “所有邮件”中不在收件箱、已发送和草稿中的邮件，即 Gmail 网页版里“归档”的邮件。
const ARCHIVE_QUERY: &str = "X-GM-RAW \"-in:inbox -in:sent -in:drafts -in:chats\"";

async fn folders(session: &mut GmailSession) -> Result<Folders, SyncError> {
    let mut found = Folders {
        inbox: "INBOX".to_string(),
        ..Default::default()
    };
    let mut names = session.list(None, Some("*")).await.map_err(imap_err)?;
    while let Some(name) = names.next().await {
        let name = name.map_err(imap_err)?;
        for attr in name.attributes() {
            let slot = match attr {
                NameAttribute::Sent => &mut found.sent,
                NameAttribute::Drafts => &mut found.drafts,
                NameAttribute::All => &mut found.all,
                NameAttribute::Junk => &mut found.junk,
                NameAttribute::Trash => &mut found.trash,
                _ => continue,
            };
            *slot = Some(name.name().to_string());
        }
        if name.name().eq_ignore_ascii_case("INBOX") {
            found.inbox = name.name().to_string();
        }
    }
    Ok(found)
}

async fn sync_session(
    config: &GmailConfig,
    dir: &Path,
    resume: bool,
    progress: &mut dyn FnMut(usize),
) -> Result<SyncStats, SyncError> {
    let mut session = login(config).await?;
    let found = folders(&mut session).await?;
    let drafts = found.drafts.clone();
    // 先同步组成按人列表的三个文件夹，再同步文件夹区。
    let folders: Vec<(String, Option<SpecialFolder>)> = std::iter::once(found.inbox.clone())
        .chain(found.sent.clone())
        .chain(found.drafts.clone())
        .map(|name| (name, None))
        .chain(
            SpecialFolder::ALL
                .into_iter()
                .filter_map(|s| found.special(s).map(|name| (name.to_owned(), Some(s)))),
        )
        .collect();

    let mut store = Store::open(dir)?;
    store.bind_account("gmail", &config.user)?;
    if resume && let Some(folder) = &drafts {
        recover_replacements(&mut session, config, dir, folder).await?;
    }
    let mut stats = SyncStats::default();
    let query = match config.since_days {
        Some(days) => format!("SINCE {}", since_date(days)),
        None => "ALL".to_string(),
    };

    progress(0);
    // 收件箱、已发送或草稿有变化时，归档的筛选结果也可能变了（例如在网页版归档了一封邮件：
    // “所有邮件”的计数不变，只是收件箱少了一封）。
    let mut people_changed = false;
    for (folder, special) in &folders {
        let mailbox = session.select(folder).await.map_err(imap_err)?;
        let validity = mailbox.uid_validity.unwrap_or(0);
        let counts = mailbox.uid_next.map(|uid_next| FolderCounts {
            uid_next,
            exists: mailbox.exists,
        });
        let mut update = store.begin_folder()?;
        let mut fstate = update.state.imap.remove(folder).unwrap_or_default();
        // 上次完整检查后服务器上的 UIDNEXT 和邮件数都没变：没有新邮件，也没有邮件被移走，
        // 不必重新搜索和比较。收件箱仍要重新读取未读状态（已读在其他设备上可能改过）。
        let unchanged = fstate.uid_validity == validity
            && counts.is_some()
            && fstate.seen == counts
            && !(*special == Some(SpecialFolder::Archive) && people_changed);
        if special.is_none() && !unchanged {
            people_changed = true;
        }
        let is_inbox = folder.eq_ignore_ascii_case("INBOX");
        // 收件箱和已发送记录旗标（星标），旗标可能在其他设备上改过，也要重新读取。
        let tracks_flags = is_inbox || found.sent.as_ref() == Some(folder);
        // 归档、垃圾邮件和已删除也要重新读取未读状态（文件夹图标上的未读小点）。
        if unchanged && !tracks_flags && special.is_none() {
            continue;
        }
        let mut obsolete = HashSet::new();
        if fstate.uid_validity != validity {
            // UID 已失效：丢掉旧记录，重新同步这个文件夹。
            obsolete.extend(fstate.files.into_values());
            fstate = ImapFolderState {
                uid_validity: validity,
                ..Default::default()
            };
        }

        let search = if drafts.as_ref() == Some(folder) {
            "ALL".to_owned()
        } else if *special == Some(SpecialFolder::Archive) {
            format!("{ARCHIVE_QUERY} {query}")
        } else {
            query.clone()
        };
        let current: HashSet<u32> = if unchanged {
            fstate.files.keys().copied().collect()
        } else {
            session.uid_search(&search).await.map_err(imap_err)?
        };
        let mut new: Vec<u32> = current
            .iter()
            .copied()
            .filter(|u| !fstate.files.contains_key(u))
            .collect();
        new.sort_unstable();
        let gone: Vec<u32> = fstate
            .files
            .keys()
            .copied()
            .filter(|u| !current.contains(u))
            .collect();

        let mut chunks = new.chunks(50).peekable();
        while let Some(chunk) = chunks.next() {
            let set = chunk
                .iter()
                .map(u32::to_string)
                .collect::<Vec<_>>()
                .join(",");
            let mut fetches = session
                .uid_fetch(&set, "(UID FLAGS X-GM-MSGID BODY.PEEK[])")
                .await
                .map_err(imap_err)?;
            while let Some(fetch) = fetches.next().await {
                let fetch = fetch.map_err(imap_err)?;
                let (Some(uid), Some(body)) = (fetch.uid, fetch.body()) else {
                    continue;
                };
                let name = file_name(fetch.gmail_msg_id().copied(), folder, validity, uid);
                if update.insert(&name, body)? {
                    stats.downloaded += 1;
                    progress(stats.downloaded);
                }
                if folder.eq_ignore_ascii_case("INBOX") {
                    let unread = update
                        .state
                        .inbox_unread
                        .get_or_insert_with(Default::default);
                    if fetch
                        .flags()
                        .any(|flag| flag == async_imap::types::Flag::Seen)
                    {
                        unread.remove(&name);
                    } else {
                        unread.insert(name.clone());
                    }
                }
                if drafts.as_ref() == Some(folder) {
                    update
                        .state
                        .draft_keys
                        .get_or_insert_with(Default::default)
                        .insert(
                            name.clone(),
                            mail_store::DraftLocation::Gmail {
                                folder: folder.clone(),
                                validity,
                                uid,
                            },
                        );
                }
                fstate.files.insert(uid, name);
            }
            // 正在清理旧 UID 时保留原来的整文件夹事务。
            if chunks.peek().is_some() && obsolete.is_empty() && gone.is_empty() {
                if let Some(special) = special {
                    update
                        .state
                        .filed
                        .insert(*special, fstate.files.values().cloned().collect());
                }
                update.state.imap.insert(folder.clone(), fstate.clone());
                update.commit()?;
                update = store.begin_folder()?;
                if update.state.imap.remove(folder).as_ref() != Some(&fstate) {
                    return Err(SyncError::Protocol(
                        mail_core::i18n::tr(
                            "邮箱同步进度已由另一窗口更新，请重试",
                            "Sync progress was updated by another window. Please try again",
                        )
                        .into(),
                    ));
                }
            }
        }
        for uid in gone {
            if let Some(name) = fstate.files.remove(&uid) {
                obsolete.insert(name);
            }
        }
        if folder.eq_ignore_ascii_case("INBOX") {
            let unseen = session
                .uid_search(format!("UNSEEN {query}"))
                .await
                .map_err(imap_err)?;
            update.state.inbox_unread = Some(
                unseen
                    .iter()
                    .filter_map(|uid| fstate.files.get(uid).cloned())
                    .collect(),
            );
        }
        if let Some(special) = special {
            let unseen = session
                .uid_search(format!("UNSEEN {search}"))
                .await
                .map_err(imap_err)?;
            update.state.filed_unread.insert(
                *special,
                unseen
                    .iter()
                    .filter_map(|uid| fstate.files.get(uid).cloned())
                    .collect(),
            );
        }
        if tracks_flags {
            let flagged = session
                .uid_search(format!("FLAGGED {query}"))
                .await
                .map_err(imap_err)?;
            update.state.flagged.insert(
                folder.clone(),
                flagged
                    .iter()
                    .filter_map(|uid| fstate.files.get(uid).cloned())
                    .collect(),
            );
        }
        if drafts.as_ref() == Some(folder) {
            update.state.draft_keys = Some(
                fstate
                    .files
                    .iter()
                    .map(|(uid, key)| {
                        (
                            key.clone(),
                            mail_store::DraftLocation::Gmail {
                                folder: folder.clone(),
                                validity,
                                uid: *uid,
                            },
                        )
                    })
                    .collect(),
            );
        }
        if let Some(special) = special {
            update
                .state
                .filed
                .insert(*special, fstate.files.values().cloned().collect());
        }
        fstate.seen = counts;
        update.state.imap.insert(folder.clone(), fstate);
        for other in update.state.imap.values() {
            for name in other.files.values() {
                obsolete.remove(name);
            }
        }
        for name in obsolete {
            if update.delete(&name)? {
                stats.removed += 1;
            }
        }
        update.commit()?;
    }
    let _ = session.logout().await;
    Ok(stats)
}

/// 在 Gmail 的“所有邮件”中用 Gmail 搜索语法（`X-GM-RAW`）查找，不含草稿；
/// 取最新的若干封，把本地还没有的下载进邮箱数据库（随即进入全文索引）。
/// 这些邮件不属于任何已同步文件夹的检查点，之后的增量同步不会删除它们。
pub fn search_server_gmail(
    config: &GmailConfig,
    dir: &Path,
    query: &str,
) -> Result<crate::ServerSearch, SyncError> {
    let query = query.trim();
    if query.is_empty() {
        return Ok(Default::default());
    }
    if query.chars().any(char::is_control) {
        return Err(SyncError::Protocol(
            mail_core::i18n::tr(
                "搜索词不能包含控制字符",
                "The search can't contain control characters",
            )
            .into(),
        ));
    }
    runtime()?.block_on(async {
        let mut session = login(config).await?;
        let mut all = None;
        {
            let mut names = session.list(None, Some("*")).await.map_err(imap_err)?;
            while let Some(name) = names.next().await {
                let name = name.map_err(imap_err)?;
                if name
                    .attributes()
                    .iter()
                    .any(|a| matches!(a, NameAttribute::All))
                {
                    all = Some(name.name().to_string());
                }
            }
        }
        let all = all.ok_or_else(|| {
            SyncError::Protocol(
                mail_core::i18n::tr("找不到“所有邮件”文件夹", "Cannot find the All Mail folder")
                    .into(),
            )
        })?;
        if !query.is_ascii() {
            // 非 ASCII 的搜索词需要 UTF8=ACCEPT（RFC 6855）才能放进带引号的字符串。
            session
                .run_command_and_check_ok("ENABLE UTF8=ACCEPT")
                .await
                .map_err(imap_err)?;
        }
        session.select(&all).await.map_err(imap_err)?;
        let escaped = query.replace('\\', "\\\\").replace('"', "\\\"");
        let mut uids: Vec<u32> = session
            .uid_search(format!("X-GM-RAW \"{escaped} -in:drafts\""))
            .await
            .map_err(imap_err)?
            .into_iter()
            .collect();
        uids.sort_unstable_by(|a, b| b.cmp(a));
        uids.truncate(crate::SERVER_SEARCH_LIMIT);
        let mut result = crate::ServerSearch {
            found: uids.len(),
            downloaded: 0,
        };
        if uids.is_empty() {
            let _ = session.logout().await;
            return Ok(result);
        }
        let mut store = Store::open(dir)?;
        store.bind_account("gmail", &config.user)?;
        let update = store.begin_folder()?;
        let set = uids
            .iter()
            .map(u32::to_string)
            .collect::<Vec<_>>()
            .join(",");
        let mut missing = Vec::new();
        {
            let mut fetches = session
                .uid_fetch(&set, "(UID X-GM-MSGID)")
                .await
                .map_err(imap_err)?;
            while let Some(fetch) = fetches.next().await {
                let fetch = fetch.map_err(imap_err)?;
                let Some(uid) = fetch.uid else { continue };
                let name = file_name(fetch.gmail_msg_id().copied(), &all, 0, uid);
                if !update.contains(&name)? {
                    missing.push(uid);
                }
            }
        }
        for chunk in missing.chunks(25) {
            let set = chunk
                .iter()
                .map(u32::to_string)
                .collect::<Vec<_>>()
                .join(",");
            let mut fetches = session
                .uid_fetch(&set, "(UID X-GM-MSGID BODY.PEEK[])")
                .await
                .map_err(imap_err)?;
            while let Some(fetch) = fetches.next().await {
                let fetch = fetch.map_err(imap_err)?;
                let (Some(uid), Some(body)) = (fetch.uid, fetch.body()) else {
                    continue;
                };
                let name = file_name(fetch.gmail_msg_id().copied(), &all, 0, uid);
                if update.insert(&name, body)? {
                    result.downloaded += 1;
                }
            }
        }
        update.commit()?;
        let _ = session.logout().await;
        Ok(result)
    })
}

/// 设置或清除收件箱中一封邮件的 `\Seen` 标记，并读回确认。
/// UID 仅在已同步且 UIDVALIDITY 一致的收件箱内有效。
pub(crate) fn set_inbox_read(
    config: &GmailConfig,
    state: &ImapFolderState,
    key: &str,
    read: bool,
) -> Result<(), SyncError> {
    set_folder_read(config, "INBOX", state, key, read)
}

/// 设置或清除某个已同步文件夹中一封邮件的 `\Seen` 标记，并读回确认。
pub(crate) fn set_folder_read(
    config: &GmailConfig,
    folder: &str,
    state: &ImapFolderState,
    key: &str,
    read: bool,
) -> Result<(), SyncError> {
    let uid = state
        .files
        .iter()
        .find_map(|(uid, file)| (file == key).then_some(*uid))
        .ok_or_else(|| {
            SyncError::Protocol(
                mail_core::i18n::tr(
                    "邮件已移出收件箱，请同步后重试",
                    "The message was moved out of the inbox. Sync and try again",
                )
                .into(),
            )
        })?;
    runtime()?.block_on(async {
        let mut session = login(config).await?;
        let mailbox = session.select(folder).await.map_err(imap_err)?;
        if state.uid_validity == 0 || mailbox.uid_validity != Some(state.uid_validity) {
            return Err(SyncError::Protocol(
                mail_core::i18n::tr(
                    "文件夹 UIDVALIDITY 已变，请同步后重试",
                    "The folder UIDVALIDITY changed. Sync and try again",
                )
                .into(),
            ));
        }
        let uid_set = uid.to_string();
        session
            .uid_store(
                &uid_set,
                if read {
                    r"+FLAGS.SILENT (\Seen)"
                } else {
                    r"-FLAGS.SILENT (\Seen)"
                },
            )
            .await
            .map_err(imap_err)?
            .try_collect::<Vec<_>>()
            .await
            .map_err(imap_err)?;
        let flags = session
            .uid_fetch(&uid_set, "(UID FLAGS)")
            .await
            .map_err(imap_err)?
            .try_collect::<Vec<_>>()
            .await
            .map_err(imap_err)?;
        let _ = session.logout().await;
        let seen = flags
            .iter()
            .find(|f| f.uid == Some(uid))
            .map(|f| f.flags().any(|flag| flag == async_imap::types::Flag::Seen));
        match seen {
            Some(seen) if seen == read => Ok(()),
            _ if read => Err(SyncError::Protocol(
                mail_core::i18n::tr(
                    "无法确认邮件已读，请同步后重试",
                    "Cannot confirm the message was marked read. Sync and try again",
                )
                .into(),
            )),
            _ => Err(SyncError::Protocol(
                mail_core::i18n::tr(
                    "无法确认邮件已标为未读，请同步后重试",
                    "Cannot confirm the message was marked unread. Sync and try again",
                )
                .into(),
            )),
        }
    })
}

/// 设置或清除一组邮件的 `\Flagged` 标记（Gmail 的星标）。每项为（文件夹，该文件夹的同步状态，
/// 邮件键）；UID 仅在已同步且 UIDVALIDITY 一致的文件夹内有效。所有文件夹共用一次登录。
pub(crate) fn set_flagged(
    config: &GmailConfig,
    targets: &[(String, ImapFolderState, String)],
    flagged: bool,
) -> Result<(), SyncError> {
    let moved = || {
        SyncError::Protocol(
            mail_core::i18n::tr(
                "邮件已移出原文件夹，请同步后重试",
                "The message was moved out of its folder. Sync and try again",
            )
            .into(),
        )
    };
    let mut by_folder: BTreeMap<&str, (&ImapFolderState, Vec<u32>)> = BTreeMap::new();
    for (folder, state, key) in targets {
        let uid = state
            .files
            .iter()
            .find_map(|(uid, file)| (file == key).then_some(*uid))
            .ok_or_else(moved)?;
        by_folder
            .entry(folder.as_str())
            .or_insert_with(|| (state, Vec::new()))
            .1
            .push(uid);
    }
    if by_folder.is_empty() {
        return Ok(());
    }
    runtime()?.block_on(async {
        let mut session = login(config).await?;
        for (folder, (state, uids)) in by_folder {
            let mailbox = session.select(folder).await.map_err(imap_err)?;
            if state.uid_validity == 0 || mailbox.uid_validity != Some(state.uid_validity) {
                return Err(SyncError::Protocol(
                    mail_core::i18n::tr(
                        "文件夹 UIDVALIDITY 已变，请同步后重试",
                        "The folder UIDVALIDITY changed. Sync and try again",
                    )
                    .into(),
                ));
            }
            let uid_set = uids
                .iter()
                .map(u32::to_string)
                .collect::<Vec<_>>()
                .join(",");
            session
                .uid_store(
                    &uid_set,
                    if flagged {
                        r"+FLAGS.SILENT (\Flagged)"
                    } else {
                        r"-FLAGS.SILENT (\Flagged)"
                    },
                )
                .await
                .map_err(imap_err)?
                .try_collect::<Vec<_>>()
                .await
                .map_err(imap_err)?;
            let fetched = session
                .uid_fetch(&uid_set, "(UID FLAGS)")
                .await
                .map_err(imap_err)?
                .try_collect::<Vec<_>>()
                .await
                .map_err(imap_err)?;
            let confirmed = uids.iter().all(|uid| {
                fetched
                    .iter()
                    .find(|f| f.uid == Some(*uid))
                    .is_some_and(|f| {
                        f.flags()
                            .any(|flag| flag == async_imap::types::Flag::Flagged)
                            == flagged
                    })
            });
            if !confirmed {
                let _ = session.logout().await;
                return Err(SyncError::Protocol(
                    if flagged {
                        mail_core::i18n::tr(
                            "无法确认已加旗标，请同步后重试",
                            "Cannot confirm the message was flagged. Sync and try again",
                        )
                    } else {
                        mail_core::i18n::tr(
                            "无法确认已取消旗标，请同步后重试",
                            "Cannot confirm the flag was removed. Sync and try again",
                        )
                    }
                    .into(),
                ));
            }
        }
        let _ = session.logout().await;
        Ok(())
    })
}

/// 把文件夹区中的一封邮件移回收件箱。归档的邮件复制到收件箱（Gmail 只是加上收件箱标签，
/// 不能从“所有邮件”移出，否则会删除）；垃圾邮件和已删除中的邮件移动到收件箱。
/// UID 只在已同步且 UIDVALIDITY 一致的文件夹内使用。
pub(crate) fn restore_to_inbox(
    config: &GmailConfig,
    imap: &BTreeMap<String, ImapFolderState>,
    folder: SpecialFolder,
    key: &str,
) -> Result<(), SyncError> {
    let stale = || {
        SyncError::Protocol(mail_core::t!(
            "邮件已不在“{}”中，请同步后重试",
            "The message is no longer in {}. Sync and try again",
            folder.label()
        ))
    };
    runtime()?.block_on(async {
        let mut session = login(config).await?;
        let found = folders(&mut session).await?;
        let name = found
            .special(folder)
            .ok_or_else(|| {
                SyncError::Protocol(mail_core::t!(
                    "找不到“{}”文件夹",
                    "Cannot find the {} folder",
                    folder.label()
                ))
            })?
            .to_owned();
        let state = imap.get(&name).ok_or_else(stale)?;
        let uid = state
            .files
            .iter()
            .find_map(|(uid, file)| (file == key).then_some(*uid))
            .ok_or_else(stale)?;
        let mailbox = session.select(&name).await.map_err(imap_err)?;
        if state.uid_validity == 0 || mailbox.uid_validity != Some(state.uid_validity) {
            return Err(stale());
        }
        let set = uid.to_string();
        if folder == SpecialFolder::Archive {
            session
                .uid_copy(&set, &found.inbox)
                .await
                .map_err(imap_err)?;
        } else if session
            .capabilities()
            .await
            .map_err(imap_err)?
            .has_str("MOVE")
        {
            session.uid_mv(&set, &found.inbox).await.map_err(imap_err)?;
        } else {
            session
                .uid_copy(&set, &found.inbox)
                .await
                .map_err(imap_err)?;
            delete_uid(&mut session, uid).await?;
        }
        let _ = session.logout().await;
        Ok(())
    })
}

/// 通过 Gmail SMTP 发出一封已生成的 MIME 邮件。`recipients` 为信封收件人（含 Bcc）。
/// Gmail 会自动把它存入“已发送”，这里不再另存。
pub fn send_gmail(
    config: &GmailConfig,
    from: &str,
    recipients: &[String],
    raw: &[u8],
) -> Result<(), SyncError> {
    use lettre::address::Envelope;
    use lettre::transport::smtp::authentication::Credentials;
    use lettre::{Address, SmtpTransport, Transport};

    let parse = |a: &str| {
        a.parse::<Address>().map_err(|e| {
            SyncError::Protocol(mail_core::t!(
                "地址无效 {a}：{e}",
                "Invalid address {a}: {e}"
            ))
        })
    };
    let to = recipients
        .iter()
        .map(|a| parse(a))
        .collect::<Result<Vec<_>, _>>()?;
    let envelope =
        Envelope::new(Some(parse(from)?), to).map_err(|e| SyncError::Protocol(e.to_string()))?;
    let mut builder = if config.tls {
        SmtpTransport::relay(&config.smtp_host).map_err(|e| SyncError::Network(e.to_string()))?
    } else {
        SmtpTransport::builder_dangerous(&config.smtp_host)
    };
    let secret = if let Some(tokens) = &config.google_tokens {
        builder = builder.authentication(vec![
            lettre::transport::smtp::authentication::Mechanism::Xoauth2,
        ]);
        &tokens.access_token
    } else {
        &config.app_password
    };
    let creds = Credentials::new(config.user.clone(), secret.clone());
    let transport = builder.port(config.smtp_port).credentials(creds).build();
    transport.send_raw(&envelope, raw).map_err(|e| {
        if e.is_permanent() {
            SyncError::Auth(mail_core::t!(
                "Gmail 拒绝发信：{e}",
                "Gmail refused to send: {e}"
            ))
        } else {
            SyncError::Network(mail_core::t!("发信失败：{e}", "Sending failed: {e}"))
        }
    })?;
    Ok(())
}

async fn find_in_sent(config: &GmailConfig, message_id: &str) -> Result<bool, SyncError> {
    let mut session = login(config).await?;
    let sent = folders(&mut session).await?.sent;
    let Some(sent) = sent else {
        return Err(SyncError::Protocol(
            mail_core::i18n::tr("找不到“已发送”文件夹", "Cannot find the Sent folder").into(),
        ));
    };
    session.select(&sent).await.map_err(imap_err)?;
    let hits = session
        .uid_search(format!("HEADER Message-ID \"<{message_id}>\""))
        .await
        .map_err(imap_err)?;
    let _ = session.logout().await;
    Ok(!hits.is_empty())
}

/// “已发送”中是否有这封邮件（按 Message-ID 查找）。
pub fn find_sent_gmail(config: &GmailConfig, message_id: &str) -> Result<bool, SyncError> {
    runtime()?.block_on(find_in_sent(config, message_id))
}

async fn delete_uid(session: &mut GmailSession, uid: u32) -> Result<(), SyncError> {
    let uid = uid.to_string();
    session
        .uid_store(&uid, r"+FLAGS.SILENT (\Deleted)")
        .await
        .map_err(imap_err)?
        .map_ok(|_| ())
        .try_collect::<()>()
        .await
        .map_err(imap_err)?;
    session
        .uid_expunge(&uid)
        .await
        .map_err(imap_err)?
        .map_ok(|_| ())
        .try_collect::<()>()
        .await
        .map_err(imap_err)?;
    Ok(())
}

/// 邮箱确认新旧两份都在原文件夹、UIDVALIDITY 未变时，补做中断的清理。
async fn recover_replacements(
    session: &mut GmailSession,
    config: &GmailConfig,
    dir: &Path,
    folder: &str,
) -> Result<(), SyncError> {
    let intents = drafts::pending_replacements(dir, &config.user.to_lowercase())?;
    if intents.is_empty() {
        return Ok(());
    }
    let mailbox = session.select(folder).await.map_err(imap_err)?;
    for intent in intents {
        if folder == intent.folder && mailbox.uid_validity == Some(intent.validity) {
            let anchor = match &intent.old_message_id {
                Some(old) => format!("HEADER Message-ID \"<{old}>\""),
                None => format!("HEADER In-Reply-To \"<{}>\"", intent.parent),
            };
            let mut parents = session.uid_search(anchor).await.map_err(imap_err)?;
            let appended = session
                .uid_search(format!("HEADER Message-ID \"<{}>\"", intent.message_id))
                .await
                .map_err(imap_err)?;
            // 新邮件草稿的新旧版本 Message-ID 不同，按两者合在一起核对。
            if intent.old_message_id.is_some() {
                parents.extend(appended.iter().copied());
            }
            if parents.len() == 2
                && parents.contains(&intent.old_uid)
                && appended.len() == 1
                && appended
                    .iter()
                    .any(|uid| *uid != intent.old_uid && parents.contains(uid))
            {
                if !session
                    .capabilities()
                    .await
                    .map_err(imap_err)?
                    .has_str("UIDPLUS")
                {
                    return Err(SyncError::Protocol(
                        mail_core::i18n::tr(
                            "服务器不支持按 UID 清理草稿",
                            "The server can't clean up drafts by UID",
                        )
                        .into(),
                    ));
                }
                delete_uid(session, intent.old_uid).await?;
            }
        }
        drafts::finish_replacement(dir, &intent.message_id)?;
    }
    Ok(())
}

pub(crate) fn sync_for_draft_exchange(
    config: &GmailConfig,
    dir: &Path,
) -> Result<SyncStats, SyncError> {
    runtime()?.block_on(sync_session(config, dir, true, &mut |_| {}))
}

/// IMAP 草稿的正文不可原地修改。先追加新版本，再只清除已核对的旧 UID。
pub fn write_reply_draft(
    config: &GmailConfig,
    parent: &str,
    existing: Option<(&str, u32, u32)>,
    upload: Option<&crate::compose::BuiltMessage>,
    dir: &Path,
) -> Result<(), SyncError> {
    if parent
        .chars()
        .any(|c| c.is_control() || matches!(c, '"' | '\\' | '<' | '>'))
    {
        return Err(SyncError::Protocol(
            mail_core::i18n::tr(
                "原信 Message-ID 无法用于草稿同步",
                "The original message's Message-ID can't be used for draft sync",
            )
            .into(),
        ));
    }
    runtime()?.block_on(async {
        let mut session = login(config).await?;
        let drafts = folders(&mut session).await?.drafts;
        let folder = drafts.ok_or_else(|| {
            SyncError::Protocol(
                mail_core::i18n::tr("找不到邮箱草稿箱", "Cannot find the Drafts folder").into(),
            )
        })?;
        let selected = session.select(&folder).await.map_err(imap_err)?;
        let hits = session
            .uid_search(format!("HEADER In-Reply-To \"<{parent}>\""))
            .await
            .map_err(imap_err)?;
        let expected = existing.map(|(_, _, uid)| uid).into_iter().collect();
        if hits != expected
            || existing.is_some_and(|(name, validity, _)| {
                name != folder || validity == 0 || selected.uid_validity != Some(validity)
            })
        {
            return Err(SyncError::Protocol(
                mail_core::i18n::tr(
                    "邮箱草稿已改变，请重新同步",
                    "The draft changed in the mailbox. Please sync again",
                )
                .into(),
            ));
        }
        if existing.is_some()
            && !session
                .capabilities()
                .await
                .map_err(imap_err)?
                .has_str("UIDPLUS")
        {
            return Err(SyncError::Protocol(
                mail_core::i18n::tr(
                    "服务器不支持按 UID 清理草稿",
                    "The server can't clean up drafts by UID",
                )
                .into(),
            ));
        }
        let intent = existing
            .zip(upload)
            .map(|((folder, validity, old_uid), built)| ImapReplacement {
                folder: folder.into(),
                validity,
                old_uid,
                parent: parent.into(),
                message_id: built.message_id.clone(),
                old_message_id: None,
            });
        if let Some(intent) = &intent {
            drafts::record_replacement(dir, &config.user.to_lowercase(), intent)?;
        }
        if let Some(built) = upload {
            session
                .append(&folder, Some(r"(\Draft)"), None, &built.raw)
                .await
                .map_err(imap_err)?;
        }
        if let Some((_, _, uid)) = existing {
            delete_uid(&mut session, uid).await?;
        }
        if let Some(intent) = intent {
            drafts::finish_replacement(dir, &intent.message_id)?;
        }
        let _ = session.logout().await;
        Ok(())
    })
}

fn safe_message_id(id: &str) -> bool {
    !id.is_empty()
        && !id
            .chars()
            .any(|c| c.is_control() || c.is_whitespace() || matches!(c, '"' | '\\' | '<' | '>'))
}

/// 新邮件草稿：按旧版本的 Message-ID 核对 UID，先追加新版本，再清除旧 UID。
/// `existing` 为（文件夹、UIDVALIDITY、UID、Message-ID）。
pub fn write_new_draft(
    config: &GmailConfig,
    existing: Option<(&str, u32, u32, &str)>,
    upload: Option<&crate::compose::BuiltMessage>,
    dir: &Path,
) -> Result<(), SyncError> {
    if existing.is_some_and(|(_, _, _, id)| !safe_message_id(id)) {
        return Err(SyncError::Protocol(
            mail_core::i18n::tr(
                "邮箱草稿的 Message-ID 无法用于同步",
                "The draft's Message-ID can't be used for sync",
            )
            .into(),
        ));
    }
    runtime()?.block_on(async {
        let mut session = login(config).await?;
        let drafts = folders(&mut session).await?.drafts;
        let folder = drafts.ok_or_else(|| {
            SyncError::Protocol(
                mail_core::i18n::tr("找不到邮箱草稿箱", "Cannot find the Drafts folder").into(),
            )
        })?;
        let selected = session.select(&folder).await.map_err(imap_err)?;
        if let Some((name, validity, uid, old)) = existing {
            let hits = session
                .uid_search(format!("HEADER Message-ID \"<{old}>\""))
                .await
                .map_err(imap_err)?;
            if hits != HashSet::from([uid])
                || name != folder
                || validity == 0
                || selected.uid_validity != Some(validity)
            {
                return Err(SyncError::Protocol(
                    mail_core::i18n::tr(
                        "邮箱草稿已改变，请重新同步",
                        "The draft changed in the mailbox. Please sync again",
                    )
                    .into(),
                ));
            }
            if !session
                .capabilities()
                .await
                .map_err(imap_err)?
                .has_str("UIDPLUS")
            {
                return Err(SyncError::Protocol(
                    mail_core::i18n::tr(
                        "服务器不支持按 UID 清理草稿",
                        "The server can't clean up drafts by UID",
                    )
                    .into(),
                ));
            }
        }
        let intent =
            existing.zip(upload).map(
                |((folder, validity, old_uid, old), built)| ImapReplacement {
                    folder: folder.into(),
                    validity,
                    old_uid,
                    parent: String::new(),
                    message_id: built.message_id.clone(),
                    old_message_id: Some(old.into()),
                },
            );
        if let Some(intent) = &intent {
            drafts::record_replacement(dir, &config.user.to_lowercase(), intent)?;
        }
        if let Some(built) = upload {
            session
                .append(&folder, Some(r"(\Draft)"), None, &built.raw)
                .await
                .map_err(imap_err)?;
        }
        if let Some((_, _, uid, _)) = existing {
            delete_uid(&mut session, uid).await?;
        }
        if let Some(intent) = intent {
            drafts::finish_replacement(dir, &intent.message_id)?;
        }
        let _ = session.logout().await;
        Ok(())
    })
}

/// 回复一封邮件：生成 MIME（含线程信息）并经 SMTP 发出；没有确认时到“已发送”核对。
pub fn reply_gmail(
    config: &GmailConfig,
    original: &mail_core::Email,
    from: &mail_core::Mailbox,
    draft: &ReplyDraft,
) -> Result<SendReport, SyncError> {
    send_built(config, from, build_reply(original, from, draft)?)
}

/// 发出一封新邮件；没有确认时同样到“已发送”核对。
pub fn send_new_gmail(
    config: &GmailConfig,
    from: &mail_core::Mailbox,
    subject: &str,
    draft: &ReplyDraft,
) -> Result<SendReport, SyncError> {
    send_built(
        config,
        from,
        crate::compose::build_new(from, subject, draft, None)?,
    )
}

/// 转发 `original`：附上原信 MIME 中的附件。
pub fn forward_gmail(
    config: &GmailConfig,
    original: &mail_core::Email,
    raw: &[u8],
    from: &mail_core::Mailbox,
    subject: &str,
    draft: &ReplyDraft,
) -> Result<SendReport, SyncError> {
    let attachments = crate::compose::original_attachments(raw);
    send_built(
        config,
        from,
        crate::compose::build_forward(original, &attachments, from, subject, draft, None)?,
    )
}

fn send_built(
    config: &GmailConfig,
    from: &mail_core::Mailbox,
    built: crate::compose::BuiltMessage,
) -> Result<SendReport, SyncError> {
    let status = match send_gmail(config, &from.address, &built.recipients, &built.raw) {
        Ok(()) => SendStatus::Sent,
        // 账号或收件人被拒：没有发出。
        Err(e @ SyncError::Auth(_)) => return Err(e),
        Err(error) => {
            std::thread::sleep(config.verify_delay);
            match find_sent_gmail(config, &built.message_id) {
                Ok(true) => SendStatus::SentConfirmedAfterError,
                Ok(false) => SendStatus::NotSent(error.to_string()),
                Err(e) => SendStatus::MaybeSent(mail_core::t!(
                    "{error}；核对“已发送”也失败：{e}",
                    "{error}; checking Sent Items also failed: {e}"
                )),
            }
        }
    };
    Ok(SendReport {
        message_id: built.message_id,
        draft_id: None,
        status,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_names_dedupe_by_gmail_id() {
        assert_eq!(file_name(Some(42), "INBOX", 1, 7), "gm-42.eml");
        assert_eq!(
            file_name(None, "[Gmail]/Sent Mail", 3, 9),
            "imap-_Gmail__Sent_Mail-3-9.eml"
        );
    }

    #[test]
    fn since_date_has_imap_format() {
        let d = since_date(0);
        let parts: Vec<&str> = d.split('-').collect();
        assert_eq!(parts.len(), 3);
        assert!(parts[1].len() == 3 && parts[2].len() == 4, "{d}");
    }
}
