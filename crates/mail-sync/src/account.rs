//! 账号配置（JSON 文件）与基于它的同步、回信操作，供命令行和桌面界面共用。
//!
//! 账号文件只保存“连到哪里”，不保存任何机密；令牌和应用专用密码来自系统凭据管理器
//! （Gmail 也可用环境变量 `PARLEY_GMAIL_APP_PASSWORD`）。
//!
//! ```json
//! { "kind": "gmail", "address": "lin@example.com", "mock": "127.0.0.1:1143:1025" }
//! { "kind": "outlook", "address": "lin@outlook.com", "client_id": "…", "base": "http://127.0.0.1:8901" }
//! ```

use crate::SyncError;
use crate::compose::ReplyDraft;
use crate::credentials::{
    SecretStore, load_outlook_tokens, save_gmail_password, save_outlook_tokens,
};
use crate::gmail::{GmailConfig, forward_gmail, reply_gmail, send_new_gmail, sync_gmail_to_dir};
use crate::maildir::{SyncStats, sync_outlook_to_dir};
use crate::oauth::{OutlookConfig, begin_login};
use crate::outlook::OutlookClient;
use crate::send::SendReport;
use mail_core::{Email, Mailbox};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Google 登录用哪个桌面应用 OAuth 客户端。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GoogleClient {
    /// 沿用该账号上次连接时存入凭据管理器的客户端。
    Saved,
    /// 从 Google Cloud 下载的 Desktop app JSON 文件。
    File(PathBuf),
    /// 直接填写的客户端 ID 和密钥。
    Manual {
        client_id: String,
        client_secret: String,
    },
}

