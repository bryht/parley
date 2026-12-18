//! 按文件夹向 SQLite 提交 Outlook 的邮件与增量检查点。

use crate::SyncError;
use crate::outlook::OutlookClient;
use mail_store::{SpecialFolder, Store};
use std::collections::BTreeMap;
use std::path::Path;

/// Outlook 同步的文件夹（Graph 的 well-known 名称）。前三个组成按人列表，后三个是左栏底部的文件夹区。
pub const OUTLOOK_FOLDERS: [&str; 6] = [
    "inbox",
    "sentitems",
    "drafts",
    "archive",
    "junkemail",
    "deleteditems",
];

/// 记录旗标的文件夹：组成按人列表的收件箱和已发送。
pub const FLAG_FOLDERS: [&str; 2] = ["inbox", "sentitems"];

/// Graph 文件夹名对应的文件夹区入口。
pub fn outlook_special(folder: &str) -> Option<SpecialFolder> {
    match folder {
        "archive" => Some(SpecialFolder::Archive),
        "junkemail" => Some(SpecialFolder::Junk),
        "deleteditems" => Some(SpecialFolder::Trash),
        _ => None,
    }
}

/// 一次同步的统计。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SyncStats {
    pub downloaded: usize,
    pub removed: usize,
}

/// 文件名只保留安全字符，避免服务器返回的 id 构成路径。
fn legacy_file_name(id: &str) -> String {
    let safe: String = id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    format!("{safe}.eml")
}

/// 增量同步 Outlook 的收件箱、已发送和草稿到 `dir`。
pub fn sync_outlook_to_dir(client: &mut OutlookClient, dir: &Path) -> Result<SyncStats, SyncError> {
    sync_outlook_with_progress(client, dir, &mut |_| {})
}

