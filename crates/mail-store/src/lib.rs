//! 一个同步目录对应一个 SQLite 邮箱。每个文件夹的邮件变更和检查点一起提交。
pub mod compose;
pub mod drafts;
pub mod search;
use rusqlite::{Connection, OpenFlags, Transaction, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

const DATABASE: &str = "parley.sqlite3";
/// 改名前（Letterdesk）的数据库文件名。打开邮箱时改为 `DATABASE`。
const LEGACY_DATABASE: &str = "letterdesk.sqlite3";
const SCHEMA_VERSION: i64 = 2;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(
        "{}",
        mail_core::i18n::tr(
            "草稿已在另一个窗口更改，请保留当前文字并重新打开对话",
            "The draft was changed in another window. Keep your current text and reopen the conversation"
        )
    )]
    DraftConflict,
    #[error(
        "{}",
        mail_core::i18n::tr(
            "此邮箱目录已用于其他账号，请为每个账号分别指定邮箱目录",
            "This mail folder is already used by another account. Give each account its own mail folder"
        )
    )]
    AccountMismatch,
    #[error("{}", mail_core::t!("本地邮箱数据库：{}", "Local mail database: {}", .0))]
    Database(#[from] rusqlite::Error),
    #[error("{}", mail_core::t!("同步状态：{}", "Sync state: {}", .0))]
    State(#[from] serde_json::Error),
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error("{}", mail_core::t!("不支持的邮箱数据库版本 {}", "Unsupported mail database version {}", .0))]
    Version(i64),
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ImapFolderState {
    /// 只有同一 UIDVALIDITY 内的 UID 才能用于增量同步。
    pub uid_validity: u32,
    /// UID → MIME 记录的键，与旧版检查点兼容。
    pub files: BTreeMap<u32, String>,
    /// 上次完整检查这个文件夹时服务器报告的 UIDNEXT 和邮件数。两者都没变时文件夹里没有
    /// 新增或移走的邮件，下次同步可以跳过搜索。旧检查点没有这一项，第一次照常完整检查。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seen: Option<FolderCounts>,
}

/// 选中文件夹时服务器报告的计数（`SELECT` 响应中的 UIDNEXT 和 EXISTS）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct FolderCounts {
    pub uid_next: u32,
    pub exists: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum DraftLocation {
    Outlook {
        etag: Option<String>,
    },
    Gmail {
        folder: String,
        validity: u32,
        uid: u32,
    },
}

/// 左栏底部文件夹区的三个文件夹。其中的邮件不出现在按人列表里。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SpecialFolder {
    Archive,
    Junk,
    Trash,
}

impl SpecialFolder {
    pub const ALL: [SpecialFolder; 3] = [Self::Archive, Self::Junk, Self::Trash];

    pub fn label(self) -> &'static str {
        match self {
            Self::Archive => mail_core::i18n::tr("归档", "Archive"),
            Self::Junk => mail_core::i18n::tr("垃圾邮件", "Junk"),
            Self::Trash => mail_core::i18n::tr("已删除", "Deleted"),
        }
    }
}