impl GoogleClient {
    /// 由表单字段确定客户端：ID 和密钥需同时填写，且不能与 JSON 路径同时使用；都为空时沿用已存配置。
    pub fn from_fields(path: &str, client_id: &str, client_secret: &str) -> Result<Self, String> {
        let (path, id, secret) = (path.trim(), client_id.trim(), client_secret.trim());
        match (path.is_empty(), id.is_empty(), secret.is_empty()) {
            (true, true, true) => Ok(Self::Saved),
            (false, true, true) => Ok(Self::File(path.into())),
            (true, false, false) => Ok(Self::Manual {
                client_id: id.to_owned(),
                client_secret: secret.to_owned(),
            }),
            (true, _, _) => Err(mail_core::i18n::tr(
                "请同时填写客户端 ID 和客户端密钥",
                "Enter both the client ID and the client secret",
            )
            .into()),
            (false, _, _) => Err(mail_core::i18n::tr(
                "请填写客户端 ID 和密钥，或选择 JSON 文件，二者选一",
                "Enter a client ID and secret or choose a JSON file, not both",
            )
            .into()),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AccountConfig {
    Outlook {
        address: String,
        #[serde(skip)]
        aliases: Vec<String>,
        client_id: String,
        /// 登录与 Graph 的基地址；为空时连接真实的微软服务。
        #[serde(default)]
        base: Option<String>,
        /// 首次同步只取最近多少天；为空时 7 天，0 表示全部。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        days: Option<u32>,
    },
    Gmail {
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        google_oauth: bool,
        address: String,
        #[serde(skip)]
        aliases: Vec<String>,
        /// 本机模拟服务（明文）：`主机:IMAP端口:SMTP端口`；为空时连接真实的 Gmail。
        #[serde(default)]
        mock: Option<String>,
        /// 只同步最近多少天；为空时 90 天，0 表示全部。
        #[serde(default)]
        days: Option<u32>,
    },
}

impl AccountConfig {
    pub fn load(path: &Path) -> Result<Self, SyncError> {
        let text = std::fs::read_to_string(path)?;
        serde_json::from_str(&text).map_err(|e| {
            SyncError::Protocol(mail_core::t!(
                "账号文件 {} 格式无效：{e}",
                "Account file {} is invalid: {e}",
                path.display()
            ))
        })
    }

    pub fn address(&self) -> &str {
        match self {
            AccountConfig::Outlook { address, .. } | AccountConfig::Gmail { address, .. } => {
                address
            }
        }
    }

    pub fn aliases(&self) -> &[String] {
        match self {
            Self::Gmail { aliases, .. } | Self::Outlook { aliases, .. } => aliases,
        }
    }
    pub fn with_aliases(mut self, values: &[String]) -> Self {
        match &mut self {
            Self::Gmail { aliases, .. } | Self::Outlook { aliases, .. } => {
                *aliases = values.to_vec()
            }
        }
        self
    }
    pub fn sender(&self, selected: Option<&str>) -> Result<&str, SyncError> {
        let address = selected.unwrap_or(self.address());
        std::iter::once(self.address())
            .chain(self.aliases().iter().map(String::as_str))
            .find(|a| a.eq_ignore_ascii_case(address))
            .ok_or_else(|| {
                SyncError::Protocol(mail_core::t!("请先在此账号配置发件别名 {address}，或重新选择发件地址", "Set up {address} as a sending alias for this account first, or choose another From address"
                ))
            })
    }

    fn resolved_draft(&self, draft: &ReplyDraft) -> Result<ReplyDraft, SyncError> {
        let sender = self.sender(draft.sender.as_deref())?;
        Ok(ReplyDraft {
            sender: Some(sender.to_owned()),
            ..draft.clone()
        })
    }

    fn outlook_config(&self) -> Option<OutlookConfig> {
        match self {
            AccountConfig::Outlook {
                client_id,
                base,
                days,
                ..
            } => {
                let mut config = match base {
                    Some(b) => OutlookConfig::with_base(b, b, client_id),
                    None => OutlookConfig::microsoft(client_id),
                };
                config.since_days = match days {
                    Some(0) => None,
                    Some(d) => Some(*d),
                    None => config.since_days,
                };
                Some(config)
            }
            _ => None,
        }
    }

    fn gmail_config(&self, store: &dyn SecretStore) -> Result<Option<GmailConfig>, SyncError> {
        if !matches!(self, Self::Gmail { .. }) {
            return Ok(None);
        }
        if matches!(
            self,
            Self::Gmail {
                google_oauth: true,
                ..
            }
        ) {
            let tokens = crate::google::Grant::saved_tokens(store, self.address())?;
            return self.gmail_with_tokens(tokens).map(Some);
        }
        let password = store.gmail_password(self.address())?.ok_or_else(|| {
            SyncError::Auth(
                mail_core::i18n::tr(
                    "没有保存应用专用密码，请在账号设置中连接 Gmail",
                    "No app password is saved. Connect Gmail in the account settings",
                )
                .into(),
            )
        })?;
        self.gmail_with_password(&password).map(Some)
    }

    fn gmail_with_tokens(&self, tokens: crate::oauth::Tokens) -> Result<GmailConfig, SyncError> {
        if matches!(self, Self::Gmail { mock: Some(_), .. }) {
            return Err(SyncError::Auth(
                mail_core::i18n::tr(
                    "Google 登录只支持真实 Gmail 服务器",
                    "Google sign-in requires the Gmail servers",
                )
                .into(),
            ));
        }
        let mut config = self.gmail_with_password("")?;
        config.google_tokens = Some(tokens);
        Ok(config)
    }

    fn gmail_with_password(&self, password: &str) -> Result<GmailConfig, SyncError> {
        let Self::Gmail {
            address,
            mock,
            days,
            ..
        } = self
        else {
            return Err(SyncError::Protocol(
                mail_core::i18n::tr("请选择 Gmail 账号", "Choose a Gmail account").into(),
            ));
        };
        let mut config = match mock {
            Some(spec) => {
                let parts: Vec<&str> = spec.split(':').collect();
                let [host, imap, smtp] = parts.as_slice() else {
                    return Err(SyncError::Protocol(
                        mail_core::i18n::tr(
                            "mock 的格式是 主机:IMAP端口:SMTP端口",
                            "mock must be host:IMAP-port:SMTP-port",
                        )
                        .into(),
                    ));
                };
                let port = |p: &str| {
                    p.parse::<u16>().map_err(|_| {
                        SyncError::Protocol(mail_core::t!("端口无效：{p}", "Invalid port: {p}"))
                    })
                };
                GmailConfig::plain(host, port(imap)?, port(smtp)?, address, password)
            }
            None => GmailConfig::gmail(address, password),
        };
        config.since_days = match days {
            Some(0) => None,
            Some(d) => Some(*d),
            None => config.since_days,
        };
        Ok(config)
    }

    /// 取得已登录的 Outlook 客户端：优先用保存的令牌；没有或失效时打开系统浏览器登录。
    fn outlook_client(
        &self,
        store: &dyn SecretStore,
        login: LoginMode,
    ) -> Result<OutlookClient, SyncError> {
        let config = self.outlook_config().expect("outlook account");
        let saved = match load_outlook_tokens(store, self.address()) {
            Err(e) if login == LoginMode::SavedOnly => return Err(e),
            other => other.unwrap_or(None),
        };
        if let Some(tokens) = saved {
            let mut client = OutlookClient::new(config.clone(), tokens);
            match client.me() {
                Ok((_, address)) => return self.verify_login(client, &address),
                Err(e) if login == LoginMode::SavedOnly => return Err(e),
                Err(_) => (),
            }
        }
        if login == LoginMode::SavedOnly {
            return Err(SyncError::Auth(
                mail_core::i18n::tr(
                    "请在账号设置中登录 Outlook",
                    "Sign in to Outlook in the account settings",
                )
                .into(),
            ));
        }
        self.login_outlook(config)
    }

    fn login_outlook(&self, config: OutlookConfig) -> Result<OutlookClient, SyncError> {
        let login = begin_login(&config)?;
        webbrowser::open(&login.authorize_url).map_err(|e| {
            SyncError::Auth(mail_core::t!(
                "无法打开微软登录页：{e}",
                "Cannot open the Microsoft sign-in page: {e}"
            ))
        })?;
        let tokens = login.finish(&config, Duration::from_secs(300))?;
        let mut client = OutlookClient::new(config, tokens);
        let (_, address) = client.me()?;
        self.verify_login(client, &address)
    }

    fn verify_login(
        &self,
        client: OutlookClient,
        address: &str,
    ) -> Result<OutlookClient, SyncError> {
        if self.address().trim().eq_ignore_ascii_case(address.trim()) {
            Ok(client)
        } else {
            Err(SyncError::Auth(
                mail_core::i18n::tr(
                    "登录的 Outlook 邮箱与账号文件不一致",
                    "The Outlook mailbox you signed in to doesn't match the account file",
                )
                .into(),
            ))
        }
    }

    /// 验证用户刚输入的凭据并同步缓存，成功后才替换系统中保存的凭据。Google 登录传入桌面客户端 JSON 路径（空值沿用已存配置）；直接填客户端 ID 和密钥请用 `connect_google_with_progress`。
    pub fn connect(
        &self,
        store: &dyn SecretStore,
        dir: &Path,
        credential: &str,
    ) -> Result<(), SyncError> {
        self.connect_with_progress(store, dir, credential, &mut |_| {})
    }

    pub fn connect_with_progress(
        &self,
        store: &dyn SecretStore,
        dir: &Path,
        credential: &str,
        progress: &mut dyn FnMut(usize),
    ) -> Result<(), SyncError> {
        match self {
            Self::Gmail {
                google_oauth: true, ..
            } => {
                let client = match credential.trim() {
                    "" => GoogleClient::Saved,
                    path => GoogleClient::File(path.into()),
                };
                self.connect_google_with_progress(store, dir, &client, progress)
            }
            Self::Gmail { .. } => {
                let config = self.gmail_with_password(credential)?;
                crate::gmail::sync_gmail_with_progress(&config, dir, progress)?;
                save_gmail_password(store, self.address(), credential)
            }
            Self::Outlook { .. } => {
                let mut client =
                    self.login_outlook(self.outlook_config().expect("outlook account"))?;
                crate::maildir::sync_outlook_with_progress(&mut client, dir, progress)?;
                save_outlook_tokens(store, self.address(), client.tokens())
            }
        }
    }

    /// 用指定的桌面应用客户端在浏览器中授权 Google，并同步邮件；成功后才保存凭据。
    pub fn connect_google_with_progress(
        &self,
        store: &dyn SecretStore,
        dir: &Path,
        client: &GoogleClient,
        progress: &mut dyn FnMut(usize),
    ) -> Result<(), SyncError> {
        let grant = crate::google::Grant::sign_in(store, self.address(), client)?;
        let config = self.gmail_with_tokens(grant.tokens.clone())?;
        crate::gmail::sync_gmail_with_progress(&config, dir, progress)?;
        grant.save(store, self.address())
    }

    pub fn connection<'a>(
        &'a self,
        store: &'a dyn SecretStore,
        login: LoginMode,
    ) -> Result<SyncConnection<'a>, SyncError> {
        let provider = match self {
            Self::Gmail { .. } => {
                Provider::Gmail(self.gmail_config(store)?.expect("gmail account"))
            }
            Self::Outlook { .. } => Provider::Outlook(Box::new(self.outlook_client(store, login)?)),
        };
        Ok(SyncConnection {
            provider,
            store,
            account: self,
        })
    }

    pub fn sync(&self, store: &dyn SecretStore, dir: &Path) -> Result<SyncStats, SyncError> {
        self.connection(store, LoginMode::Interactive)?
            .sync(dir, false)
    }

    pub fn sync_for_draft_exchange(
        &self,
        store: &dyn SecretStore,
        dir: &Path,
    ) -> Result<SyncStats, SyncError> {
        self.connection(store, LoginMode::Interactive)?
            .sync(dir, true)
    }

    pub fn write_reply_draft(
        &self,
        store: &dyn SecretStore,
        dir: &Path,
        original: &Email,
        original_id: &str,
        existing: Option<&mail_store::drafts::RemoteDraft>,
        draft: Option<&ReplyDraft>,
    ) -> Result<Option<String>, SyncError> {
        self.connection(store, LoginMode::Interactive)?
            .write_reply_draft(dir, original, original_id, existing, draft)
    }

    /// 发送已经同步过的 Outlook 草稿，保留原来的草稿标识和 Message-ID。
    pub fn send_saved_outlook(
        &self,
        store: &dyn SecretStore,
        remote: &mail_store::drafts::RemoteDraft,
        draft: &ReplyDraft,
    ) -> Result<SendReport, SyncError> {
        let draft = &self.resolved_draft(draft)?;
        let mail_store::DraftLocation::Outlook { etag: Some(etag) } = &remote.location else {
            return Err(SyncError::Protocol(
                mail_core::i18n::tr(
                    "缺少 Outlook 草稿版本",
                    "The Outlook draft version is missing",
                )
                .into(),
            ));
        };
        let message_id = remote.message_id.as_ref().ok_or_else(|| {
            SyncError::Protocol(
                mail_core::i18n::tr(
                    "缺少 Outlook 草稿的 Message-ID",
                    "The Outlook draft's Message-ID is missing",
                )
                .into(),
            )
        })?;
        let mut client = self.outlook_client(store, LoginMode::Interactive)?;
        let result = client
            .write_reply_draft(
                "",
                Some((&remote.key, etag)),
                Some(draft),
                remote.content.html.contains("<img"),
            )
            .map(|_| SendReport {
                status: client.send_draft(&remote.key, message_id),
                message_id: message_id.clone(),
                draft_id: Some(remote.key.clone()),
            });
        let _ = save_outlook_tokens(store, self.address(), client.tokens());
        result
    }

    /// 发出一封新邮件或转发。`retry` 是上一次未确认发出的结果：Outlook 沿用已创建的草稿重新发送，
    /// 避免在草稿箱留下重复的邮件；Gmail 重新生成并发出。
    pub fn send_new(
        &self,
        store: &dyn SecretStore,
        from_name: Option<&str>,
        subject: &str,
        draft: &ReplyDraft,
        forward: Option<&Forward<'_>>,
        retry: Option<&SendReport>,
    ) -> Result<SendReport, SyncError> {
        match self {
            AccountConfig::Outlook { .. } => {
                let draft = &self.resolved_draft(draft)?;
                let mut client = self.outlook_client(store, LoginMode::Interactive)?;
                let report = match retry {
                    Some(SendReport {
                        draft_id: Some(id),
                        message_id,
                        ..
                    }) => SendReport {
                        status: client.send_draft(id, message_id),
                        message_id: message_id.clone(),
                        draft_id: Some(id.clone()),
                    },
                    _ => match forward {
                        Some(f) => client.forward(f.id, subject, draft)?,
                        None => client.send_new(subject, draft)?,
                    },
                };
                let _ = save_outlook_tokens(store, self.address(), client.tokens());
                Ok(report)
            }
            AccountConfig::Gmail { .. } => {
                let config = self.gmail_config(store)?.expect("gmail account");
                let from = Mailbox::new(from_name, self.sender(draft.sender.as_deref())?);
                match forward {
                    Some(f) => forward_gmail(&config, f.original, f.raw, &from, subject, draft),
                    None => send_new_gmail(&config, &from, subject, draft),
                }
            }
        }
    }

    /// 发送已经同步过的 Outlook 新邮件或转发草稿：按版本写入最新内容后发送同一封草稿，
    /// 服务端保留的转发附件随之发出。
    pub fn send_saved_new_outlook(
        &self,
        store: &dyn SecretStore,
        remote: &mail_store::compose::RemoteNew,
        subject: &str,
        draft: &ReplyDraft,
    ) -> Result<SendReport, SyncError> {
        let draft = &self.resolved_draft(draft)?;
        let mail_store::DraftLocation::Outlook { etag: Some(etag) } = &remote.location else {
            return Err(SyncError::Protocol(
                mail_core::i18n::tr(
                    "缺少 Outlook 草稿版本",
                    "The Outlook draft version is missing",
                )
                .into(),
            ));
        };
        let message_id = remote.message_id.clone().ok_or_else(|| {
            SyncError::Protocol(
                mail_core::i18n::tr(
                    "缺少 Outlook 草稿的 Message-ID",
                    "The Outlook draft's Message-ID is missing",
                )
                .into(),
            )
        })?;
        let mut client = self.outlook_client(store, LoginMode::Interactive)?;
        let result = client
            .write_new_draft(
                Some((&remote.key, etag)),
                None,
                subject,
                Some(draft),
                remote.content.html.contains("<img"),
            )
            .map(|_| SendReport {
                status: client.send_draft(&remote.key, &message_id),
                message_id: message_id.clone(),
                draft_id: Some(remote.key.clone()),
            });
        let _ = save_outlook_tokens(store, self.address(), client.tokens());
        result
    }

    /// 回复 `original`。`original_id` 是原信的服务端标识，Outlook 用它找到原信。
    pub fn reply(
        &self,
        store: &dyn SecretStore,
        original: &Email,
        original_id: &str,
        from_name: Option<&str>,
        draft: &ReplyDraft,
    ) -> Result<SendReport, SyncError> {
        match self {
            AccountConfig::Outlook { .. } => {
                let draft = &self.resolved_draft(draft)?;
                let mut client = self.outlook_client(store, LoginMode::Interactive)?;
                let report = client.reply_all(original_id, draft)?;
                let _ = save_outlook_tokens(store, self.address(), client.tokens());
                Ok(report)
            }
            AccountConfig::Gmail { .. } => {
                let config = self.gmail_config(store)?.expect("gmail account");
                let from = Mailbox::new(from_name, self.sender(draft.sender.as_deref())?);
                reply_gmail(&config, original, &from, draft)
            }
        }
    }
}

/// 应用专用密码登录的 Gmail 账号无法访问日历。
fn no_calendar() -> SyncError {
    SyncError::Auth(
        mail_core::i18n::tr(
            "此账号用应用专用密码登录，无法修改日历。请在“设置 › 邮箱账号”中重新连接，选择“Google（邮箱和日历）”",
            "This account signs in with an app password and can't change the calendar. Reconnect it in Settings › Mail accounts and select Google (mail and calendar)",
        )
        .into(),
    )
}

/// 要转发的原信：Outlook 按服务端标识转发，Gmail 用原信 MIME 生成转发并附上附件。
pub struct Forward<'a> {
    pub original: &'a Email,
    pub id: &'a str,
    pub raw: &'a [u8],
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum LoginMode {
    Interactive,
    SavedOnly,
}

enum Provider {
    Gmail(GmailConfig),
    Outlook(Box<OutlookClient>),
}

/// 一轮同步内复用同一登录，后台任务只能使用已保存的凭据。
pub struct SyncConnection<'a> {
    provider: Provider,
    store: &'a dyn SecretStore,
    account: &'a AccountConfig,
}