pub fn sync_outlook_with_progress(
    client: &mut OutlookClient,
    dir: &Path,
    progress: &mut dyn FnMut(usize),
) -> Result<SyncStats, SyncError> {
    let (_, address) = client.me()?;
    let mut store = Store::open(dir)?;
    store.bind_account("outlook", &address)?;
    let mut stats = SyncStats::default();
    progress(0);
    for folder in OUTLOOK_FOLDERS {
        let special = outlook_special(folder);
        loop {
            let mut update = store.begin_folder()?;
            if special.is_some()
                && !update.state.delta_links.contains_key(folder)
                && !update.state.graph_next_links.contains_key(folder)
                && !client.folder_exists(folder)?
            {
                // 没有这个文件夹（例如组织邮箱未启用“存档”）：下次同步再检查。
                break;
            }
            let link = update.state.delta_links.get(folder);
            let mut ids = BTreeMap::new();
            let index_drafts = folder == "drafts" && update.state.draft_keys.is_none();
            if folder == "drafts" {
                update.state.draft_keys.get_or_insert_with(BTreeMap::new);
            }
            let restore_ids =
                update.state.refresh_graph_ids.remove(folder) || (index_drafts && link.is_some());
            let backfill_unread =
                folder == "inbox" && update.state.inbox_unread.is_none() && link.is_some();
            if folder == "inbox" {
                update
                    .state
                    .inbox_unread
                    .get_or_insert_with(Default::default);
            }
            // 旧检查点没有这个文件夹的未读状态：先列出一遍补上（之后的增量同步只报告变化）。
            let backfill_filed_unread = special
                .is_some_and(|s| !update.state.filed_unread.contains_key(&s))
                && link.is_some();
            if let Some(special) = special {
                update.state.filed_unread.entry(special).or_default();
            }
            let tracks_flags = FLAG_FOLDERS.contains(&folder);
            if tracks_flags && !update.state.flagged.contains_key(folder) {
                // 旧检查点没有旗标：增量同步只报告以后的变化，先列出已经加了旗标的邮件。
                let flagged = if link.is_some() {
                    client
                        .flagged_ids(folder)?
                        .into_iter()
                        .map(|id| format!("{id}.eml"))
                        .collect()
                } else {
                    Default::default()
                };
                update.state.flagged.insert(folder.to_owned(), flagged);
            }
            if restore_ids || backfill_unread || backfill_filed_unread {
                // 先恢复不可逆的旧文件名，再用原检查点追回期间的新增与删除。
                for msg in client.relist_folder(folder)?.upserted {
                    if backfill_filed_unread
                        && msg.is_read == Some(false)
                        && let Some(special) = special
                    {
                        update
                            .state
                            .filed_unread
                            .entry(special)
                            .or_default()
                            .insert(format!("{}.eml", msg.id));
                    }
                    if backfill_unread && msg.is_read == Some(false) {
                        update
                            .state
                            .inbox_unread
                            .as_mut()
                            .unwrap()
                            .insert(format!("{}.eml", msg.id));
                    }
                    if restore_ids {
                        ids.insert(msg.id, msg.etag);
                    }
                }
            }
            let (changes, next) = if let Some(link) = link {
                (client.sync_folder(folder, Some(link))?, None)
            } else {
                client.first_sync_page(
                    folder,
                    update
                        .state
                        .graph_next_links
                        .get(folder)
                        .map(String::as_str),
                )?
            };
            for msg in changes.upserted {
                if folder == "inbox"
                    && let Some(seen) = msg.is_read
                {
                    let key = format!("{}.eml", msg.id);
                    let unread = update.state.inbox_unread.as_mut().unwrap();
                    if seen {
                        unread.remove(&key);
                    } else {
                        unread.insert(key);
                    }
                }
                if let (Some(special), Some(seen)) = (special, msg.is_read) {
                    let key = format!("{}.eml", msg.id);
                    let unread = update.state.filed_unread.entry(special).or_default();
                    if seen {
                        unread.remove(&key);
                    } else {
                        unread.insert(key);
                    }
                }
                if tracks_flags && let Some(flagged) = msg.flagged {
                    let key = format!("{}.eml", msg.id);
                    let set = update.state.flagged.entry(folder.to_owned()).or_default();
                    if flagged {
                        set.insert(key);
                    } else {
                        set.remove(&key);
                    }
                }
                ids.insert(msg.id, msg.etag);
            }
            let mut removed = changes.removed;
            for id in &removed {
                ids.remove(id);
            }
            for (id, etag) in ids {
                let Some(raw) = client.download_if_present(&id)? else {
                    removed.push(id);
                    continue;
                };
                let key = format!("{id}.eml");
                update.remove_legacy_alias(&key, &legacy_file_name(&id))?;
                update.replace(&key, &raw)?;
                if folder == "drafts" {
                    update
                        .state
                        .draft_keys
                        .as_mut()
                        .unwrap()
                        .insert(key.clone(), mail_store::DraftLocation::Outlook { etag });
                } else if let Some(keys) = &mut update.state.draft_keys {
                    keys.remove(&key);
                }
                if let Some(special) = special {
                    update.state.filed.entry(special).or_default().insert(key);
                }
                stats.downloaded += 1;
                progress(stats.downloaded);
            }
            for id in &removed {
                let key = format!("{id}.eml");
                if folder == "inbox" {
                    update.state.inbox_unread.as_mut().unwrap().remove(&key);
                }
                if folder == "drafts" {
                    update.state.draft_keys.as_mut().unwrap().remove(&key);
                }
                if let Some(set) = special.and_then(|s| update.state.filed_unread.get_mut(&s)) {
                    set.remove(&key);
                }
                if let Some(set) = update.state.flagged.get_mut(folder) {
                    set.remove(&key);
                }
                if let Some(keys) = special.and_then(|s| update.state.filed.get_mut(&s)) {
                    keys.remove(&key);
                }
                let legacy_removed = update.remove_legacy_alias(&key, &legacy_file_name(id))?;
                if update.delete(&key)? || legacy_removed {
                    stats.removed += 1;
                }
            }
            let finished = next.is_none();
            if let Some(next) = next {
                update
                    .state
                    .graph_next_links
                    .insert(folder.to_owned(), next);
            } else {
                update.state.graph_next_links.remove(folder);
                update
                    .state
                    .delta_links
                    .insert(folder.to_owned(), changes.delta_link);
            }
            update.commit()?;
            if finished {
                break;
            }
        }
    }
    Ok(stats)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_file_names_are_sanitized() {
        assert_eq!(legacy_file_name("AAMkAG00000001"), "AAMkAG00000001.eml");
        assert_eq!(legacy_file_name("../../etc/passwd"), "______etc_passwd.eml");
        assert_eq!(legacy_file_name("a+b/c="), "a_b_c_.eml");
    }
}