/// 一封邮件在本地邮箱中的位置。
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Place<'a> {
    /// 收件箱、已发送，或在服务器上搜索时下载、不属于任何已同步文件夹的邮件。
    Conversation,
    Draft(&'a DraftLocation),
    Filed(SpecialFolder),
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SyncState {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
    #[serde(default)]
    pub delta_links: BTreeMap<String, String>,
    /// 首次 Outlook 同步中已提交页的后续地址；最后一页改存 delta_links。
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub graph_next_links: BTreeMap<String, String>,
    /// 迁移时可能被旧文件名改写的 Graph ID，需要按文件夹恢复。
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub refresh_graph_ids: BTreeSet<String>,
    #[serde(default)]
    pub imap: BTreeMap<String, ImapFolderState>,
    /// 只包含收件箱中未读邮件的存储键。None 表示尚未从服务商取得状态。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inbox_unread: Option<BTreeSet<String>>,
    /// None 表示旧检查点还没有记录草稿所属的文件夹。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub draft_keys: Option<BTreeMap<String, DraftLocation>>,
    /// 归档、垃圾邮件和已删除中的邮件键，随各文件夹的同步一起提交。
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub filed: BTreeMap<SpecialFolder, BTreeSet<String>>,
    /// 归档、垃圾邮件和已删除中未读邮件的存储键。没有某个文件夹的记录表示还没取得它的未读状态。
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub filed_unread: BTreeMap<SpecialFolder, BTreeSet<String>>,
    /// 组成按人列表的文件夹（收件箱、已发送）中加了旗标的邮件键，按文件夹记录。
    /// 没有某个文件夹的记录表示还没从服务商取得它的旗标状态。
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub flagged: BTreeMap<String, BTreeSet<String>>,
}

impl SyncState {
    /// 所有文件夹中加了旗标的邮件键。
    pub fn flagged_keys(&self) -> BTreeSet<String> {
        self.flagged.values().flatten().cloned().collect()
    }

    /// 草稿优先；不在三个文件夹中的邮件归入对话。
    pub fn place(&self, key: &str) -> Place<'_> {
        if let Some(location) = self.draft_keys.as_ref().and_then(|d| d.get(key)) {
            return Place::Draft(location);
        }
        self.filed
            .iter()
            .find(|(_, keys)| keys.contains(key))
            .map_or(Place::Conversation, |(folder, _)| Place::Filed(*folder))
    }
}

pub struct Store(Connection);

impl Store {
    pub fn open(dir: &Path) -> Result<Self, Error> {
        fs::create_dir_all(dir)?;
        let mut conn = Connection::open(database(dir))?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut version: i64 = tx.pragma_query_value(None, "user_version", |row| row.get(0))?;
        if version == 0 {
            import_legacy(&tx, dir)?;
            version = 1;
        }
        if version == 1 {
            // 版本 2 增加全文索引，升级时为已有邮件建立索引。
            search::install(&tx)?;
            tx.pragma_update(None, "user_version", 2)?;
            version = 2;
        }
        if version != SCHEMA_VERSION {
            return Err(Error::Version(version));
        }
        tx.commit()?;
        Ok(Self(conn))
    }

    /// 同一目录只同步一个服务商账号，旧检查点在成功登录后首次绑定。
    pub fn bind_account(&mut self, provider: &str, address: &str) -> Result<(), Error> {
        let mut update = self.begin_folder()?;
        let account = format!("{provider}:{}", address.trim().to_lowercase());
        let state = &mut update.state;
        if state.account.as_ref().is_some_and(|old| old != &account)
            || (provider == "gmail" && !state.delta_links.is_empty())
            || (provider == "outlook" && !state.imap.is_empty())
        {
            return Err(Error::AccountMismatch);
        }
        if state.account.is_none() {
            state.account = Some(account);
            update.commit()?;
        }
        Ok(())
    }

    pub fn begin_folder(&mut self) -> Result<FolderUpdate<'_>, Error> {
        let tx = self
            .0
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let json: String =
            tx.query_row("SELECT json FROM checkpoint WHERE id=1", [], |r| r.get(0))?;
        let state = serde_json::from_str(&json)?;
        Ok(FolderUpdate { tx, state })
    }
}

fn import_legacy(tx: &Transaction<'_>, dir: &Path) -> Result<(), Error> {
    let mut state: SyncState = match fs::read(dir.join("sync-state.json")) {
        Ok(bytes) => serde_json::from_slice(&bytes)?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => SyncState::default(),
        Err(e) => return Err(e.into()),
    };
    tx.execute_batch("CREATE TABLE messages (key TEXT PRIMARY KEY NOT NULL, mime BLOB NOT NULL, legacy INTEGER NOT NULL);
                      CREATE TABLE checkpoint (id INTEGER PRIMARY KEY CHECK(id=1), json TEXT NOT NULL);")?;
    let mut ambiguous_ids = false;
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        if path
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("eml"))
            && fs::metadata(&path)?.is_file()
        {
            let key = path.file_name().unwrap().to_string_lossy();
            // 老版 Graph 文件名中的下划线可能是改写过的服务端 ID。重取一次映射后才可可靠地回复。
            ambiguous_ids |= key.contains('_');
            tx.execute(
                "INSERT INTO messages VALUES (?1, ?2, 1)",
                params![key, fs::read(&path)?],
            )?;
        }
    }
    if ambiguous_ids {
        state
            .refresh_graph_ids
            .extend(state.delta_links.keys().cloned());
    }
    // 缺失的旧 IMAP 文件应由下次同步重新下载。
    let mut exists = tx.prepare("SELECT EXISTS(SELECT 1 FROM messages WHERE key=?1)")?;
    for folder in state.imap.values_mut() {
        let mut present = BTreeMap::new();
        for (uid, key) in std::mem::take(&mut folder.files) {
            if exists.query_row([&key], |r| r.get::<_, bool>(0))? {
                present.insert(uid, key);
            }
        }
        folder.files = present;
    }
    tx.execute(
        "INSERT INTO checkpoint VALUES (1, ?1)",
        [serde_json::to_string(&state)?],
    )?;
    tx.pragma_update(None, "user_version", 1)?;
    Ok(())
}