impl Drop for SyncConnection<'_> {
    fn drop(&mut self) {
        if let Provider::Outlook(client) = &self.provider {
            let _ = save_outlook_tokens(self.store, self.account.address(), client.tokens());
        }
    }
}

impl SyncConnection<'_> {
    pub fn sync(&mut self, dir: &Path, recover_drafts: bool) -> Result<SyncStats, SyncError> {
        match &mut self.provider {
            Provider::Outlook(client) => sync_outlook_to_dir(client, dir),
            Provider::Gmail(config) if recover_drafts => {
                crate::gmail::sync_for_draft_exchange(config, dir)
            }
            Provider::Gmail(config) => sync_gmail_to_dir(config, dir),
        }
    }
    /// 在服务器上搜索更早的邮件，把本地还没有的下载进邮箱数据库。
    pub fn search_server(
        &mut self,
        dir: &Path,
        query: &str,
    ) -> Result<crate::ServerSearch, SyncError> {
        match &mut self.provider {
            Provider::Gmail(config) => crate::gmail::search_server_gmail(config, dir, query),
            Provider::Outlook(client) => {
                if query.trim().is_empty() {
                    return Ok(Default::default());
                }
                let ids = client.search(query, crate::SERVER_SEARCH_LIMIT)?;
                let mut store = mail_store::Store::open(dir)?;
                store.bind_account("outlook", self.account.address())?;
                let update = store.begin_folder()?;
                let mut result = crate::ServerSearch {
                    found: ids.len(),
                    downloaded: 0,
                };
                for id in ids {
                    let key = format!("{id}.eml");
                    if !update.contains(&key)? {
                        let raw = client.download(&id)?;
                        if update.insert(&key, &raw)? {
                            result.downloaded += 1;
                        }
                    }
                }
                update.commit()?;
                Ok(result)
            }
        }
    }

    /// 账号下的全部日历（主日历在前）；应用专用密码账号只能访问邮件，返回 None。
    pub fn calendar_list(
        &mut self,
    ) -> Result<Option<Vec<crate::calendar::CalendarInfo>>, SyncError> {
        match &mut self.provider {
            Provider::Gmail(config) => config
                .google_tokens
                .as_ref()
                .map(crate::google::calendar_list)
                .transpose(),
            Provider::Outlook(client) => client.calendars().map(Some),
        }
    }

    /// 读取用户选择同步的那些日历（见 [`crate::calendar::load_choice`]）中 `[from, to)` 内的事件。
    /// 日历列表取邮箱目录中缓存的那份，没有时向服务器读取。应用专用密码账号返回 None。
    pub fn calendar(
        &mut self,
        dir: &Path,
        from: i64,
        to: i64,
    ) -> Result<Option<Vec<crate::calendar::CalendarEvent>>, SyncError> {
        let cached = crate::calendar::load_cache(dir, self.account.address())
            .ok()
            .flatten()
            .map(|c| c.calendars)
            .filter(|list| !list.is_empty());
        let list = match cached {
            Some(list) => list,
            None => match self.calendar_list()? {
                Some(list) => list,
                None => return Ok(None),
            },
        };
        self.read_calendars(dir, &list, from, to).map(Some)
    }

    fn read_calendars(
        &mut self,
        dir: &Path,
        list: &[crate::calendar::CalendarInfo],
        from: i64,
        to: i64,
    ) -> Result<Vec<crate::calendar::CalendarEvent>, SyncError> {
        let choice = crate::calendar::load_choice(dir, self.account.address());
        let ids: Vec<String> = list
            .iter()
            .filter(|c| choice.syncs(&c.id))
            .map(|c| c.id.clone())
            .collect();
        match &mut self.provider {
            Provider::Gmail(config) => match &config.google_tokens {
                Some(tokens) => crate::google::calendar(tokens, &ids, from, to),
                None => Ok(Vec::new()),
            },
            Provider::Outlook(client) => {
                let mut events = Vec::new();
                for id in &ids {
                    match client.calendar_view_in(Some(id), from, to) {
                        Ok(found) => events.extend(found),
                        Err(SyncError::Auth(e)) => return Err(SyncError::Auth(e)),
                        // 共享给我的日历读取失败时不影响其他日历；默认日历失败则报告。
                        Err(e) if list.iter().any(|c| c.primary && &c.id == id) => {
                            return Err(e);
                        }
                        Err(_) => {}
                    }
                }
                events.sort_by_key(|e| (e.start, e.end));
                Ok(events)
            }
        }
    }

    /// 把一项日程直接加入账号日历，并更新邮箱目录中的日历缓存。
    /// `calendar` 为 [`crate::calendar::CalendarInfo::id`]，None 时 Outlook 写入默认日历、
    /// Google 登录的 Gmail 写入主日历；应用专用密码账号返回 None，由调用方改用 `.ics` 文件。
    pub fn add_event(
        &mut self,
        dir: &Path,
        calendar: Option<&str>,
        event: &crate::calendar::NewEvent,
    ) -> Result<Option<crate::calendar::CalendarEvent>, SyncError> {
        let created = match &mut self.provider {
            Provider::Outlook(client) => client.create_event(calendar, event)?,
            Provider::Gmail(config) => match &config.google_tokens {
                Some(tokens) => crate::google::create_event(tokens, calendar, event)?,
                None => return Ok(None),
            },
        };
        // 缓存只是离线查看用的副本，更新失败不影响已经写入的日程。
        let _ = crate::calendar::insert_cached(dir, self.account.address(), created.clone());
        Ok(Some(created))
    }

    /// 修改账号日历中的一项日程（`id` 为日历页读到的事件标识），并更新日历缓存。
    pub fn update_event(
        &mut self,
        dir: &Path,
        id: &str,
        event: &crate::calendar::NewEvent,
    ) -> Result<crate::calendar::CalendarEvent, SyncError> {
        let mut saved = match &mut self.provider {
            Provider::Outlook(client) => client.update_event(id, event)?,
            Provider::Gmail(config) => match &config.google_tokens {
                Some(tokens) => crate::google::update_event(tokens, id, event)?,
                None => return Err(no_calendar()),
            },
        };
        // Outlook 的响应不注明所在日历：沿用缓存中原来的。
        if saved.calendar.is_empty()
            && let Ok(Some(cache)) = crate::calendar::load_cache(dir, self.account.address())
            && let Some(old) = cache.events.iter().find(|e| e.id == id)
        {
            saved.calendar.clone_from(&old.calendar);
        }
        let _ = crate::calendar::replace_cached(
            dir,
            self.account.address(),
            Some(id),
            Some(saved.clone()),
        );
        Ok(saved)
    }

    /// 从账号日历中删除一项日程，并从日历缓存中去掉。
    pub fn delete_event(&mut self, dir: &Path, id: &str) -> Result<(), SyncError> {
        match &mut self.provider {
            Provider::Outlook(client) => client.delete_event(id)?,
            Provider::Gmail(config) => match &config.google_tokens {
                Some(tokens) => crate::google::delete_event(tokens, id)?,
                None => return Err(no_calendar()),
            },
        }
        let _ = crate::calendar::replace_cached(dir, self.account.address(), Some(id), None);
        Ok(())
    }

    /// 刷新邮箱目录中的日历缓存（默认范围）：重新读取日历列表，只读取选择同步的日历。
    /// 应用专用密码账号跳过。
    pub fn sync_calendar(
        &mut self,
        dir: &Path,
    ) -> Result<Option<crate::calendar::CalendarCache>, SyncError> {
        use crate::calendar::{CalendarCache, default_window, now, save_cache};
        let fetched_at = now();
        let (from, to) = default_window(fetched_at);
        let Some(calendars) = self.calendar_list()? else {
            return Ok(None);
        };
        let events = self.read_calendars(dir, &calendars, from, to)?;
        let cache = CalendarCache {
            account: self.account.address().to_owned(),
            from,
            to,
            fetched_at,
            events,
            calendars,
        };
        save_cache(dir, &cache)?;
        Ok(Some(cache))
    }

    fn open_store(&self, dir: &Path) -> Result<mail_store::Store, SyncError> {
        let mut store = mail_store::Store::open(dir)?;
        let provider = match self.provider {
            Provider::Gmail(_) => "gmail",
            Provider::Outlook(_) => "outlook",
        };
        store.bind_account(provider, self.account.address())?;
        Ok(store)
    }

    /// 把归档、垃圾邮件或已删除中的一封邮件移回收件箱，然后同步，使它回到按人列表。
    /// 返回邮件原来所在的文件夹。
    pub fn restore_to_inbox(
        &mut self,
        dir: &Path,
        id: &str,
    ) -> Result<mail_store::SpecialFolder, SyncError> {
        let key = format!("{id}.eml");
        let (folder, imap) = {
            let mut store = self.open_store(dir)?;
            let update = store.begin_folder()?;
            let mail_store::Place::Filed(folder) = update.state.place(&key) else {
                return Err(SyncError::Protocol(
                    mail_core::i18n::tr(
                        "邮件已不在文件夹区，请同步后重试",
                        "The message is no longer in that folder. Sync and try again",
                    )
                    .into(),
                ));
            };
            (folder, update.state.imap.clone())
        };
        match &mut self.provider {
            Provider::Gmail(config) => crate::gmail::restore_to_inbox(config, &imap, folder, &key)?,
            Provider::Outlook(client) => client.move_to_inbox(id)?,
        }
        self.sync(dir, false)?;
        Ok(folder)
    }

    /// 服务商确认成功后，在同一邮箱的检查点中移除未读标记。
    pub fn mark_read(&mut self, dir: &Path, id: &str) -> Result<(), SyncError> {
        self.set_read(dir, id, true)
    }

    /// 把收件箱中的一封邮件标为已读或未读。服务商确认成功后更新同一邮箱检查点中的未读标记。
    /// 只用于收件箱：标为未读时，不在收件箱中的邮件会报错，不留下同步无法清除的未读标记。
    pub fn set_read(&mut self, dir: &Path, id: &str, read: bool) -> Result<(), SyncError> {
        let mut store = self.open_store(dir)?;
        let mut update = store.begin_folder()?;
        let key = format!("{id}.eml");
        let inbox_first = || {
            SyncError::Protocol(
                mail_core::i18n::tr("请先同步收件箱", "Sync the inbox first").into(),
            )
        };
        let Some(unread) = &update.state.inbox_unread else {
            return Err(inbox_first());
        };
        if unread.contains(&key) != read {
            return Ok(());
        }
        let in_inbox = match &mut self.provider {
            Provider::Gmail(config) => {
                let inbox = update
                    .state
                    .imap
                    .iter()
                    .find(|(name, _)| name.eq_ignore_ascii_case("INBOX"))
                    .map(|(_, s)| s)
                    .ok_or_else(inbox_first)?;
                crate::gmail::set_inbox_read(config, inbox, &key, read)?;
                true
            }
            Provider::Outlook(client) => client.set_read(id, read)?,
        };
        let unread = update.state.inbox_unread.as_mut().ok_or_else(inbox_first)?;
        if read {
            unread.remove(&key);
        } else if in_inbox {
            unread.insert(key);
        } else {
            // 服务商上已标为未读，但邮件已不在收件箱：下次同步收件箱时不会再提到它。
            return Err(SyncError::Protocol(
                mail_core::i18n::tr(
                    "邮件已移出收件箱，请同步后重试",
                    "The message was moved out of the inbox. Sync and try again",
                )
                .into(),
            ));
        }
        update.commit()?;
        Ok(())
    }

    /// 把归档、垃圾邮件或已删除中的一封未读邮件标为已读（在界面中打开时）。
    /// 服务商确认后从同一邮箱检查点的未读记录中去掉；不是未读时什么也不做。
    pub fn mark_filed_read(&mut self, dir: &Path, id: &str) -> Result<(), SyncError> {
        let mut store = self.open_store(dir)?;
        let mut update = store.begin_folder()?;
        let key = format!("{id}.eml");
        if !update
            .state
            .filed_unread
            .values()
            .any(|set| set.contains(&key))
        {
            return Ok(());
        }
        match &mut self.provider {
            Provider::Gmail(config) => {
                // Gmail 的已读状态属于邮件本身：在它所在的任一个已同步文件夹中修改即可。
                let (folder, state) = update
                    .state
                    .imap
                    .iter()
                    .find(|(_, s)| s.files.values().any(|f| *f == key))
                    .map(|(folder, s)| (folder.clone(), s.clone()))
                    .ok_or_else(|| {
                        SyncError::Protocol(
                            mail_core::i18n::tr("请先同步邮箱", "Sync the mailbox first").into(),
                        )
                    })?;
                crate::gmail::set_folder_read(config, &folder, &state, &key, true)?;
            }
            Provider::Outlook(client) => {
                client.set_read(id, true)?;
            }
        }
        for set in update.state.filed_unread.values_mut() {
            set.remove(&key);
        }
        update.commit()?;
        Ok(())
    }

    /// 给收件箱或已发送中的一组邮件加上或去掉旗标。服务商确认后更新同一邮箱检查点中的旗标。
    /// 部分邮件失败时，已成功的照常记下，再返回错误。
    pub fn set_flagged(
        &mut self,
        dir: &Path,
        ids: &[String],
        flagged: bool,
    ) -> Result<(), SyncError> {
        let mut store = self.open_store(dir)?;
        let mut update = store.begin_folder()?;
        let sync_first = || {
            SyncError::Protocol(
                mail_core::i18n::tr("请先同步邮箱", "Sync the mailbox first").into(),
            )
        };
        if update.state.flagged.is_empty() {
            return Err(sync_first());
        }
        let current = update.state.flagged_keys();
        let keys: Vec<(String, String)> = ids
            .iter()
            .map(|id| (id.clone(), format!("{id}.eml")))
            .filter(|(_, key)| current.contains(key) != flagged)
            .collect();
        if keys.is_empty() {
            return Ok(());
        }
        let mut failure = None;
        match &mut self.provider {
            Provider::Gmail(config) => {
                // Gmail 的星标属于邮件本身：在它所在的任一个记录旗标的文件夹中修改即可。
                let mut targets = Vec::new();
                for (_, key) in &keys {
                    let found = update.state.flagged.keys().find_map(|folder| {
                        let state = update.state.imap.get(folder)?;
                        state
                            .files
                            .values()
                            .any(|f| f == key)
                            .then(|| (folder.clone(), state.clone(), key.clone()))
                    });
                    match found {
                        Some(target) => targets.push(target),
                        None => return Err(sync_first()),
                    }
                }
                crate::gmail::set_flagged(config, &targets, flagged)?;
                for (_, key) in &keys {
                    for (folder, set) in update.state.flagged.iter_mut() {
                        if !flagged {
                            set.remove(key);
                        } else if update
                            .state
                            .imap
                            .get(folder)
                            .is_some_and(|s| s.files.values().any(|f| f == key))
                        {
                            set.insert(key.clone());
                        }
                    }
                }
            }
            Provider::Outlook(client) => {
                for (id, key) in &keys {
                    match client.set_flagged(id, flagged) {
                        Ok(folder) => {
                            if !flagged {
                                for set in update.state.flagged.values_mut() {
                                    set.remove(key);
                                }
                            } else if let Some(set) =
                                folder.and_then(|f| update.state.flagged.get_mut(f))
                            {
                                set.insert(key.clone());
                            } else {
                                failure = Some(SyncError::Protocol(
                                    mail_core::i18n::tr(
                                        "邮件已移出收件箱和已发送，请同步后重试",
                                        "The message is no longer in the inbox or sent items. Sync and try again",
                                    )
                                    .into(),
                                ));
                            }
                        }
                        Err(e) => {
                            failure = Some(e);
                            break;
                        }
                    }
                }
            }
        }
        update.commit()?;
        failure.map_or(Ok(()), Err)
    }

    /// 写入、更新或清理一封新邮件（或转发）草稿，返回用于确认的版本：
    /// Outlook 为 ETag，Gmail 为新版本的 Message-ID。`forward` 只在新建转发时使用。
    pub fn write_new_draft(
        &mut self,
        dir: &Path,
        id: &str,
        existing: Option<&mail_store::compose::RemoteNew>,
        subject: &str,
        draft: Option<&ReplyDraft>,
        forward: Option<&Forward<'_>>,
    ) -> Result<Option<String>, SyncError> {
        use mail_store::DraftLocation;
        let mismatch = || {
            SyncError::Protocol(
                mail_core::i18n::tr(
                    "草稿的邮箱或版本不匹配，请重新同步",
                    "The draft's mailbox or version doesn't match. Please sync again",
                )
                .into(),
            )
        };
        match &mut self.provider {
            Provider::Outlook(client) => {
                let target = existing
                    .map(|r| match &r.location {
                        DraftLocation::Outlook { etag: Some(etag) } => {
                            Ok((r.key.as_str(), etag.as_str()))
                        }
                        _ => Err(mismatch()),
                    })
                    .transpose()?;
                let draft = draft.map(|d| self.account.resolved_draft(d)).transpose()?;
                // 服务端草稿里有图片时，正文中删掉的图片也要从草稿附件中删掉。
                let prune = existing.is_some_and(|r| r.content.html.contains("<img"));
                client.write_new_draft(
                    target,
                    forward.map(|f| f.id),
                    subject,
                    draft.as_ref(),
                    prune,
                )
            }
            Provider::Gmail(config) => {
                let target = existing
                    .map(|r| match (&r.location, &r.message_id) {
                        (
                            DraftLocation::Gmail {
                                folder,
                                validity,
                                uid,
                            },
                            Some(id),
                        ) => Ok((folder.as_str(), *validity, *uid, id.as_str())),
                        _ => Err(mismatch()),
                    })
                    .transpose()?;
                let from = Mailbox::new(
                    None,
                    self.account
                        .sender(draft.and_then(|d| d.sender.as_deref()))?,
                );
                let built = draft
                    .map(|d| match forward {
                        Some(f) => crate::compose::build_forward(
                            f.original,
                            &crate::compose::original_attachments(f.raw),
                            &from,
                            subject,
                            d,
                            Some(id),
                        ),
                        None => crate::compose::build_new(&from, subject, d, Some(id)),
                    })
                    .transpose()?;
                crate::gmail::write_new_draft(config, target, built.as_ref(), dir)?;
                Ok(built.map(|b| b.message_id))
            }
        }
    }

    pub fn write_reply_draft(
        &mut self,
        dir: &Path,
        original: &Email,
        original_id: &str,
        existing: Option<&mail_store::drafts::RemoteDraft>,
        draft: Option<&ReplyDraft>,
    ) -> Result<Option<String>, SyncError> {
        use mail_store::DraftLocation;
        let mismatch = || {
            SyncError::Protocol(
                mail_core::i18n::tr(
                    "草稿的邮箱或版本不匹配，请重新同步",
                    "The draft's mailbox or version doesn't match. Please sync again",
                )
                .into(),
            )
        };
        match &mut self.provider {
            Provider::Outlook(client) => {
                let target = existing
                    .map(|r| match &r.location {
                        DraftLocation::Outlook { etag: Some(etag) } => {
                            Ok((r.key.as_str(), etag.as_str()))
                        }
                        _ => Err(mismatch()),
                    })
                    .transpose()?;
                let draft = draft.map(|d| self.account.resolved_draft(d)).transpose()?;
                let prune = existing.is_some_and(|r| r.content.html.contains("<img"));
                client.write_reply_draft(original_id, target, draft.as_ref(), prune)
            }
            Provider::Gmail(config) => {
                let parent = original.message_id.as_deref().ok_or_else(mismatch)?;
                let target = existing
                    .map(|r| match &r.location {
                        DraftLocation::Gmail {
                            folder,
                            validity,
                            uid,
                        } => Ok((folder.as_str(), *validity, *uid)),
                        _ => Err(mismatch()),
                    })
                    .transpose()?;
                let from = Mailbox::new(
                    None,
                    self.account
                        .sender(draft.and_then(|d| d.sender.as_deref()))?,
                );
                let built = draft
                    .map(|d| crate::compose::build_reply(original, &from, d))
                    .transpose()?;
                crate::gmail::write_reply_draft(config, parent, target, built.as_ref(), dir)?;
                Ok(built.map(|b| b.message_id))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::credentials::{MemoryStore, save_gmail_password};

    #[test]
    fn parses_account_files() {
        let g: AccountConfig = serde_json::from_str(
            r#"{"kind":"gmail","address":"lin@example.com","mock":"127.0.0.1:1143:1025","days":0}"#,
        )
        .unwrap();
        assert_eq!(g.address(), "lin@example.com");
        let o: AccountConfig = serde_json::from_str(
            r#"{"kind":"outlook","address":"lin@outlook.com","client_id":"abc"}"#,
        )
        .unwrap();
        assert!(matches!(o, AccountConfig::Outlook { base: None, .. }));
        assert!(
            serde_json::from_str::<AccountConfig>(r#"{"kind":"yahoo","address":"x"}"#).is_err()
        );
    }

    #[test]
    fn google_client_comes_from_id_and_secret_or_json() {
        assert_eq!(
            GoogleClient::from_fields(" ", "", ""),
            Ok(GoogleClient::Saved)
        );
        assert_eq!(
            GoogleClient::from_fields(" /tmp/client.json ", "", ""),
            Ok(GoogleClient::File("/tmp/client.json".into()))
        );
        assert_eq!(
            GoogleClient::from_fields("", " id.apps.googleusercontent.com ", " GOCSPX-x "),
            Ok(GoogleClient::Manual {
                client_id: "id.apps.googleusercontent.com".into(),
                client_secret: "GOCSPX-x".into(),
            })
        );
        assert!(GoogleClient::from_fields("", "id", "").is_err());
        assert!(GoogleClient::from_fields("", "", "secret").is_err());
        assert!(GoogleClient::from_fields("/tmp/client.json", "id", "secret").is_err());
    }

    #[test]
    fn connecting_gmail_validates_before_saving_and_can_restart_with_saved_credentials() {
        use crate::credentials::load_gmail_password;
        use mock_servers::{APP_PASSWORD, Mailbox, imap};
        let address = "desktop@example.com";
        let mailbox = Mailbox::new(address, "Desktop");
        let server = imap::start(mailbox, "127.0.0.1:0").unwrap();
        let account = AccountConfig::Gmail {
            google_oauth: false,
            aliases: Vec::new(),
            address: address.into(),
            mock: Some(format!("127.0.0.1:{}:1", server.port)),
            days: Some(0),
        };
        let dir = tempfile::tempdir().unwrap();
        let store = MemoryStore::default();
        account.connect(&store, dir.path(), APP_PASSWORD).unwrap();
        assert!(account.connect(&store, dir.path(), "wrong").is_err());
        assert_eq!(
            load_gmail_password(&store, address).unwrap().as_deref(),
            Some(APP_PASSWORD)
        );
        account
            .connection(&store, LoginMode::SavedOnly)
            .unwrap()
            .sync(dir.path(), true)
            .unwrap();
    }

    #[test]
    fn gmail_marks_an_unread_junk_message_read_when_opened() {
        use mock_servers::{APP_PASSWORD, Folder, Mailbox, imap};
        let account_mail = Mailbox::new("lin@example.com", "Lin");
        let n = account_mail
            .deliver(
                b"From: spam@example.com\r\nTo: lin@example.com\r\nSubject: Win\r\n\r\nhi".to_vec(),
            )
            .unwrap();
        assert!(account_mail.relocate(n, Folder::Junk));
        let server = imap::start(account_mail.clone(), "127.0.0.1:0").unwrap();
        let account = AccountConfig::Gmail {
            google_oauth: false,
            aliases: Vec::new(),
            address: "lin@example.com".into(),
            mock: Some(format!("127.0.0.1:{}:1", server.port)),
            days: Some(0),
        };
        let credentials = MemoryStore::default();
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        account.connect(&credentials, dir, APP_PASSWORD).unwrap();
        let mut connection = account
            .connection(&credentials, LoginMode::SavedOnly)
            .unwrap();
        let junk = || {
            mail_store::filed_unread(dir)
                .unwrap()
                .remove(&mail_store::SpecialFolder::Junk)
                .unwrap_or_default()
        };
        let key = junk().pop_first().unwrap();
        let id = key.strip_suffix(".eml").unwrap();
        connection.mark_filed_read(dir, id).unwrap();
        assert!(account_mail.snapshot().0[0].seen);
        assert!(junk().is_empty());
        // 已经不是未读时什么也不做；同步后仍是已读。
        connection.mark_filed_read(dir, id).unwrap();
        connection.sync(dir, false).unwrap();
        assert!(junk().is_empty());
    }

    #[test]
    fn gmail_marks_only_a_verified_inbox_uid_and_syncs_external_flag_changes() {
        use mock_servers::{APP_PASSWORD, Mailbox, imap};
        let account_mail = Mailbox::new("lin@example.com", "Lin");
        let uid = account_mail.deliver(
            b"From: one@example.com\r\nTo: lin@example.com\r\nSubject: Inbox\r\n\r\nhello".to_vec(),
        );
        let server = imap::start(account_mail.clone(), "127.0.0.1:0").unwrap();
        let account = AccountConfig::Gmail {
            google_oauth: false,
            aliases: Vec::new(),
            address: "lin@example.com".into(),
            mock: Some(format!("127.0.0.1:{}:1", server.port)),
            days: Some(0),
        };
        let credentials = MemoryStore::default();
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        account.connect(&credentials, dir, APP_PASSWORD).unwrap();
        let mut connection = account
            .connection(&credentials, LoginMode::SavedOnly)
            .unwrap();
        let key = mail_store::inbox_unread(dir).unwrap().pop_first().unwrap();
        let id = key.strip_suffix(".eml").unwrap();
        let mut store = mail_store::Store::open(dir).unwrap();
        let mut update = store.begin_folder().unwrap();
        update.state.imap.get_mut("INBOX").unwrap().uid_validity += 1;
        update.commit().unwrap();
        assert!(connection.mark_read(dir, id).is_err());
        assert!(!account_mail.snapshot().0[0].seen);
        assert!(mail_store::inbox_unread(dir).unwrap().contains(&key));
        connection.sync(dir, false).unwrap();
        connection.mark_read(dir, id).unwrap();
        connection.mark_read(dir, id).unwrap();
        assert!(account_mail.snapshot().0[0].seen);
        assert!(mail_store::inbox_unread(dir).unwrap().is_empty());
        // 用户可以再标回未读：服务器去掉 \Seen，检查点重新记为未读。
        connection.set_read(dir, id, false).unwrap();
        assert!(!account_mail.snapshot().0[0].seen);
        assert!(mail_store::inbox_unread(dir).unwrap().contains(&key));
        assert_eq!(connection.sync(dir, false).unwrap().downloaded, 0);
        assert!(mail_store::inbox_unread(dir).unwrap().contains(&key));
        // 不在收件箱中的邮件不能标为未读。
        assert!(connection.set_read(dir, "not-in-inbox", false).is_err());
        connection.mark_read(dir, id).unwrap();
        assert!(account_mail.snapshot().0[0].seen);
        assert!(account_mail.set_seen(uid.unwrap(), false));
        assert_eq!(connection.sync(dir, false).unwrap().downloaded, 0);
        assert!(mail_store::inbox_unread(dir).unwrap().contains(&key));
    }

    #[test]
    fn gmail_flags_sync_both_ways_and_unflag_clears_every_folder() {
        use mock_servers::{APP_PASSWORD, Mailbox, imap};
        let account_mail = Mailbox::new("lin@example.com", "Lin");
        let first = account_mail
            .deliver(
                b"From: one@example.com\r\nTo: lin@example.com\r\nSubject: A\r\n\r\nhello".to_vec(),
            )
            .unwrap();
        account_mail.deliver(
            b"From: one@example.com\r\nTo: lin@example.com\r\nSubject: B\r\n\r\nagain".to_vec(),
        );
        let server = imap::start(account_mail.clone(), "127.0.0.1:0").unwrap();
        let account = AccountConfig::Gmail {
            google_oauth: false,
            aliases: Vec::new(),
            address: "lin@example.com".into(),
            mock: Some(format!("127.0.0.1:{}:1", server.port)),
            days: Some(0),
        };
        let credentials = MemoryStore::default();
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        account.connect(&credentials, dir, APP_PASSWORD).unwrap();
        let mut connection = account
            .connection(&credentials, LoginMode::SavedOnly)
            .unwrap();
        assert!(mail_store::flagged(dir).unwrap().is_empty());
        // 在网页版加的星标在下次同步时记下（文件夹没有新邮件也要重新读取）。
        assert!(account_mail.set_flagged(first, true));
        connection.sync(dir, false).unwrap();
        let flagged = mail_store::flagged(dir).unwrap();
        assert_eq!(flagged.len(), 1);
        let ids: Vec<String> = mail_store::inbox_unread(dir)
            .unwrap()
            .into_iter()
            .map(|k| k.strip_suffix(".eml").unwrap().to_owned())
            .collect();
        // 给两封都加上旗标，再全部取消。
        connection.set_flagged(dir, &ids, true).unwrap();
        assert!(account_mail.snapshot().0.iter().all(|m| m.flagged));
        assert_eq!(mail_store::flagged(dir).unwrap().len(), 2);
        connection.set_flagged(dir, &ids, false).unwrap();
        assert!(account_mail.snapshot().0.iter().all(|m| !m.flagged));
        assert!(mail_store::flagged(dir).unwrap().is_empty());
        connection.sync(dir, false).unwrap();
        assert!(mail_store::flagged(dir).unwrap().is_empty());
    }

    #[test]
    fn unattended_outlook_without_a_login_returns_to_the_desktop() {
        let account = AccountConfig::Outlook {
            aliases: Vec::new(),
            address: "user@example.com".into(),
            client_id: "id".into(),
            base: None,
            days: None,
        };
        assert!(matches!(
            account.connection(&MemoryStore::default(), LoginMode::SavedOnly),
            Err(SyncError::Auth(_))
        ));
    }

    #[test]
    fn gmail_password_comes_from_store_and_days_zero_means_all() {
        // SAFETY: 测试中只读取该环境变量；确保它未设置，以便从存储中取得密码。
        unsafe { std::env::remove_var("PARLEY_GMAIL_APP_PASSWORD") };
        let account: AccountConfig = serde_json::from_str(
            r#"{"kind":"gmail","address":"lin@example.com","mock":"127.0.0.1:1:2","days":0}"#,
        )
        .unwrap();
        let store = MemoryStore::default();
        assert!(matches!(
            account.gmail_config(&store),
            Err(SyncError::Auth(_))
        ));
        save_gmail_password(&store, "lin@example.com", "abcd efgh ijkl mnop").unwrap();
        let config = account.gmail_config(&store).unwrap().unwrap();
        assert_eq!(
            (config.imap_port, config.smtp_port, config.tls),
            (1, 2, false)
        );
        assert_eq!(config.since_days, None);
        assert_eq!(config.app_password, "abcd efgh ijkl mnop");
    }
}
