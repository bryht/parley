//! 多邮箱视图保留每封邮件在来源邮箱中的标识，供回信和草稿使用。
use crate::{Args, Profile, load_mailbox};
use conversation::Conversation;
use mail_core::Email;
use mail_store::SpecialFolder;
use mail_store::drafts::{self, LocalDraft};
use mail_sync::account::AccountConfig;
use std::collections::{BTreeSet, HashMap};
use std::path::PathBuf;
use std::sync::Arc;

#[derive(Clone, PartialEq)]
pub struct Source {
    pub account: Option<AccountConfig>,
    pub directory: Option<PathBuf>,
    pub signature: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct MessageKey {
    pub source: usize,
    pub id: String,
}

/// 显示中的邮件。三个列表都用 `Arc` 共享：界面每次渲染都要把它们传给多个组件，
/// 复制和比较（`Arc<T: Eq>` 先比指针）都只是一次指针操作，不会在界面线程上复制整个邮箱的正文。
/// 也可以整个交给后台线程（例如本地搜索）。
#[derive(Clone, PartialEq, Default)]
pub struct Messages {
    pub emails: Arc<Vec<Email>>,
    pub keys: Arc<Vec<MessageKey>>,
    /// 按人归组的结果，序号指向 `emails`。与邮件在同一次计算中得出，二者不会错位。
    pub conversations: Arc<Vec<Conversation>>,
}

pub type Batch = Vec<(Email, String)>;
/// 一个邮箱中归档、垃圾邮件和已删除里的邮件，不参与按人归组。
pub type FiledBatch = Vec<(SpecialFolder, Email, String)>;

/// 来源邮箱是否显示在邮件列表中。`shown` 比邮箱少（例如命令行只给了一个邮箱）时算作显示。
pub fn is_shown(shown: &[bool], source: usize) -> bool {
    shown.get(source).copied().unwrap_or(true)
}

impl Messages {
    /// 合并显示中的邮箱的邮件。隐藏的邮箱不参与，但其余邮件的 `MessageKey` 仍指向原来的邮箱序号。
    pub fn collect<B: AsRef<Batch>>(batches: &[B], shown: &[bool]) -> Self {
        let mut emails = Vec::new();
        let mut keys = Vec::new();
        for (source, batch) in batches.iter().enumerate() {
            if !is_shown(shown, source) {
                continue;
            }
            for (email, id) in batch.as_ref() {
                emails.push(email.clone());
                keys.push(MessageKey {
                    source,
                    id: id.clone(),
                });
            }
        }
        Self {
            emails: Arc::new(emails),
            keys: Arc::new(keys),
            conversations: Arc::default(),
        }
    }

    /// 合并各邮箱的邮件并按人归组。
    pub fn grouped<B: AsRef<Batch>>(batches: &[B], shown: &[bool], me: &[String]) -> Self {
        let mut result = Self::collect(batches, shown);
        result.conversations = Arc::new(conversation::group(&result.emails, me));
        result
    }

    /// 合并、归组；`only_flagged` 时只留下加了旗标的邮件（旗标筛选），没有旗标邮件的对话不显示。
    /// `flagged` 按来源邮箱给出加了旗标的邮件键。`emails` 和 `keys` 不受筛选影响，序号不变。
    pub fn view<B: AsRef<Batch>>(
        batches: &[B],
        shown: &[bool],
        me: &[String],
        flagged: &[BTreeSet<String>],
        only_flagged: bool,
    ) -> Self {
        let mut result = Self::grouped(batches, shown, me);
        if only_flagged {
            result.keep_flagged(flagged);
        }
        result
    }

    /// 这封邮件是否加了旗标。
    pub fn is_flagged(&self, index: usize, flagged: &[BTreeSet<String>]) -> bool {
        self.keys.get(index).is_some_and(|k| {
            flagged
                .get(k.source)
                .is_some_and(|set| set.contains(&format!("{}.eml", k.id)))
        })
    }

    /// 每个对话只留下加了旗标的邮件，去掉不剩邮件的对话；顺序不变。
    pub fn keep_flagged(&mut self, flagged: &[BTreeSet<String>]) {
        let convs: Vec<Conversation> = self
            .conversations
            .iter()
            .filter_map(|c| {
                let messages: Vec<usize> = c
                    .messages
                    .iter()
                    .copied()
                    .filter(|&i| self.is_flagged(i, flagged))
                    .collect();
                if messages.is_empty() {
                    return None;
                }
                let threads = c
                    .threads
                    .iter()
                    .filter_map(|t| {
                        let kept: Vec<usize> = t
                            .messages
                            .iter()
                            .copied()
                            .filter(|i| messages.contains(i))
                            .collect();
                        (!kept.is_empty()).then(|| conversation::Thread {
                            messages: kept,
                            ..t.clone()
                        })
                    })
                    .collect();
                Some(Conversation {
                    messages,
                    threads,
                    ..c.clone()
                })
            })
            .collect();
        self.conversations = Arc::new(convs);
    }