/// 按键有序读取 MIME，每次只加载一封。没有已提交的数据库时返回 false，调用方仍可读旧目录。
pub fn visit_messages(dir: &Path, mut visit: impl FnMut(String, Vec<u8>)) -> Result<bool, Error> {
    visit_mailbox(dir, |key, raw, _| visit(key, raw))
}

/// 在同一读事务中读取邮件及其草稿标记；三个文件夹中的邮件也作为普通邮件返回。
pub fn visit_mailbox(
    dir: &Path,
    mut visit: impl FnMut(String, Vec<u8>, Option<&DraftLocation>),
) -> Result<bool, Error> {
    visit_placed(dir, |key, raw, place| {
        let draft = match place {
            Place::Draft(location) => Some(location),
            _ => None,
        };
        visit(key, raw, draft)
    })
}

/// 在同一读事务中读取邮件及其位置（对话、草稿或三个文件夹之一）。
pub fn visit_placed(
    dir: &Path,
    mut visit: impl FnMut(String, Vec<u8>, Place<'_>),
) -> Result<bool, Error> {
    let Some((conn, _)) = read_connection(dir)? else {
        return Ok(false);
    };
    let tx = conn.unchecked_transaction()?;
    let state = read_state(&tx)?;
    let mut query = tx.prepare("SELECT key, mime FROM messages ORDER BY key")?;
    let mut rows = query.query([])?;
    while let Some(row) = rows.next()? {
        let key: String = row.get(0)?;
        let place = state.place(&key);
        visit(key, row.get(1)?, place);
    }
    Ok(true)
}

/// 邮箱数据库的路径。目录中只有改名前的数据库时先把它改名；无法改名时（例如目录只读，
/// 或上次异常退出留下了回滚日志，要先由 SQLite 恢复）这次仍使用旧文件。
fn database(dir: &Path) -> PathBuf {
    let path = dir.join(DATABASE);
    let legacy = dir.join(LEGACY_DATABASE);
    if path.exists() || !legacy.exists() {
        return path;
    }
    if dir.join(format!("{LEGACY_DATABASE}-journal")).exists() {
        return legacy;
    }
    match fs::rename(&legacy, &path) {
        Ok(()) => path,
        Err(_) => legacy,
    }
}

/// 返回只读连接和数据库版本；版本 1 的邮箱可以浏览，但要等下次同步升级后才有全文索引。
fn read_connection(dir: &Path) -> Result<Option<(Connection, i64)>, Error> {
    let path = database(dir);
    if !path.try_exists()? {
        return Ok(None);
    }
    let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let version = conn.pragma_query_value(None, "user_version", |row| row.get(0))?;
    match version {
        0 => return Ok(None),
        1 | SCHEMA_VERSION => (),
        version => return Err(Error::Version(version)),
    }
    Ok(Some((conn, version)))
}

fn read_state(conn: &Connection) -> Result<SyncState, Error> {
    let json: String = conn.query_row("SELECT json FROM checkpoint WHERE id=1", [], |row| {
        row.get(0)
    })?;
    Ok(serde_json::from_str(&json)?)
}

/// 读取一封邮件的 MIME 原文（键含 `.eml`）。
pub fn read_message(dir: &Path, key: &str) -> Result<Option<Vec<u8>>, Error> {
    let Some((conn, _)) = read_connection(dir)? else {
        return Ok(None);
    };
    match conn.query_row("SELECT mime FROM messages WHERE key=?1", [key], |row| {
        row.get(0)
    }) {
        Ok(mime) => Ok(Some(mime)),
        Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
        Err(e) => Err(e.into()),
    }
}

/// 读取最近一次成功同步的收件箱未读标记，无需加载 MIME。
pub fn inbox_unread(dir: &Path) -> Result<BTreeSet<String>, Error> {
    let Some((conn, _)) = read_connection(dir)? else {
        return Ok(BTreeSet::new());
    };
    Ok(read_state(&conn)?.inbox_unread.unwrap_or_default())
}

/// 读取最近一次成功同步的旗标（收件箱和已发送中加了旗标的邮件键），无需加载 MIME。
/// 归档、垃圾邮件和已删除中的未读邮件键，按文件夹给出。
pub fn filed_unread(dir: &Path) -> Result<BTreeMap<SpecialFolder, BTreeSet<String>>, Error> {
    let Some((conn, _)) = read_connection(dir)? else {
        return Ok(BTreeMap::new());
    };
    Ok(read_state(&conn)?.filed_unread)
}

pub fn flagged(dir: &Path) -> Result<BTreeSet<String>, Error> {
    let Some((conn, _)) = read_connection(dir)? else {
        return Ok(BTreeSet::new());
    };
    Ok(read_state(&conn)?.flagged_keys())
}

/// 目录中是否已有建立了全文索引的邮箱数据库。
pub fn has_search_index(dir: &Path) -> Result<bool, Error> {
    Ok(read_connection(dir)?.is_some_and(|(_, version)| version >= SCHEMA_VERSION))
}

/// 在邮箱的全文索引中查找，不含服务商草稿箱、垃圾邮件和已删除中的邮件（归档照常可搜）。
/// 返回 None 表示目录没有已建立索引的数据库，调用方可改用 [`search::MemoryIndex`]。
pub fn search(dir: &Path, query: &str, limit: usize) -> Result<Option<Vec<search::Hit>>, Error> {
    let Some((conn, version)) = read_connection(dir)? else {
        return Ok(None);
    };
    if version < SCHEMA_VERSION {
        return Ok(None);
    }
    let tx = conn.unchecked_transaction()?;
    let state = read_state(&tx)?;
    Ok(Some(search::run(&tx, query, limit, &|key| {
        matches!(
            state.place(key),
            Place::Draft(_) | Place::Filed(SpecialFolder::Junk | SpecialFolder::Trash)
        )
    })?))
}

pub struct FolderUpdate<'a> {
    tx: Transaction<'a>,
    pub state: SyncState,
}