    pub fn conversation_for(
        &self,
        key: &MessageKey,
        conversations: &[Conversation],
    ) -> Option<usize> {
        let index = self.keys.iter().position(|k| k == key)?;
        conversations
            .iter()
            .position(|c| c.messages.contains(&index))
    }

    pub fn open_reply(
        &self,
        conv: &Conversation,
        me: &[String],
        sources: &[Source],
        pinned: Option<&MessageKey>,
    ) -> (usize, Option<LocalDraft>, Option<String>) {
        let pinned = pinned.and_then(|key| {
            conv.messages
                .iter()
                .copied()
                .find(|&i| &self.keys[i] == key)
        });
        let latest = pinned.unwrap_or_else(|| crate::inbox::active_message(conv, &self.emails, me));
        let mut saved = HashMap::new();
        let mut chosen = latest;
        for &index in conv.messages.iter().rev() {
            if pinned.is_some() && index != latest {
                continue;
            }
            let key = &self.keys[index];
            let Some(dir) = &sources[key.source].directory else {
                continue;
            };
            let entry =
                saved
                    .entry(key.source)
                    .or_insert_with(|| -> Result<_, mail_store::Error> {
                        Ok((drafts::load(dir)?, drafts::copy_parents(dir)?))
                    });
            if let Ok((drafts, copies)) = entry
                && (drafts.contains_key(&key.id) || copies.contains(&key.id))
            {
                chosen = index;
                break;
            }
        }
        let key = &self.keys[chosen];
        match saved.remove(&key.source) {
            Some(Ok((mut drafts, _))) => (chosen, drafts.remove(&key.id), None),
            Some(Err(e)) => (chosen, None, Some(e.to_string())),
            None => (chosen, None, None),
        }
    }
}

pub struct Collection {
    pub sources: Vec<Source>,
    pub me: Vec<String>,
}

impl Collection {
    pub fn new(profiles: &[Profile], args: &Args) -> Self {
        if profiles.is_empty() {
            return Self {
                sources: vec![Source {
                    account: args.account.clone(),
                    directory: args.mailbox_dir.clone(),
                    signature: String::new(),
                }],
                me: args.me.clone(),
            };
        }
        Self {
            sources: profiles
                .iter()
                .map(|p| Source {
                    account: Some(p.account.clone().with_aliases(&p.aliases)),
                    directory: Some(p.dir.clone()),
                    signature: p.signature.clone(),
                })
                .collect(),
            me: profiles
                .iter()
                .flat_map(Profile::own_addresses)
                .map(str::to_owned)
                .collect(),
        }
    }

    pub fn load(
        profiles: &[Profile],
        args: &Args,
    ) -> (Vec<Batch>, Vec<FiledBatch>, Option<String>) {
        if profiles.is_empty() {
            let filed = match &args.mailbox_dir {
                Some(dir) if args.account.is_some() => load_mailbox(dir)
                    .map(|(_, filed)| filed)
                    .unwrap_or_default(),
                _ => Vec::new(),
            };
            return (
                vec![
                    args.emails
                        .iter()
                        .cloned()
                        .zip(args.ids.iter().cloned())
                        .collect(),
                ],
                vec![filed],
                None,
            );
        }
        let mut errors = Vec::new();
        let (batches, filed) = profiles
            .iter()
            .map(|p| {
                match p.dir.try_exists() {
                    Ok(false) => Ok(Default::default()),
                    Ok(true) => load_mailbox(&p.dir),
                    Err(e) => Err(e.to_string()),
                }
                .unwrap_or_else(|e| {
                    errors.push(format!("{}：{e}", p.account.address()));
                    Default::default()
                })
            })
            .unzip();
        (
            batches,
            filed,
            (!errors.is_empty()).then(|| errors.join(" · ")),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn incoming(from: &str, address: &str, message_id: &str) -> Email {
        let raw = format!(
            "From: {from}\r\nTo: {address}\r\nMessage-ID: <{message_id}@example.com>\r\nSubject: Meeting\r\n\r\nHello"
        );
        Email::parse(raw.as_bytes()).unwrap()
    }

    #[test]
    fn merged_conversation_routes_identical_message_ids_and_drafts_to_the_origin() {
        let one = tempfile::tempdir().unwrap();
        let two = tempfile::tempdir().unwrap();
        let me: Vec<String> = vec!["one@example.com".into(), "two@example.com".into()];
        let sources = [one.path(), two.path()].map(|dir| Source {
            account: None,
            directory: Some(dir.to_owned()),
            signature: String::new(),
        });
        let messages = Messages::collect(
            &[
                vec![(
                    incoming("maya@example.com", &me[0], "copy"),
                    "duplicate".into(),
                )],
                vec![
                    (
                        incoming("maya@example.com", &me[1], "copy"),
                        "duplicate".into(),
                    ),
                    (
                        incoming("alex@example.com", &me[1], "other"),
                        "other".into(),
                    ),
                ],
            ],
            &[],
        );
        let convs = conversation::group(&messages.emails, &me);
        assert_eq!(convs.len(), 2);
        let conv = &convs[messages
            .conversation_for(&messages.keys[0], &convs)
            .unwrap()];
        assert_eq!(conv.messages, vec![0, 1]);
        for (i, dir) in [one.path(), two.path()].iter().enumerate() {
            let draft = LocalDraft {
                sender: None,
                to: "maya@example.com".into(),
                cc: String::new(),
                html: format!("Draft {i}"),
            };
            drafts::save(dir, "duplicate", None, Some(&draft)).unwrap();
            assert_eq!(
                messages.open_reply(conv, &me, &sources, None),
                (i, Some(draft.clone()), None)
            );
            assert_eq!(
                messages.open_reply(conv, &me, &sources, Some(&messages.keys[i])),
                (i, Some(draft), None)
            );
        }
        let (_, first, error) = messages.open_reply(conv, &me, &sources, Some(&messages.keys[0]));
        assert!(error.is_none());
        assert_eq!(first.unwrap().html, "Draft 0");
    }

    #[test]
    fn flag_filter_keeps_only_flagged_messages_in_their_original_order() {
        let me: Vec<String> = vec!["one@example.com".into(), "two@example.com".into()];
        let batches = [
            vec![
                (incoming("maya@example.com", &me[0], "a"), "a".into()),
                (incoming("alex@example.com", &me[0], "b"), "b".into()),
            ],
            vec![(incoming("kim@example.com", &me[1], "c"), "c".into())],
        ];
        let plain = Messages::grouped(&batches, &[], &me);
        let people = |m: &Messages| -> Vec<String> {
            m.conversations
                .iter()
                .map(|c| c.participants[0].address.clone())
                .collect()
        };
        let order = people(&plain);
        assert_eq!(order.len(), 3);
        // 不筛选时与普通归组相同。
        assert_eq!(
            people(&Messages::view(&batches, &[], &me, &[], false)),
            order
        );
        // 第二个邮箱的 kim 和第一个邮箱的 alex 有旗标：筛选后只剩这两人，保持原来的先后。
        let flagged = [
            BTreeSet::from(["b.eml".to_owned()]),
            BTreeSet::from(["c.eml".to_owned()]),
        ];
        let filtered = Messages::view(&batches, &[], &me, &flagged, true);
        let expected: Vec<String> = order
            .iter()
            .filter(|a| *a != "maya@example.com")
            .cloned()
            .collect();
        assert_eq!(people(&filtered), expected);
        assert_eq!(filtered.emails.len(), 3);
        assert!(
            filtered
                .conversations
                .iter()
                .all(|c| c.messages.iter().all(|&i| filtered.is_flagged(i, &flagged)))
        );
        assert!(filtered.is_flagged(2, &flagged));
        assert!(!filtered.is_flagged(0, &flagged));
        // 没有旗标时筛选结果为空。
        assert!(
            Messages::view(&batches, &[], &me, &[], true)
                .conversations
                .is_empty()
        );
    }

    #[test]
    fn hidden_mailboxes_are_left_out_but_keys_keep_their_source() {
        let me: Vec<String> = vec!["one@example.com".into(), "two@example.com".into()];
        let batches = [
            vec![(incoming("maya@example.com", &me[0], "a"), "a".into())],
            vec![(incoming("alex@example.com", &me[1], "b"), "b".into())],
        ];
        let only_second = Messages::grouped(&batches, &[false, true], &me);
        assert_eq!(only_second.emails.len(), 1);
        assert_eq!(
            *only_second.keys,
            [MessageKey {
                source: 1,
                id: "b".into()
            }]
        );
        assert_eq!(only_second.conversations.len(), 1);
        assert_eq!(
            Messages::grouped(&batches, &[true, true], &me).emails.len(),
            2
        );
        assert_eq!(Messages::grouped(&batches, &[true], &me).emails.len(), 2);
    }
}