impl FolderUpdate<'_> {
    pub fn insert(&self, key: &str, mime: &[u8]) -> Result<bool, Error> {
        let inserted = self.tx.execute(
            "INSERT INTO messages VALUES (?1, ?2, 0) ON CONFLICT(key) DO NOTHING",
            params![key, mime],
        )? > 0;
        if inserted {
            search::index(&self.tx, key, mime)?;
        }
        Ok(inserted)
    }

    pub fn contains(&self, key: &str) -> Result<bool, Error> {
        Ok(self.tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM messages WHERE key=?1)",
            [key],
            |r| r.get(0),
        )?)
    }

    pub fn replace(&self, key: &str, mime: &[u8]) -> Result<(), Error> {
        self.tx.execute("INSERT INTO messages VALUES (?1, ?2, 0) ON CONFLICT(key) DO UPDATE SET mime=excluded.mime, legacy=0", params![key, mime])?;
        search::index(&self.tx, key, mime)
    }

    pub fn delete(&self, key: &str) -> Result<bool, Error> {
        let deleted = self
            .tx
            .execute("DELETE FROM messages WHERE key=?1", [key])?
            > 0;
        if deleted {
            search::remove(&self.tx, key)?;
        }
        Ok(deleted)
    }

    /// 旧客户端把 Graph ID 中的部分字符改为下划线，收到真实 ID 后替换旧键。
    pub fn remove_legacy_alias(&self, key: &str, legacy: &str) -> Result<bool, Error> {
        if key == legacy {
            return Ok(false);
        }
        let deleted = self
            .tx
            .execute("DELETE FROM messages WHERE key=?1 AND legacy=1", [legacy])?
            > 0;
        if deleted {
            search::remove(&self.tx, legacy)?;
        }
        Ok(deleted)
    }

    pub fn commit(self) -> Result<(), Error> {
        self.tx.execute(
            "UPDATE checkpoint SET json=?1 WHERE id=1",
            [serde_json::to_string(&self.state)?],
        )?;
        self.tx.commit()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read_messages(dir: &Path) -> Vec<(String, Vec<u8>)> {
        let mut rows = Vec::new();
        assert!(visit_messages(dir, |key, mime| rows.push((key, mime))).unwrap());
        rows
    }

    #[test]
    fn migrates_once_and_rolls_back_uncommitted_folder() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        fs::write(dir.join("gm-4.eml"), [0, 255]).unwrap();
        fs::write(
            dir.join("sync-state.json"),
            r#"{"imap":{"INBOX":{"uid_validity":2,"files":{"3":"gm-4.eml","4":"missing.eml"}}}}"#,
        )
        .unwrap();
        let mut store = Store::open(dir).unwrap();
        {
            let mut update = store.begin_folder().unwrap();
            assert_eq!(update.state.imap["INBOX"].files.len(), 1);
            update.delete("gm-4.eml").unwrap();
            update.insert("gm-5.eml", b"new").unwrap();
            update.state.imap.clear();
        }
        assert_eq!(read_messages(dir), vec![("gm-4.eml".into(), vec![0, 255])]);
        let mut update = store.begin_folder().unwrap();
        assert_eq!(update.state.imap["INBOX"].files[&3], "gm-4.eml");
        update.delete("gm-4.eml").unwrap();
        update.state.imap.clear();
        update.commit().unwrap();
        drop(store);
        let mut reopened = Store::open(dir).unwrap();
        assert!(read_messages(dir).is_empty());
        assert!(reopened.begin_folder().unwrap().state.imap.is_empty());
        assert!(dir.join("gm-4.eml").exists());
    }

    #[test]
    fn recovers_graph_ids_without_overwriting_a_distinct_message() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        fs::write(dir.join("a_b.eml"), b"old").unwrap();
        fs::write(
            dir.join("sync-state.json"),
            br#"{"delta_links":{"inbox":"cursor"}}"#,
        )
        .unwrap();
        let mut store = Store::open(dir).unwrap();
        let update = store.begin_folder().unwrap();
        assert!(update.state.refresh_graph_ids.contains("inbox"));
        assert_eq!(update.state.delta_links["inbox"], "cursor");
        assert!(update.remove_legacy_alias("a/b.eml", "a_b.eml").unwrap());
        update.replace("a/b.eml", b"slash").unwrap();
        update.replace("a_b.eml", b"underscore").unwrap();
        assert!(!update.remove_legacy_alias("a+b.eml", "a_b.eml").unwrap());
        update.commit().unwrap();
        assert_eq!(
            read_messages(dir),
            vec![
                ("a/b.eml".into(), b"slash".to_vec()),
                ("a_b.eml".into(), b"underscore".to_vec()),
            ]
        );
    }

    #[test]
    fn renames_the_database_written_before_the_rename() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        {
            let mut store = Store::open(dir).unwrap();
            let update = store.begin_folder().unwrap();
            update.insert("a.eml", &mail("Hi", "body")).unwrap();
            update.commit().unwrap();
        }
        fs::rename(dir.join(DATABASE), dir.join(LEGACY_DATABASE)).unwrap();
        // 回滚日志还在时先用旧文件，交给 SQLite 恢复。
        fs::write(dir.join(format!("{LEGACY_DATABASE}-journal")), b"").unwrap();
        assert_eq!(database(dir), dir.join(LEGACY_DATABASE));
        fs::remove_file(dir.join(format!("{LEGACY_DATABASE}-journal"))).unwrap();
        assert_eq!(
            read_message(dir, "a.eml").unwrap(),
            Some(mail("Hi", "body"))
        );
        assert!(dir.join(DATABASE).is_file() && !dir.join(LEGACY_DATABASE).exists());
    }

    fn mail(subject: &str, body: &str) -> Vec<u8> {
        format!("From: Maya <maya@example.com>\r\nTo: lin@example.com\r\nSubject: {subject}\r\nDate: Tue, 3 Mar 2026 10:00:00 +0000\r\n\r\n{body}").into_bytes()
    }

    fn found(dir: &Path, query: &str) -> Option<Vec<String>> {
        search(dir, query, 10)
            .unwrap()
            .map(|hits| hits.into_iter().map(|h| h.key).collect())
    }

    #[test]
    fn upgrades_version_one_and_keeps_the_index_in_the_folder_transaction() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        {
            let conn = Connection::open(dir.join(DATABASE)).unwrap();
            conn.execute_batch("CREATE TABLE messages (key TEXT PRIMARY KEY NOT NULL, mime BLOB NOT NULL, legacy INTEGER NOT NULL);
                CREATE TABLE checkpoint (id INTEGER PRIMARY KEY CHECK(id=1), json TEXT NOT NULL);
                INSERT INTO checkpoint VALUES (1, '{}'); PRAGMA user_version=1;").unwrap();
            conn.execute(
                "INSERT INTO messages VALUES ('old.eml', ?1, 0)",
                [mail("Pilot pricing", "最多优惠 5%")],
            )
            .unwrap();
        }
        // 旧版本仍可浏览，但要由同步升级后才能搜索。
        assert_eq!(read_messages(dir).len(), 1);
        assert_eq!(found(dir, "pilot"), None);
        assert!(!has_search_index(dir).unwrap());
        assert_eq!(
            read_message(dir, "old.eml").unwrap(),
            Some(mail("Pilot pricing", "最多优惠 5%"))
        );
        assert_eq!(read_message(dir, "none.eml").unwrap(), None);
        let mut store = Store::open(dir).unwrap();
        assert_eq!(found(dir, "优惠"), Some(vec!["old.eml".into()]));
        assert!(has_search_index(dir).unwrap());
        {
            let update = store.begin_folder().unwrap();
            update
                .insert("new.eml", &mail("Lunch", "pilot notes"))
                .unwrap();
            update.delete("old.eml").unwrap();
        }
        assert_eq!(found(dir, "pilot"), Some(vec!["old.eml".into()]));
        let mut update = store.begin_folder().unwrap();
        update
            .insert("new.eml", &mail("Lunch", "pilot notes"))
            .unwrap();
        update
            .insert("draft.eml", &mail("Re: Pilot", "draft text"))
            .unwrap();
        update
            .replace("old.eml", &mail("Pilot pricing", "now 3%"))
            .unwrap();
        update.state.draft_keys = Some(BTreeMap::from([(
            "draft.eml".into(),
            DraftLocation::Outlook { etag: None },
        )]));
        update.commit().unwrap();
        assert_eq!(
            found(dir, "pilot"),
            Some(vec!["old.eml".into(), "new.eml".into()])
        );
        assert_eq!(found(dir, "优惠"), Some(vec![]));
        assert_eq!(found(dir, "3%"), Some(vec!["old.eml".into()]));
        let update = store.begin_folder().unwrap();
        update.delete("new.eml").unwrap();
        update.commit().unwrap();
        assert_eq!(found(dir, "notes"), Some(vec![]));
        drop(store);
        Store::open(dir).unwrap();
        assert_eq!(found(dir, "pilot"), Some(vec!["old.eml".into()]));
    }

    #[test]
    fn retries_failed_import_after_the_checkpoint_is_repaired() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        fs::write(dir.join("a.eml"), b"mail").unwrap();
        fs::write(dir.join("sync-state.json"), b"{").unwrap();
        assert!(matches!(Store::open(dir), Err(Error::State(_))));
        assert!(!visit_messages(dir, |_, _| panic!("迁移未完成")).unwrap());
        fs::write(dir.join("sync-state.json"), b"{}").unwrap();
        Store::open(dir).unwrap();
        assert_eq!(read_messages(dir), vec![("a.eml".into(), b"mail".to_vec())]);
    }
}
