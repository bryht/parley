//! Parley 桌面界面原型。
//!
//! - 左栏：按人列出对话（`conversation::group` 的结果）；
//! - 中间：所选对话的时间线（按话题分隔，来信 HTML 在清洗 + CSP + sandbox iframe 中隔离显示）
//!   与“回复建议”面板；
//! - 右侧：Rust 负责格式与清洗的写信框。
//!
//! 用法：
//!   parley-desktop [--mailbox 目录] [--email 来信.eml ...] [--me 我的地址 ...] [--draft 草稿.txt]
//!                      [--backend claude|ollama|codex] [--model 模型] [--login api-key|subscription]
//!   不带 --backend 时使用“设置 › AI 设置”中保存的连接（默认 Claude Code）。
//!   parley-desktop --selftest     # 加载恶意样例并自动检查，输出 JSON 结果后退出

// Windows 上作为窗口程序运行，打开时不再附带命令行窗口。
// 从终端启动时由 `attach_parent_console` 接回终端，命令行参数的输出照常显示。
#![cfg_attr(windows, windows_subsystem = "windows")]

/// 按界面语言格式化文字（见 `lang`）：`t!("中文 {x}", "English {x}")`，返回 `String`。
macro_rules! t {
    ($($arg:tt)*) => {{
        $crate::lang::subscribe();
        mail_core::t!($($arg)*)
    }};
}

mod account_panel;
mod account_view;
mod accounts;
mod actions;
mod ai_panel;
mod ai_settings;
mod attachments;
mod calendar;
mod calendar_edit;
mod collection;
mod composer;
mod dates;
mod event;
mod folders;
mod icon;
mod icons;
mod identity;
mod inbox;
mod inline_images;
mod instance;
mod lang;
mod links;
#[path = "html.rs"]
mod mail_html;
mod mailbox;
mod migrate;
mod newmsg;
mod notify;
mod platform;
mod problems;
mod reply;
mod search;
mod selftest;
mod settings;
mod settings_window;
mod shortcuts;
mod sync_bar;
mod translate;
mod tray;
mod uninstall;
mod update;

use accounts::{Accounts, Mark, Profile};
use ai_panel::{AiPanel, AiSettings};
use ai_settings::{AiConnection, ConnKind};
use collection::{Batch, Collection, FiledBatch, MessageKey, Messages, Source};
use composer::{Composer, focus_editor, write_editor_html};
use dioxus::prelude::*;
use icons::{Glyph, Icon};
use inbox::{ConversationList, Timeline};
use lang::tr;
use mail_core::APP_NAME;
use mail_core::Email;
use mail_store::drafts::{self, LocalDraft};
use mail_sync::account::AccountConfig;
use mail_sync::account::LoginMode;
use reply::{ReplyBar, format_list};
use settings_window::{OpenSettings, SettingsTab};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use sync_bar::{SyncBar, SyncStatus};

const STYLE: &str = include_str!("style.css");
const DEFAULT_EMAIL: &[u8] = include_bytes!("../../../samples/html-newsletter.eml");
const USAGE: &str = "Usage: parley-desktop [--mailbox DIR] [--account ACCOUNT.json] [--email MESSAGE.eml ...] [--me MY_ADDRESS ...] \
[--draft DRAFT.txt] [--backend claude|ollama|codex] [--model MODEL] [--login api-key|subscription] \
[--allow-unverified] [--my-name NAME] [--ui-lang en|zh-CN] [--autopilot] [--hidden] [--selftest]";

#[derive(Debug, Clone)]
pub struct Args {
    pub emails: Vec<Email>,
    /// 每封邮件的来源标识（Outlook 使用 Graph ID），与 `emails` 一一对应。
    pub ids: Vec<String>,
    /// `--mailbox` 目录；配置了账号时同步到这里。
    pub mailbox_dir: Option<PathBuf>,
    /// `--account` 账号文件。
    pub account: Option<AccountConfig>,
    /// 自己的地址和别名，用于归组和计算回复对象。
    pub me: Vec<String>,
    /// 启动时放进写信框的草稿（纯文本）。
    pub draft: Option<String>,
    pub ai: AiSettings,
    pub selftest: bool,
    pub restore_account: bool,
    /// `--hidden`：启动后只在托盘中运行（开机自启使用）。
    pub hidden: bool,
}

static ARGS: OnceLock<Args> = OnceLock::new();

fn load_eml(path: &Path) -> Result<Email, String> {
    let raw = std::fs::read(path)
        .map_err(|e| t!("无法读取 {}：{e}", "Cannot read {}: {e}", path.display()))?;
    Email::parse(&raw).map_err(|e| t!("无法解析 {}：{e}", "Cannot parse {}: {e}", path.display()))
}

fn stem(path: &Path) -> String {
    path.file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// 同步邮箱优先读 SQLite；普通 .eml 目录仍可直接浏览。
/// 返回组成按人列表的邮件，以及归档、垃圾邮件和已删除中的邮件。
pub fn load_mailbox(dir: &Path) -> Result<(Batch, FiledBatch), String> {
    let mut emails = Vec::new();
    let mut filed = Vec::new();
    let stored = mail_store::visit_placed(dir, |key, raw, place| {
        if matches!(place, mail_store::Place::Draft(_)) {
            return;
        }
        match Email::parse(&raw) {
            Ok(email) => {
                // 逻辑键沿用 .eml 扩展名；Graph ID 自身可以包含点或路径分隔符。
                let id = key
                    .rsplit_once('.')
                    .map_or(key.as_str(), |(id, _)| id)
                    .to_owned();
                match place {
                    mail_store::Place::Filed(folder) => filed.push((folder, email, id)),
                    _ => emails.push((email, id)),
                }
            }
            Err(e) => eprintln!("{}", t!("跳过 {key}：{e}", "Skipped {key}: {e}")),
        }
    })
    .map_err(|e| e.to_string())?;
    if stored {
        return Ok((emails, filed));
    }
    let mut paths: Vec<_> = std::fs::read_dir(dir)
        .map_err(|e| {
            t!(
                "无法读取目录 {}：{e}",
                "Cannot read folder {}: {e}",
                dir.display()
            )
        })?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().is_some_and(|x| x.eq_ignore_ascii_case("eml")))
        .collect();
    paths.sort();
    for p in paths {
        match load_eml(&p) {
            Ok(e) => emails.push((e, stem(&p))),
            Err(err) => eprintln!("{}", t!("跳过：{err}", "Skipped: {err}")),
        }
    }
    Ok((emails, filed))
}

fn parse_args() -> Result<Args, String> {
    let mut emails: Vec<(Email, String)> = Vec::new();
    let mut mailbox_dir: Option<PathBuf> = None;
    let mut account: Option<AccountConfig> = None;
    let mut me: Vec<String> = Vec::new();
    let mut draft_path = None;
    let mut selftest = false;
    let mut hidden = false;
    let mut ai = AiSettings {
        conn: AiConnection::default(),
        allow_unverified: false,
        ui_lang: None,
        my_name: None,
        autopilot: false,
    };
    // 命令行指定的连接只用于本次运行。
    let mut backend: Option<ConnKind> = None;
    let mut model: Option<String> = None;
    let mut api_key_login: Option<bool> = None;
    let mut it = std::env::args().skip(1);
    let value = |it: &mut std::iter::Skip<std::env::Args>, flag: &str| {
        it.next()
            .ok_or_else(|| t!("{flag} 需要一个值", "{flag} needs a value"))
    };
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--email" => {
                let p = PathBuf::from(value(&mut it, "--email")?);
                emails.push((load_eml(&p)?, stem(&p)));
            }
            "--mailbox" => {
                let dir = PathBuf::from(value(&mut it, "--mailbox")?);
                if dir.exists() {
                    emails.extend(load_mailbox(&dir)?.0);
                }
                mailbox_dir = Some(dir);
            }
            "--account" => {
                let p = PathBuf::from(value(&mut it, "--account")?);
                account = Some(AccountConfig::load(&p).map_err(|e| e.to_string())?);
            }
            "--me" => me.push(value(&mut it, "--me")?),
            "--draft" => draft_path = Some(value(&mut it, "--draft")?),
            "--backend" => {
                backend = Some(match value(&mut it, "--backend")?.as_str() {
                    "claude" => ConnKind::Claude,
                    "ollama" => ConnKind::Ollama,
                    "codex" => ConnKind::Codex,
                    other => {
                        return Err(t!(
                            "不支持的 --backend：{other}",
                            "Unsupported --backend: {other}"
                        ));
                    }
                })
            }
            "--model" => model = Some(value(&mut it, "--model")?),
            "--login" => {
                api_key_login = Some(match value(&mut it, "--login")?.as_str() {
                    "api-key" => true,
                    "subscription" => false,
                    other => {
                        return Err(t!(
                            "不支持的 --login：{other}",
                            "Unsupported --login: {other}"
                        ));
                    }
                })
            }
            "--allow-unverified" => ai.allow_unverified = true,
            "--ui-lang" => ai.ui_lang = Some(value(&mut it, "--ui-lang")?),
            "--my-name" => ai.my_name = Some(value(&mut it, "--my-name")?),
            "--autopilot" => ai.autopilot = true,
            "--selftest" => selftest = true,
            "--hidden" => hidden = true,
            "-h" | "--help" => {
                println!("{USAGE}");
                std::process::exit(0);
            }
            other => {
                return Err(t!(
                    "未知参数：{other}\n{USAGE}",
                    "Unknown argument: {other}\n{USAGE}"
                ));
            }
        }
    }
    if backend.is_some() || model.is_some() || api_key_login.is_some() {
        let mut conn = AiConnection::cli(backend.unwrap_or(ConnKind::Claude));
        conn.model = model;
        conn.api_key_login = api_key_login.unwrap_or(false);
        ai.conn = conn;
    } else if let Some(saved) = settings::Settings::load().current_ai() {
        ai.conn = saved;
    }
    let restore_account = !selftest
        && emails.is_empty()
        && mailbox_dir.is_none()
        && me.is_empty()
        && account.is_none()
        && draft_path.is_none()
        && !ai.autopilot;
    if selftest {
        emails = vec![(
            Email::parse(selftest::MALICIOUS_EMAIL.as_bytes()).map_err(|e| e.to_string())?,
            "selftest".into(),
        )];
    } else if emails.is_empty() && (account.is_none() || mailbox_dir.is_none()) {
        emails.push((
            Email::parse(DEFAULT_EMAIL).map_err(|e| e.to_string())?,
            "sample".into(),
        ));
    }
    if let Some(a) = &account
        && !me.iter().any(|m| m.eq_ignore_ascii_case(a.address()))
    {
        me.push(a.address().to_string());
    }
    let (emails, ids): (Vec<Email>, Vec<String>) = emails.into_iter().unzip();
    let draft = match draft_path {
        Some(p) => Some(
            std::fs::read_to_string(&p)
                .map_err(|e| t!("无法读取 {p}：{e}", "Cannot read {p}: {e}"))?,
        ),
        None => None,
    };
    Ok(Args {
        emails,
        ids,
        mailbox_dir,
        account,
        me,
        draft,
        ai,
        selftest,
        restore_account,
        hidden,
    })
}

/// 窗口程序没有自己的控制台。从终端启动时连接到终端，
/// 让 `--help`、`--selftest`、`--autopilot` 和错误信息照常输出；输出已重定向到文件或管道时不改动。
#[cfg(windows)]
fn attach_parent_console() {
    use windows_sys::Win32::System::Console::{
        ATTACH_PARENT_PROCESS, AttachConsole, GetStdHandle, STD_OUTPUT_HANDLE,
    };
    // SAFETY: 两个调用都不涉及内存所有权；失败（例如从资源管理器启动、没有父控制台）时什么也不做。
    unsafe {
        let out = GetStdHandle(STD_OUTPUT_HANDLE);
        if out.is_null() || out == windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE {
            AttachConsole(ATTACH_PARENT_PROCESS);
        }
    }
}

fn main() {
    #[cfg(windows)]
    attach_parent_console();
    migrate::run();
    problems::record_panics();
    lang::init(settings::Settings::load().language());
    // 卸载程序调用：清理后立即退出，不打开窗口。
    let raw: Vec<String> = std::env::args().skip(1).collect();
    if raw.first().map(String::as_str) == Some(uninstall::FLAG) {
        let remove_data = raw.iter().any(|a| a == uninstall::REMOVE_DATA);
        match uninstall::run(remove_data) {
            Ok(()) => std::process::exit(0),
            Err(e) => {
                eprintln!(
                    "{}",
                    t!(
                        "卸载清理未完成：{e}",
                        "Uninstall cleanup did not finish: {e}"
                    )
                );
                std::process::exit(1);
            }
        }
    }
    if identity::installed() {
        identity::declare();
    }
    let args = match parse_args() {
        Ok(a) => a,
        Err(e) => {
            eprintln!("{}", t!("错误：{e}", "Error: {e}"));
            std::process::exit(2);
        }
    };
    let selftest = args.selftest;
    let hidden = args.hidden;
    #[cfg(all(feature = "native", not(feature = "webview")))]
    if selftest {
        std::process::exit(platform::native_selftest());
    }
    // 正常启动（不带开发用参数）时只运行一份：已在托盘中运行时唤出已有窗口后退出。
    let _instance = match settings::config_dir()
        .filter(|_| args.restore_account)
        .map(|dir| instance::acquire(&dir, !hidden))
    {
        Some(Ok(instance::Start::AlreadyRunning)) => return,
        Some(Ok(instance::Start::First(guard))) => Some(guard),
        Some(Err(e)) => {
            eprintln!(
                "{}",
                t!(
                    "无法确认 {APP_NAME} 是否已在运行：{e}",
                    "Cannot tell whether {APP_NAME} is already running: {e}"
                )
            );
            None
        }
        None => None,
    };
    if _instance.is_some() {
        // 上次下载好的更新：先安装，装完由安装程序按原来的方式重新启动 Parley。
        if let Some(ready) = update::ready_at_startup() {
            match update::launch(&ready, update::How::Startup { hidden }) {
                Ok(()) => return,
                Err(e) => eprintln!(
                    "{}",
                    t!(
                        "无法安装更新 {}：{e}",
                        "Cannot install update {}: {e}",
                        ready.version
                    )
                ),
            }
        }
        update::start();
    }
    ARGS.set(args).expect("args set once");

    platform::launch(App, selftest, hidden);
}

#[component]
fn App() -> Element {
    let boot = ARGS.get().expect("args");
    let initial = use_hook(Accounts::load);
    let mut all = use_signal(|| initial.clone().unwrap_or_default());
    let mut selected = use_signal(|| {
        if boot.restore_account {
            all.peek().profiles.clone()
        } else {
            Vec::new()
        }
    });
    let mut generation = use_signal(|| 0u64);
    let mut dialog = use_signal(|| None::<OpenSettings>);
    // 来信 iframe 中点击的链接在系统浏览器中打开（Windows 需要单独接管 iframe 的导航）。
    platform::watch_message_links();
    // 来信中被点击的 mailto: 链接，由当前邮箱界面打开新邮件。
    let mut mailto = use_signal(|| None::<mail_store::compose::NewDraft>);
    use_future(move || async move {
        use futures_util::StreamExt;
        let Some(mut links) = newmsg::take_mailto_receiver() else {
            return;
        };
        while let Some(url) = links.next().await {
            if let Some(draft) = newmsg::parse_mailto(&url) {
                mailto.set(Some(draft));
            }
        }
    });
    // 被点击的新邮件通知（邮箱地址, 邮件标识），由当前邮箱界面打开这封邮件。
    let mut activated = use_signal(|| None::<(String, String)>);
    use_future(move || async move {
        use futures_util::StreamExt;
        let Some(mut clicks) = notify::take_activation_receiver() else {
            return;
        };
        while let Some(target) = clicks.next().await {
            platform::show_window();
            activated.set(Some(target));
        }
    });
    // 程序已在运行时再次启动：唤出这个窗口。
    use_future(move || async move {
        use futures_util::StreamExt;
        let Some(mut starts) = instance::take_show_receiver() else {
            return;
        };
        while starts.next().await.is_some() {
            platform::show_window();
        }
    });
    use_effect(|| {
        if platform::WEBVIEW {
            document::eval(inbox::KEEP_SCROLL_JS);
        }
    });
    // 后台下载好的更新：在窗口左下角和托盘菜单中提示重启更新。托盘菜单“检查更新”的结果
    // （已是最新、检查失败）也显示在这里。
    let mut update_ready = use_signal(|| None::<update::Ready>);
    let mut update_later = use_signal(|| false);
    let mut update_error = use_signal(|| None::<String>);
    let mut update_note = use_signal(|| None::<String>);
    use_future(move || async move {
        use futures_util::StreamExt;
        let Some(mut checks) = update::take_receiver() else {
            return;
        };
        while let Some(checked) = checks.next().await {
            let note = match checked.outcome {
                update::Outcome::Ready(r) => {
                    if update_ready.peek().as_ref() != Some(&r) {
                        update_ready.set(Some(r));
                        update_later.set(false);
                    }
                    if checked.manual {
                        update_later.set(false);
                        platform::show_window();
                    }
                    None
                }
                update::Outcome::UpToDate => Some(t!(
                    "已是最新版本（{APP_NAME} {}）。",
                    "You have the latest version ({APP_NAME} {}).",
                    mail_core::version_label()
                )),
                update::Outcome::Failed(e) => {
                    Some(t!("检查更新失败：{e}", "Could not check for updates: {e}"))
                }
            };
            if let Some(note) = note.filter(|_| checked.manual) {
                update_note.set(Some(note));
                platform::show_window();
            }
        }
    });
    // 窗口关在托盘中（没有在用）一段时间后，自动安装下载好的更新并在托盘中重新运行。
    // 草稿每次编辑都已保存，不会丢失正在写的内容。
    use_future(move || async move {
        if !tray::SUPPORTED || boot.selftest {
            return;
        }
        let mut hidden_since: Option<std::time::Instant> = None;
        loop {
            tokio::time::sleep(std::time::Duration::from_secs(15)).await;
            if platform::window_visible() {
                hidden_since = None;
                continue;
            }
            let since = *hidden_since.get_or_insert_with(std::time::Instant::now);
            let ready = update_ready.peek().clone();
            if let Some(ready) = ready
                && since.elapsed() >= update::IDLE_BEFORE_INSTALL
                && update::enabled()
                && let Err(e) = update::restart_now(&ready, update::How::Background)
            {
                // 不再自动重试；窗口中的提示仍可手动“重启并更新”。
                update_error.set(Some(e));
                return;
            }
        }
    });
    platform::use_quit_on_close();
    // 托盘菜单的“立即同步”。
    let mut sync_request = use_signal(|| 0u64);
    tray::use_tray(
        tray::SUPPORTED && !boot.selftest,
        boot.hidden,
        move || sync_request += 1,
        update_ready.into(),
    );
    let panel = dialog().is_some();
    use_effect(use_reactive!(|panel| {
        let _ = panel;
        platform::redraw();
    }));
    let current = selected();
    let suggested = current
        .is_empty()
        .then(|| boot.account.clone().zip(boot.mailbox_dir.clone()))
        .flatten()
        .map(|(account, dir)| Profile {
            aliases: Vec::new(),
            name: String::new(),
            color: None,
            account,
            signature: String::new(),
            dir: std::path::absolute(&dir).unwrap_or(dir),
        });
    // 所有账号都在同一个界面中同步；邮件栏顶部的切换器只决定显示哪些账号。
    let view = rsx! { MailboxSession {key:"{generation}",profiles:current.clone(),initial_shown:all.peek().shown(),dialog,mailto,activated,sync_request:sync_request()} };
    rsx! {
      div { class: "desktop-root",
        div { inert:panel.then_some(""), style:"display:contents",
            {view}
            if let Some(ready) = update_ready().filter(|_| !update_later()) {
                div { class:"update-bar", role:"status",
                    div { class:"update-text",
                        strong { {t!("{APP_NAME} {} 已下载", "{APP_NAME} {} is ready", ready.version)} }
                        span { {tr("现在重启即可更新；窗口关到托盘后也会自动安装。", "Restart now to update, or it installs on its own while the window is closed to the tray.")} }
                        if let Some(e) = update_error() { span { class:"update-error", "{e}" } }
                    }
                    button { class:"primary", onclick:move |_| {
                        if let Err(e) = update::restart_now(&ready, update::How::Restart) { update_error.set(Some(e)); }
                    }, {tr("重启并更新", "Restart and update")} }
                    button { class:"ghost", onclick:move |_| update_later.set(true), {tr("稍后", "Later")} }
                }
            } else if let Some(note) = update_note() {
                div { class:"update-bar", role:"status",
                    div { class:"update-text", span { "{note}" } }
                    button { class:"ghost", onclick:move |_| update_note.set(None), {tr("关闭", "Close")} }
                }
            }
        }
        if panel {
            settings_window::SettingsWindow { state: dialog, load_error: initial.as_ref().err().cloned(), accounts: all(),
                suggested,
                on_selected: move |accounts:Accounts| {
                    selected.set(accounts.profiles.clone());
                    all.set(accounts);
                    generation += 1;
                    dialog.set(None);
                },
            }
        }
      }
    }
}

/// 各邮箱收件箱中的未读邮件（键含 `.eml`）；没有邮箱目录或数据库时为 `None`。会读磁盘，在后台线程中调用。
/// 各邮箱收件箱和已发送中加了旗标的邮件键。读不出的邮箱算作没有旗标。
fn read_flag_states(dirs: &[Option<PathBuf>]) -> Vec<std::collections::BTreeSet<String>> {
    dirs.iter()
        .map(|dir| {
            dir.as_deref()
                .and_then(|dir| mail_store::flagged(dir).ok())
                .unwrap_or_default()
        })
        .collect()
}

fn read_unread_states(
    dirs: &[Option<PathBuf>],
) -> Vec<Result<Option<std::collections::BTreeSet<String>>, String>> {
    dirs.iter()
        .map(|dir| {
            dir.as_deref()
                .map(mail_store::inbox_unread)
                .transpose()
                .map_err(|e| e.to_string())
        })
        .collect()
}

/// 各邮箱归档、垃圾邮件和已删除中的未读邮件键；读取失败时当作没有。
fn read_filed_unread(
    dirs: &[Option<PathBuf>],
) -> Vec<std::collections::BTreeMap<mail_store::SpecialFolder, std::collections::BTreeSet<String>>>
{
    dirs.iter()
        .map(|dir| {
            dir.as_deref()
                .and_then(|dir| mail_store::filed_unread(dir).ok())
                .unwrap_or_default()
        })
        .collect()
}

#[component]
fn MailboxSession(
    profiles: Vec<Profile>,
    /// 与 `profiles` 一一对应：打开时哪些账号显示在邮件列表中。
    initial_shown: Vec<bool>,
    dialog: Signal<Option<OpenSettings>>,
    mut mailto: Signal<Option<mail_store::compose::NewDraft>>,
    mut activated: Signal<Option<(String, String)>>,
    /// 托盘菜单每点一次“立即同步”加一。
    sync_request: u64,
) -> Element {
    let args = ARGS.get().expect("args");
    let collection = use_signal(|| Collection::new(&profiles, args));
    // 各账号的颜色和简称；只有一个账号时为空。
    let marks = use_signal(|| Mark::for_profiles(&profiles));
    // 邮件列表、搜索、文件夹区和日历显示哪些账号。隐藏的账号照常同步和通知新邮件。
    let mut shown = use_signal(|| initial_shown);
    let mut view_menu = use_signal(|| false);
    let mut sync_status = use_signal(|| None::<String>);
    // 各邮箱的邮件用 `Arc` 共享：同步线程拿到的是当前邮件的快照（复制指针），在后台比较有没有变化。
    let mut filed = use_signal(Vec::<Arc<FiledBatch>>::new);
    let mut batches = use_signal(|| {
        let (initial, folders, warning) = Collection::load(&profiles, args);
        filed.set(folders.into_iter().map(Arc::new).collect());
        if warning.is_some() {
            sync_status.set(warning);
        }
        initial.into_iter().map(Arc::new).collect::<Vec<_>>()
    });
    // 邮件和按人归组在同一个 memo 中计算：分成两个 memo 时，同步删掉邮件后其他 memo 可能读到
    // 新邮件列表配旧的归组，序号越界。
    // 旗标筛选打开时联系人列表和邮件列表只显示加了旗标的邮件。旗标和邮件一起参与归组，序号不会错位。
    let mut flag_filter = use_signal(|| false);
    let mut flag_states = use_signal(|| {
        let dirs: Vec<Option<PathBuf>> = collection
            .peek()
            .sources
            .iter()
            .map(|s| s.directory.clone())
            .collect();
        read_flag_states(&dirs)
    });
    let mail = use_memo(move || {
        Messages::view(
            &batches.read(),
            &shown.read(),
            &collection.read().me,
            &flag_states.read(),
            flag_filter(),
        )
    });
    let filed_items = use_memo(move || folders::collect(&filed.read(), &shown.read()));
    // 左侧 Calendar 入口：显示日历时隐藏邮件各栏，但保留编辑器和草稿。
    // 同步、发送或 AI 分析进行中也能打开日历；同步结束后日历页重新读取。
    let mut calendar_open = use_signal(|| false);
    // 日历页的状态放在会话中：同步结束后邮件视图会重建，日历页的月份、弹窗等不应随之丢失。
    let calendar_state = calendar::use_calendar_state();
    let mut empty_shortcut_root = use_signal(|| None::<std::rc::Rc<MountedData>>);
    let mut list_focus = use_signal(|| false);
    // 左栏显示的文件夹，以及在阅读区打开的文件夹区邮件（也可来自搜索结果中的归档邮件）。
    let mut folder_view = use_signal(|| None::<mail_store::SpecialFolder>);
    let mut folder_pick = use_signal(|| None::<MessageKey>);
    // 上一次移回收件箱的结果，只在它所指的邮件（成功后为空）仍在阅读区时显示。
    let mut folder_status = use_signal(|| None::<(Option<MessageKey>, String)>);
    let mut pinned = use_signal(|| None::<MessageKey>);
    let mut selected = use_signal(|| 0usize);
    // 切换原信会重建 MailboxView，联系人列表的位置属于当前邮箱。
    let contact_scroll_top = use_signal(|| 0.0);
    // 中间邮件列表的滚动位置和“只看纯文本”的邮件同理：点击邮件重建界面后接着原来的地方看。
    let mut timeline_place = use_signal(inbox::TimelinePlace::default);
    let plain_view = use_signal(std::collections::HashSet::<MessageKey>::new);
    // 搜索词、结果和从结果打开的原信放在这一层，切换原信重建界面时保留。
    let search_query = use_signal(String::new);
    let mut search_outcome = use_signal(|| None::<search::Outcome>);
    let mut focus = use_signal(|| None::<MessageKey>);
    let mut search_task = use_signal(|| None::<dioxus::core::Task>);
    // 正在写的新邮件，切换对话或原信时保留。
    let mut compose = use_signal(|| None::<newmsg::Compose>);
    // 回信面板默认收起，只浏览邮件；点“回复”后展开。按原信记下展开或收起，
    // 同步重建界面后保持；换到其他邮件时清除，回到有未发回信的原信时自动展开。
    let mut reply_open = use_signal(|| None::<ReplyPanel>);
    // 切换邮件时收起的转发，回到它的原信时重新打开。
    let parked = use_signal(Vec::<newmsg::Compose>::new);
    let new_busy = use_signal(|| false);

    let mut syncing = use_signal(|| false);
    let mut revision = use_signal(|| 0u64);

    let mut read_revision = use_signal(|| 0u64);
    // 各邮箱的目录：未读状态和草稿标记在后台线程中按目录读取。
    let source_dirs = move || -> Vec<Option<PathBuf>> {
        collection
            .peek()
            .sources
            .iter()
            .map(|s| s.directory.clone())
            .collect()
    };
    // 各邮箱的未读状态要打开邮箱数据库、解析同步检查点：在后台线程中读取，读完再更新界面，
    // 同步结束或改了已读状态时不占用界面线程。只有打开窗口时的第一次在这里直接读取。
    let mut unread_states = use_signal(|| read_unread_states(&source_dirs()));
    let mut filed_unread_states = use_signal(|| read_filed_unread(&source_dirs()));
    // 有未读邮件的文件夹（归档、垃圾邮件、已删除），在文件夹图标上画小点。
    let folder_unread = use_memo(move || {
        let states = filed_unread_states.read();
        folders::unread_folders(&filed_items.read(), &states)
    });
    let mut unread_reads = use_signal(|| 0u64);
    use_effect(move || {
        let _ = (revision(), read_revision());
        // 先后发出的两次读取可能乱序完成：只采用最后一次的结果。
        unread_reads += 1;
        let ticket = *unread_reads.peek();
        let dirs = source_dirs();
        spawn(async move {
            let (tx, rx) = futures_channel::oneshot::channel();
            std::thread::spawn(move || {
                let _ = tx.send((read_unread_states(&dirs), read_filed_unread(&dirs)));
            });
            if let Ok((states, filed_states)) = rx.await
                && *unread_reads.peek() == ticket
            {
                if *unread_states.peek() != states {
                    unread_states.set(states);
                }
                if *filed_unread_states.peek() != filed_states {
                    filed_unread_states.set(filed_states);
                }
            }
        });
    });
    let unread = use_memo(move || {
        let data = collection.read();
        let states = unread_states.read();
        let mut notes = Vec::new();
        for (source, state) in data.sources.iter().zip(states.iter()) {
            if let Err(e) = state {
                let label = source
                    .account
                    .as_ref()
                    .map_or(tr("当前邮箱", "This mailbox"), |a| a.address());
                notes.push(t!(
                    "{label} 的未读状态读取失败：{e}",
                    "Could not read unread state for {label}: {e}"
                ));
            }
        }
        let flags: Vec<bool> = mail
            .read()
            .keys
            .iter()
            .map(|key| match states.get(key.source) {
                Some(Ok(Some(unread))) => unread.contains(&format!("{}.eml", key.id)),
                _ => false,
            })
            .collect();
        // 切换器中各邮箱的未读数量，包括隐藏的邮箱。
        let counts: Vec<usize> = states
            .iter()
            .map(|state| match state {
                Ok(Some(unread)) => unread.len(),
                _ => 0,
            })
            .collect();
        (flags, notes.join(" · "), counts)
    });
    if args.selftest {
        use_future(|| async { selftest::run().await });
    }

    // 同步账号到 --mailbox 目录，然后重新读取。
    let mut tick = use_signal(|| 0u64);
    let mut editor_revision = use_signal(|| 0u64);
    // 哪些邮件下有未发的回信草稿，在联系人行标记“草稿”。切换对话时写信框已先保存，届时重新读取。
    // 读草稿库在后台线程中进行（每次点联系人都要重新读），读完再更新标记。
    let draft_parents = move |dirs: &[Option<PathBuf>]| {
        dirs.iter()
            .enumerate()
            .filter_map(|(i, dir)| Some((i, drafts::load(dir.as_deref()?).ok()?)))
            .flat_map(|(i, map)| map.into_keys().map(move |id| (i, id)))
            .collect::<std::collections::HashSet<(usize, String)>>()
    };
    let mut parents = use_signal(|| draft_parents(&source_dirs()));
    let mut parent_reads = use_signal(|| 0u64);
    use_effect(move || {
        let _ = (revision(), selected(), pinned(), editor_revision());
        parent_reads += 1;
        let ticket = *parent_reads.peek();
        let dirs = source_dirs();
        spawn(async move {
            let (tx, rx) = futures_channel::oneshot::channel();
            std::thread::spawn(move || {
                let _ = tx.send(draft_parents(&dirs));
            });
            if let Ok(found) = rx.await
                && *parent_reads.peek() == ticket
                && *parents.peek() != found
            {
                parents.set(found);
            }
        });
    });
    let drafted = use_memo(move || {
        let parents = parents.read();
        mail.read()
            .keys
            .iter()
            .map(|k| parents.contains(&(k.source, k.id.clone())))
            .collect::<Vec<bool>>()
    });
    let managed = !profiles.is_empty();
    // 正在修改已读状态。与同步分开：自动标为已读发生在浏览时，不能让阅读区变为不可操作。
    // 两者写同一个检查点，所以同步进行时不改，正在改时也不开始新的修改。
    let mut marking = use_signal(|| false);
    let set_read = use_callback(move |(index, read): (usize, bool)| {
        if syncing() || marking() || dialog.peek().is_some() {
            return;
        }
        let Some(key) = mail.peek().keys.get(index).cloned() else {
            return;
        };
        let source = collection.peek().sources[key.source].clone();
        let (Some(account), Some(dir)) = (source.account, source.directory) else {
            return;
        };
        marking.set(true);
        spawn(async move {
            let (tx, rx) = futures_channel::oneshot::channel();
            let changed = key.clone();
            std::thread::spawn(move || {
                let credentials =
                    mail_sync::credentials::KeyringStore::for_desktop_account(managed);
                let result = account
                    .connection(credentials, LoginMode::Interactive)
                    .and_then(|mut c| c.set_read(&dir, &key.id, read));
                let _ = tx.send(result);
            });
            match rx.await {
                Ok(Ok(())) => {
                    // 未读状态在后台重新读取；界面先按这次修改更新，不等读取完成，
                    // 免得这期间同一封邮件又被当作未读再标一次。
                    if let Some(Ok(Some(unread))) = unread_states.write().get_mut(changed.source) {
                        let name = format!("{}.eml", changed.id);
                        if read {
                            unread.remove(&name);
                        } else {
                            unread.insert(name);
                        }
                    }
                    read_revision += 1;
                    sync_status.set(None);
                }
                Ok(Err(e)) => sync_status.set(Some(if read {
                    t!("标为已读失败：{e}", "Could not mark as read: {e}")
                } else {
                    t!("标为未读失败：{e}", "Could not mark as unread: {e}")
                })),
                Err(_) => sync_status.set(Some(
                    if read {
                        tr(
                            "标为已读的后台任务意外结束",
                            "Marking as read stopped unexpectedly",
                        )
                    } else {
                        tr(
                            "标为未读的后台任务意外结束",
                            "Marking as unread stopped unexpectedly",
                        )
                    }
                    .into(),
                )),
            }
            marking.set(false);
        });
    });
    // 在阅读区打开归档、垃圾邮件或已删除中的未读邮件时标为已读。失败的那封不再自动重试。
    let mut filed_read_failed = use_signal(|| None::<MessageKey>);
    use_effect(move || {
        let Some(key) = folder_pick() else {
            return;
        };
        if syncing() || marking() || dialog().is_some() || filed_read_failed() == Some(key.clone())
        {
            return;
        }
        let name = format!("{}.eml", key.id);
        let unread = filed_unread_states
            .read()
            .get(key.source)
            .is_some_and(|m| m.values().any(|set| set.contains(&name)));
        if !unread {
            return;
        }
        let source = collection.peek().sources[key.source].clone();
        let (Some(account), Some(dir)) = (source.account, source.directory) else {
            return;
        };
        marking.set(true);
        spawn(async move {
            let (tx, rx) = futures_channel::oneshot::channel();
            let id = key.id.clone();
            std::thread::spawn(move || {
                let credentials =
                    mail_sync::credentials::KeyringStore::for_desktop_account(managed);
                let result = account
                    .connection(credentials, LoginMode::Interactive)
                    .and_then(|mut c| c.mark_filed_read(&dir, &id));
                let _ = tx.send(result);
            });
            match rx.await {
                Ok(Ok(())) => {
                    // 先按这次修改去掉小点，不等后台重新读取。
                    if let Some(states) = filed_unread_states.write().get_mut(key.source) {
                        for set in states.values_mut() {
                            set.remove(&name);
                        }
                    }
                    read_revision += 1;
                }
                Ok(Err(e)) => {
                    filed_read_failed.set(Some(key));
                    sync_status.set(Some(t!("标为已读失败：{e}", "Could not mark as read: {e}")));
                }
                Err(_) => filed_read_failed.set(Some(key)),
            }
            marking.set(false);
        });
    });
    // 浏览到底部的未读邮件逐封自动标为已读；同步或正在修改时等它结束再继续。
    use_effect(move || {
        let busy = syncing() || marking() || dialog().is_some();
        if busy || !timeline_place.read().has_seen() {
            return;
        }
        let Some(key) = timeline_place.write().take_seen() else {
            return;
        };
        let index = mail.peek().keys.iter().position(|k| *k == key);
        let (flags, _, _) = unread.peek().clone();
        if let Some(index) = index.filter(|&i| flags.get(i).copied().unwrap_or(false)) {
            set_read.call((index, true));
        }
    });
    // 当前对话中各邮件的键，用来在重新归组（旗标筛选、旗标改变）后找回这个对话。
    let selected_keys = move || -> Vec<MessageKey> {
        let snapshot = mail.peek();
        snapshot
            .conversations
            .get(*selected.peek())
            .map(|c| {
                c.messages
                    .iter()
                    .map(|&i| snapshot.keys[i].clone())
                    .collect()
            })
            .unwrap_or_default()
    };
    // 换上新的旗标状态：旗标筛选打开时对话随之增减，当前对话留在选中状态。
    let mut apply_flags = move |states: Vec<std::collections::BTreeSet<String>>| {
        let anchor = selected_keys();
        flag_states.set(states);
        let now = Messages::view(
            &batches.peek(),
            &shown.peek(),
            &collection.peek().me,
            &flag_states.peek(),
            *flag_filter.peek(),
        );
        if let Some(i) = anchor
            .iter()
            .find_map(|key| now.conversation_for(key, &now.conversations))
        {
            selected.set(i);
        }
    };
    // 打开或关掉旗标筛选（调用前先保存写信框）。尽量留在当前联系人上，并回到按人列表。
    let toggle_flag_filter = use_callback(move |()| {
        let anchor = selected_keys();
        let on = !*flag_filter.peek();
        flag_filter.set(on);
        let now = Messages::view(
            &batches.peek(),
            &shown.peek(),
            &collection.peek().me,
            &flag_states.peek(),
            on,
        );
        selected.set(
            anchor
                .iter()
                .find_map(|key| now.conversation_for(key, &now.conversations))
                .unwrap_or(0),
        );
        pinned.set(None);
        focus.set(None);
        folder_view.set(None);
        folder_pick.set(None);
    });
    // 同步结束或改了旗标后在后台重新读取旗标（可能在其他设备上改过）。
    let mut flag_reads = use_signal(|| 0u64);
    use_effect(move || {
        let _ = (revision(), read_revision());
        flag_reads += 1;
        let ticket = *flag_reads.peek();
        let dirs = source_dirs();
        spawn(async move {
            let (tx, rx) = futures_channel::oneshot::channel();
            std::thread::spawn(move || {
                let _ = tx.send(read_flag_states(&dirs));
            });
            if let Ok(states) = rx.await
                && *flag_reads.peek() == ticket
                && *flag_states.peek() != states
            {
                apply_flags(states);
            }
        });
    });
    let flagged = use_memo(move || {
        let snapshot = mail.read();
        let states = flag_states.read();
        (0..snapshot.keys.len())
            .map(|i| snapshot.is_flagged(i, &states))
            .collect::<Vec<bool>>()
    });
    // 给一组邮件（序号指向当前邮件列表）加上或去掉旗标。与改已读状态共用 `marking`：两者都写检查点。
    let set_flagged = use_callback(move |(indices, flag): (Vec<usize>, bool)| {
        if syncing() || marking() || dialog.peek().is_some() {
            return;
        }
        let mut by_source: std::collections::BTreeMap<usize, Vec<String>> = Default::default();
        for key in indices
            .iter()
            .filter_map(|&i| mail.peek().keys.get(i).cloned())
        {
            by_source.entry(key.source).or_default().push(key.id);
        }
        let jobs: Vec<(usize, AccountConfig, PathBuf, Vec<String>)> = by_source
            .into_iter()
            .filter_map(|(source, ids)| {
                let s = collection.peek().sources[source].clone();
                Some((source, s.account?, s.directory?, ids))
            })
            .collect();
        if jobs.is_empty() {
            return;
        }
        marking.set(true);
        spawn(async move {
            let (tx, rx) = futures_channel::oneshot::channel();
            std::thread::spawn(move || {
                let credentials =
                    mail_sync::credentials::KeyringStore::for_desktop_account(managed);
                let results: Vec<(usize, Vec<String>, Result<(), String>)> = jobs
                    .into_iter()
                    .map(|(source, account, dir, ids)| {
                        let result = account
                            .connection(credentials, LoginMode::Interactive)
                            .and_then(|mut c| c.set_flagged(&dir, &ids, flag))
                            .map_err(|e| e.to_string());
                        (source, ids, result)
                    })
                    .collect();
                let _ = tx.send(results);
            });
            match rx.await {
                Ok(results) => {
                    // 界面先按这次修改更新，不等后台重新读取。
                    let mut next = flag_states.peek().clone();
                    let mut errors = Vec::new();
                    for (source, ids, result) in results {
                        match result {
                            Ok(()) => {
                                if let Some(set) = next.get_mut(source) {
                                    for id in ids {
                                        let name = format!("{id}.eml");
                                        if flag {
                                            set.insert(name);
                                        } else {
                                            set.remove(&name);
                                        }
                                    }
                                }
                            }
                            Err(e) => errors.push(e),
                        }
                    }
                    apply_flags(next);
                    read_revision += 1;
                    sync_status.set(if errors.is_empty() {
                        None
                    } else if flag {
                        Some(t!(
                            "加旗标失败：{}",
                            "Could not flag: {}",
                            errors.join("; ")
                        ))
                    } else {
                        Some(t!(
                            "取消旗标失败：{}",
                            "Could not unflag: {}",
                            errors.join("; ")
                        ))
                    });
                }
                Err(_) => sync_status.set(Some(
                    tr(
                        "修改旗标的后台任务意外结束",
                        "Changing flags stopped unexpectedly",
                    )
                    .into(),
                )),
            }
            marking.set(false);
        });
    });
    // 选中对话、邮件集合或同步结果变化时，重新定位有未发草稿的原信。
    let locate = move |snapshot: &Messages| {
        let data = collection.peek();
        let convs = &snapshot.conversations;
        if convs.is_empty() {
            return (0, None, None);
        }
        snapshot.open_reply(
            &convs[selected.peek().min(convs.len() - 1)],
            &data.me,
            &data.sources,
            pinned.peek().as_ref(),
        )
    };
    // 当前打开的原信。同步、移回收件箱和服务器搜索期间仍可切换对话，后台任务结束后
    // 按这时打开的原信重新定位，而不是拉回开始时的那封。
    let current_anchor = move || {
        let snapshot = mail.peek();
        let (active, _, _) = locate(&snapshot);
        snapshot.keys.get(active).cloned()
    };
    // 把文件夹区中的一封邮件移回收件箱：服务商确认后同步该邮箱并重新读取。
    let restore = use_callback(move |(key, anchor): (MessageKey, Option<MessageKey>)| {
        if syncing() || dialog.peek().is_some() {
            return;
        }
        let source = collection.peek().sources[key.source].clone();
        let (Some(account), Some(dir)) = (source.account, source.directory) else {
            return;
        };
        syncing.set(true);
        folder_status.set(None);
        spawn(async move {
            let (tx, rx) = futures_channel::oneshot::channel();
            let id = key.id.clone();
            std::thread::spawn(move || {
                let credentials =
                    mail_sync::credentials::KeyringStore::for_desktop_account(managed);
                let result = account
                    .connection(credentials, LoginMode::Interactive)
                    .and_then(|mut c| c.restore_to_inbox(&dir, &id))
                    .map_err(|e| e.to_string())
                    .and_then(|folder| load_mailbox(&dir).map(|loaded| (folder, loaded)));
                let _ = tx.send(result);
            });
            match rx.await {
                Ok(Ok((folder, (messages, now_filed)))) => {
                    let anchor = anchor.and_then(|_| current_anchor());
                    batches.write()[key.source] = Arc::new(messages);
                    filed.write()[key.source] = Arc::new(now_filed);
                    if let Some(anchor) = anchor {
                        let mail = Messages::view(
                            &batches.peek(),
                            &shown.peek(),
                            &collection.peek().me,
                            &flag_states.peek(),
                            *flag_filter.peek(),
                        );
                        if let Some(i) = mail.conversation_for(&anchor, &mail.conversations) {
                            selected.set(i);
                        }
                    }
                    folder_pick.set(None);
                    revision += 1;
                    folder_status.set(Some((
                        None,
                        t!(
                            "已从“{}”移回收件箱，可在按人列表中找到。",
                            "Moved from {} back to the inbox. You can find it in the people list.",
                            folder.label()
                        ),
                    )));
                }
                Ok(Err(e)) => folder_status.set(Some((
                    Some(key),
                    t!(
                        "移回收件箱失败：{e}",
                        "Could not move back to the inbox: {e}"
                    ),
                ))),
                Err(_) => folder_status.set(Some((
                    Some(key),
                    tr(
                        "移回收件箱的后台任务意外结束",
                        "Moving back to the inbox stopped unexpectedly",
                    )
                    .into(),
                ))),
            }
            syncing.set(false);
        });
    });
    // 在服务器上搜索更早的邮件：下载本地还没有的结果后重新读取邮箱，结果随即出现在本地搜索中。
    let mut server_status = use_signal(|| None::<(String, String)>);
    let search_server = use_callback(move |(query, anchor): (String, Option<MessageKey>)| {
        let sources = collection.peek().sources.clone();
        let visible = shown.peek().clone();
        let query = query.trim().to_owned();
        if syncing() || dialog.peek().is_some() || query.is_empty() {
            return;
        }
        syncing.set(true);
        server_status.set(None);
        spawn(async move {
            let (tx, rx) = futures_channel::oneshot::channel();
            let asked = query.clone();
            std::thread::spawn(move || {
                let (mut found, mut downloaded) = (0, 0);
                let mut updates = Vec::new();
                let mut errors = Vec::new();
                for (i, source) in sources.iter().enumerate() {
                    let (Some(account), Some(dir)) = (&source.account, &source.directory) else {
                        continue;
                    };
                    if !collection::is_shown(&visible, i) {
                        continue;
                    }
                    let credentials =
                        mail_sync::credentials::KeyringStore::for_desktop_account(managed);
                    let result = account
                        .connection(credentials, LoginMode::Interactive)
                        .and_then(|mut c| c.search_server(dir, &query));
                    match result {
                        Ok(r) => {
                            found += r.found;
                            downloaded += r.downloaded;
                            if r.downloaded > 0 {
                                match load_mailbox(dir) {
                                    Ok(messages) => updates.push((i, messages)),
                                    Err(e) => {
                                        errors.push(t!("{}：{e}", "{}: {e}", account.address()))
                                    }
                                }
                            }
                        }
                        Err(e) => errors.push(t!("{}：{e}", "{}: {e}", account.address())),
                    }
                }
                let mut status = if found == 0 {
                    tr(
                        "服务器上也没有找到。",
                        "Nothing found on the server either.",
                    )
                    .to_owned()
                } else {
                    t!(
                        "服务器上找到 {found} 封（每个邮箱最多取最新 {} 封），新下载 {downloaded} 封。",
                        "Found {found} on the server (newest {} per mailbox at most), downloaded {downloaded} new.",
                        mail_sync::SERVER_SEARCH_LIMIT
                    )
                };
                if !errors.is_empty() {
                    status.push_str(&t!(
                        "搜索失败：{}",
                        " Search failed: {}",
                        errors.join(" · ")
                    ));
                }
                let _ = tx.send((updates, status));
            });
            match rx.await {
                Ok((updates, status)) => {
                    if !updates.is_empty() {
                        let anchor = anchor.and_then(|_| current_anchor());
                        let mut current = batches.write();
                        for (i, (messages, now_filed)) in updates {
                            current[i] = Arc::new(messages);
                            filed.write()[i] = Arc::new(now_filed);
                        }
                        // 新下载的邮件会改变对话顺序，按原信重新定位当前对话。
                        if let Some(key) = anchor {
                            let mail = Messages::view(
                                &current,
                                &shown.peek(),
                                &collection.peek().me,
                                &flag_states.peek(),
                                *flag_filter.peek(),
                            );
                            if let Some(i) = mail.conversation_for(&key, &mail.conversations) {
                                selected.set(i);
                            }
                        }
                        drop(current);
                        revision += 1;
                    }
                    server_status.set(Some((asked, status)));
                }
                Err(_) => server_status.set(Some((
                    asked,
                    tr(
                        "后台任务意外结束",
                        "The background task stopped unexpectedly",
                    )
                    .into(),
                ))),
            }
            syncing.set(false);
        });
    });
    // 上一次同步结束的时间，定时同步从这里开始计算间隔。
    let mut synced_at = use_signal(std::time::Instant::now);
    let sync = use_callback(move |(login, anchor): (LoginMode, Option<MessageKey>)| {
        let sources = collection.peek().sources.clone();
        if syncing()
            || dialog.peek().is_some()
            || sources
                .iter()
                .all(|s| s.account.is_none() || s.directory.is_none())
        {
            return;
        }
        syncing.set(true);
        sync_status.set(Some(tr("正在同步……", "Syncing…").into()));
        // 同步前的邮件（只复制指针），在后台线程中与同步结果比较。
        let known = (batches.peek().clone(), filed.peek().clone());
        spawn(async move {
            let (tx, rx) = futures_channel::oneshot::channel();
            std::thread::spawn(move || {
                let read_editor = || -> Result<_, mail_store::Error> {
                    anchor
                        .as_ref()
                        .and_then(|key| {
                            sources[key.source].directory.as_ref().map(|dir| (key, dir))
                        })
                        .map(|(key, dir)| {
                            Ok((
                                drafts::load(dir)?.remove(&key.id),
                                drafts::copies(dir, &key.id)?,
                            ))
                        })
                        .transpose()
                };
                let before = read_editor();
                let mut updates = Vec::new();
                let mut synced = false;
                let mut statuses = Vec::new();
                for (i, source) in sources.iter().enumerate() {
                    let (Some(account), Some(dir)) = (&source.account, &source.directory) else {
                        continue;
                    };
                    let status = match mailbox::sync(
                        account,
                        mail_sync::credentials::KeyringStore::for_desktop_account(managed),
                        dir,
                        login,
                    ) {
                        Ok(result) => {
                            // 读取失败时不通知，邮件照常显示。
                            let unread = mail_store::inbox_unread(dir).unwrap_or_default();
                            // 定时同步多半没有新邮件：邮件没变时不交给界面，界面不必重新归组和渲染。
                            // 比较在这里（后台线程）进行，界面线程不用逐封比较整个邮箱。
                            let same = known.0.get(i).is_some_and(|b| **b == result.messages)
                                && known.1.get(i).is_some_and(|f| **f == result.filed);
                            synced = true;
                            if !same {
                                updates.push((i, (result.messages, result.filed), unread));
                            }
                            result.status
                        }
                        Err(e) => Some(t!("同步失败：{e}", "Sync failed: {e}")),
                    };
                    // 同步顺利的账号不显示状态。
                    let Some(status) = status else { continue };
                    statuses.push(if sources.len() > 1 {
                        t!("{}：{status}", "{}: {status}", account.address())
                    } else {
                        status
                    });
                }
                let changed =
                    anchor.is_none() || before.is_err() || before.ok() != read_editor().ok();
                let _ = tx.send((updates, synced, statuses.join(" · "), anchor, changed));
            });
            match rx.await {
                Ok((updates, synced, status, anchor, changed)) => {
                    // 同步期间换过原信时，它的写信框是在同步途中载入的：结束后重新读取草稿。
                    let here = anchor.as_ref().and_then(|_| current_anchor());
                    let changed = changed || here != anchor;
                    let anchor = here;
                    if !updates.is_empty() {
                        let mut current = batches.write();
                        let mut arrived = Vec::new();
                        for (i, (messages, now_filed), unread) in updates {
                            if let Some(account) = &collection.peek().sources[i].account {
                                arrived.extend(notify::fresh_mail(
                                    account.address(),
                                    &current[i],
                                    &messages,
                                    &unread,
                                    &collection.peek().me,
                                ));
                            }
                            current[i] = Arc::new(messages);
                            filed.write()[i] = Arc::new(now_filed);
                        }
                        // 窗口在前台时不打扰；关闭到托盘或在其他窗口工作时弹出系统通知。
                        let watching = platform::window_visible() && platform::window_focused();
                        if !arrived.is_empty()
                            && !watching
                            && !settings::Settings::load().mute_notifications
                        {
                            notify::show(&arrived);
                        }
                        if let Some(key) = anchor {
                            let mail = Messages::view(
                                &current,
                                &shown.peek(),
                                &collection.peek().me,
                                &flag_states.peek(),
                                *flag_filter.peek(),
                            );
                            match mail.conversation_for(&key, &mail.conversations) {
                                Some(i) => selected.set(i),
                                None => {
                                    pinned.set(None);
                                    selected.set(0);
                                }
                            }
                        }
                    }
                    // 邮件没变时已读状态和草稿仍可能在其他设备上改过：照常重新读取。
                    if synced {
                        if changed || login == LoginMode::Interactive {
                            editor_revision += 1;
                        }
                        revision += 1;
                    }
                    // 正在写的新邮件可能已被服务端版本替换，或在其他设备发出、删除。
                    let mut status = status;
                    let mut add = |note: &str| {
                        if !status.is_empty() {
                            status.push_str(tr("；", "; "));
                        }
                        status.push_str(note);
                    };
                    let mut open = compose.write();
                    if let Some(state) = open.as_mut() {
                        match state.refresh(&collection.peek().sources) {
                            Ok(true) => {}
                            Ok(false) => {
                                *open = None;
                                add(tr(
                                    "正在编辑的新邮件已在其他设备发出或删除",
                                    "The new message you were editing was sent or deleted on another device",
                                ));
                            }
                            Err(e) => add(&t!(
                                "读取新邮件草稿失败：{e}",
                                "Could not read new message drafts: {e}"
                            )),
                        }
                    }
                    drop(open);
                    sync_status.set((!status.is_empty()).then_some(status));
                }
                Err(_) => sync_status.set(Some(
                    tr(
                        "同步失败：后台任务意外结束",
                        "Sync failed: the background task stopped unexpectedly",
                    )
                    .into(),
                )),
            }
            synced_at.set(std::time::Instant::now());
            syncing.set(false);
        });
    });

    // 空邮箱也可能正在编辑新邮件。同步前保存屏幕上的内容，输入时推迟后台同步。
    let save_empty_editor = move |only_idle| async move {
        let sources = collection.peek().sources.clone();
        match newmsg::save_open(compose, &sources, only_idle).await {
            Ok(saved) => saved,
            Err(e) => {
                sync_status.set(Some(e));
                false
            }
        }
    };
    let empty_sync = use_callback(move |mode: LoginMode| {
        if *new_busy.peek() || *syncing.peek() || dialog.peek().is_some() {
            return;
        }
        spawn(async move {
            if save_empty_editor(mode == LoginMode::SavedOnly).await && !*new_busy.peek() {
                sync.call((mode, None));
            }
        });
    });

    use_future(move || async move {
        let connected = collection
            .peek()
            .sources
            .iter()
            .any(|s| s.account.is_some() && s.directory.is_some());
        let seconds = std::env::var("PARLEY_SYNC_INTERVAL_SECONDS")
            .ok()
            .and_then(|v| v.parse::<u32>().ok())
            .unwrap_or(300);
        if !connected || seconds == 0 || args.selftest {
            return;
        }
        if managed {
            sync.call((LoginMode::SavedOnly, None));
        }
        // 间隔从上次同步结束时算起：账号多、网络慢时一次同步可能接近间隔，不会接连不断地同步。
        let interval = std::time::Duration::from_secs(seconds.into());
        let mut ticked = std::time::Instant::now();
        loop {
            tokio::time::sleep(interval.min(std::time::Duration::from_millis(500))).await;
            if ticked.elapsed() < interval
                || synced_at.peek().elapsed() < interval
                || dialog.peek().is_some()
                || *syncing.peek()
            {
                continue;
            }
            ticked = std::time::Instant::now();
            if mail.peek().conversations.is_empty() {
                empty_sync.call(LoginMode::SavedOnly);
            } else {
                tick += 1;
            }
        }
    });

    // 托盘菜单“立即同步”：与定时同步相同，先保存空闲的编辑器再同步。
    let mut last_request = use_signal(|| sync_request);
    use_effect(use_reactive!(|sync_request| {
        if *last_request.peek() == sync_request {
            return;
        }
        last_request.set(sync_request);
        if mail.peek().conversations.is_empty() {
            empty_sync.call(LoginMode::SavedOnly);
        } else {
            tick += 1;
        }
    }));

    // 输入停顿后在后台搜索；同步带来新邮件时按同一搜索词刷新结果。
    use_effect(move || {
        let query = search_query();
        let _ = (revision(), shown());
        if let Some(task) = search_task.write().take() {
            task.cancel();
        }
        if query.trim().is_empty() {
            search_outcome.set(None);
            return;
        }
        let task = spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(150)).await;
            let request = search::Request::new(
                &query,
                &collection.peek().sources,
                &shown.peek(),
                &mail.peek(),
            );
            let (tx, rx) = futures_channel::oneshot::channel();
            std::thread::spawn(move || {
                let _ = tx.send(request.run());
            });
            if let Ok(outcome) = rx.await {
                search_outcome.set(Some(outcome));
            }
        });
        search_task.set(Some(task));
    });

    let open_reply = use_memo(move || {
        let _ = (revision(), selected(), pinned(), collection.read());
        let snapshot = mail.read();
        let found = locate(&snapshot);
        let key = snapshot.keys.get(found.0).cloned();
        (found, key)
    });
    // 备忘的结果可能还对应同步前的邮件列表；不一致时按当前列表重新定位，避免序号错位。
    let (active, saved, load_error) = {
        let snapshot = mail.read();
        let ((active, saved, load_error), key) = open_reply();
        if snapshot.keys.get(active) == key.as_ref() {
            (active, saved, load_error)
        } else {
            locate(&snapshot)
        }
    };
    // 切换显示哪些邮箱。调用前写信框已保存。当前对话仍在显示中时留在原处，否则回到列表顶端。
    let change_view = use_callback(move |next: Vec<bool>| {
        if next == *shown.peek() || !next.iter().any(|&s| s) {
            return;
        }
        let anchor = pinned
            .peek()
            .clone()
            .or_else(|| open_reply.peek().1.clone());
        if managed && let Err(e) = Accounts::show(&next) {
            sync_status.set(Some(t!(
                "未能保存显示的邮箱：{e}",
                "Could not save which mailboxes to show: {e}"
            )));
        }
        let current = Messages::view(
            &batches.peek(),
            &next,
            &collection.peek().me,
            &flag_states.peek(),
            *flag_filter.peek(),
        );
        match anchor.and_then(|key| current.conversation_for(&key, &current.conversations)) {
            Some(i) => selected.set(i),
            None => {
                pinned.set(None);
                selected.set(0);
            }
        }
        let hidden = |key: &Option<MessageKey>| {
            key.as_ref()
                .is_some_and(|k| !collection::is_shown(&next, k.source))
        };
        if hidden(&focus.peek()) {
            focus.set(None);
        }
        if hidden(&folder_pick.peek()) {
            folder_pick.set(None);
        }
        shown.set(next);
    });

    // 点击新邮件通知：回到邮件，打开这封邮件所在的对话。
    use_effect(move || {
        let Some((address, id)) = activated() else {
            return;
        };
        activated.set(None);
        let source = collection.peek().sources.iter().position(|s| {
            s.account
                .as_ref()
                .is_some_and(|a| a.address().eq_ignore_ascii_case(&address))
        });
        let Some(source) = source else { return };
        let key = MessageKey { source, id };
        // 通知来自隐藏的邮箱：先把它显示出来。
        if !collection::is_shown(&shown.peek(), source) {
            let mut next = shown.peek().clone();
            next[source] = true;
            change_view.call(next);
        }
        let current = Messages::view(
            &batches.peek(),
            &shown.peek(),
            &collection.peek().me,
            &flag_states.peek(),
            *flag_filter.peek(),
        );
        if let Some(i) = current.conversation_for(&key, &current.conversations) {
            calendar_open.set(false);
            folder_view.set(None);
            folder_pick.set(None);
            pinned.set(Some(key.clone()));
            selected.set(i);
            focus.set(Some(key));
        }
    });

    let mut initial = use_signal(|| if !managed { args.draft.clone() } else { None });
    let source_labels = marks.peek().clone();
    let (flags, read_error, unread_counts) = unread();
    let view_shown = shown();
    let items = filed_items();
    let picked = folder_pick().and_then(|k| items.iter().find(|i| i.key == k).cloned());
    let shown_status = folder_status()
        .filter(|(key, _)| *key == folder_pick())
        .map(|(_, status)| status);
    let picked_origin = picked
        .as_ref()
        .and_then(|i| source_labels.get(i.key.source).cloned());
    let can_restore = picked.as_ref().is_some_and(|i| {
        let source = &collection.peek().sources[i.key.source];
        source.account.is_some() && source.directory.is_some()
    });
    let mut empty_compose = move |draft| {
        let data = collection.peek();
        let visible = shown.peek();
        let sender = data
            .sources
            .iter()
            .enumerate()
            .position(|(i, s)| s.account.is_some() && collection::is_shown(&visible, i))
            .or_else(|| data.sources.iter().position(|s| s.account.is_some()))
            .unwrap_or(0);
        drop(visible);
        let mut state = newmsg::Compose::new(sender, draft, &data.sources[sender].signature);
        match state.store(&data.sources) {
            Ok(()) => {
                compose.set(Some(state));
                calendar_open.set(false);
            }
            Err(e) => sync_status.set(Some(e)),
        }
    };
    use_effect(move || {
        if !mail.read().conversations.is_empty()
            || syncing()
            || new_busy()
            || dialog().is_some()
            || mailto.read().is_none()
        {
            return;
        }
        let Some(draft) = mailto.write().take() else {
            return;
        };
        spawn(async move {
            if save_empty_editor(false).await {
                empty_compose(draft);
            }
        });
    });
    if mail.read().conversations.is_empty() {
        let can_sync = collection
            .peek()
            .sources
            .iter()
            .any(|s| s.account.is_some() && s.directory.is_some());
        let panel = compose.read().as_ref().map(|c| {
            let id = format!("{}:{}", c.id, c.version);
            rsx! { newmsg::NewMessage { key:"{id}", compose, sources:collection.peek().sources.clone(),
                my_name:args.ai.my_name.clone(), managed, syncing:syncing(), busy:new_busy,
                on_sent:move |_|sync.call((LoginMode::Interactive,None)) } }
        });
        let account_label = collection.peek().sources[0]
            .account
            .as_ref()
            .map(|a| a.address().to_owned());
        let busy = syncing() || new_busy();
        let next_view = move |next: Vec<bool>| {
            if new_busy() {
                return;
            }
            if syncing() {
                change_view.call(next);
                return;
            }
            spawn(async move {
                if save_empty_editor(false).await {
                    change_view.call(next);
                }
            });
        };
        let mut compose_new = move |()| {
            if !busy && compose.peek().is_none() {
                empty_compose(Default::default());
            }
        };
        let count = source_labels.len();
        return rsx! {
            style { {STYLE} }
            div { class: "app empty-mailbox",
                onmounted: move |event| empty_shortcut_root.set(Some(event.data())),
                shortcuts::RowFocus { root: empty_shortcut_root, request: list_focus }
                shortcuts::MailBindings {
                    root: empty_shortcut_root,
                    on_action: move |action| {
                        if calendar_open() || dialog.peek().is_some() { return; }
                        match action {
                            shortcuts::MailAction::Compose => compose_new(()),
                            shortcuts::MailAction::Previous | shortcuts::MailAction::Next => {
                                let Some(folder) = *folder_view.peek() else { return };
                                let next = matches!(action, shortcuts::MailAction::Next);
                                let key = shortcuts::adjacent_filed(filed_items.peek().iter(), folder, folder_pick.peek().as_ref(), next);
                                if let Some(key) = key {
                                    folder_pick.set(Some(key));
                                    list_focus.set(true);
                                }
                            }
                            shortcuts::MailAction::Mailbox(index) if count > 1 && index <= count => {
                                view_menu.set(false);
                                next_view(if index == 0 { vec![true; count] } else { account_view::only(count, index - 1) });
                            }
                            _ => {}
                        }
                    }
                }
                MailRail { calendar_open, selftest: false,
                    on_settings: move |_| {
                        if busy { settings_window::open(dialog, None, false); return; }
                        spawn(async move {
                            let saved = save_empty_editor(false).await;
                            settings_window::open(dialog, None, saved);
                        });
                    }
                }
                if calendar_open() {
                    calendar::CalendarView { sources: collection.peek().sources.clone(), labels: source_labels.clone(), shown: view_shown.clone(), revision: revision(), managed, state: calendar_state, syncing: syncing() }
                }
                aside { class:"conv-col", hidden: calendar_open(), aria_label: tr("邮箱", "Mailbox"),
                    SyncBar {
                        account: account_label.clone(),
                        marks: source_labels.clone(), shown: view_shown.clone(), unread: unread_counts.clone(), view_menu,
                        view_disabled: new_busy(),
                        on_view: next_view,
                        syncing: syncing(),
                        can_sync,
                        sync_disabled: busy,
                        on_sync: move |_| empty_sync.call(LoginMode::Interactive),
                        show_compose: true,
                        compose_disabled: busy || panel.is_some(),
                        on_compose: compose_new,
                    }
                    if flag_filter() {
                        inbox::FlagFilter { on: true, disabled: new_busy(),
                            on_toggle: move |_| {
                                if syncing() { toggle_flag_filter.call(()); return; }
                                spawn(async move { if save_empty_editor(false).await { toggle_flag_filter.call(()); } });
                            } }
                    }
                    if let Some(folder) = folder_view() {
                        folders::FolderList { folder, items: items.clone(), picked: folder_pick(), origins: source_labels.clone(), me: collection.peek().me.clone(),
                            on_pick: move |k| folder_pick.set(Some(k)),
                            on_close: move |_| { folder_view.set(None); folder_pick.set(None); } }
                    } else if flag_filter() {
                        div { class:"empty-list", {tr("没有加旗标的邮件。再点一次“只看旗标”显示全部邮件。", "No flagged messages. Click “Flagged” again to show all mail.")} }
                    } else {
                        div { class:"empty-list", {tr("还没有对话。收到或发出的邮件会按联系人列在这里。", "No conversations yet. Mail you send and receive is listed here by person.")} }
                    }
                    SyncStatus { status: sync_status(), syncing: syncing(), on_dismiss: move |_| sync_status.set(None) }
                    folders::FolderNav { items: items.clone(), active: folder_view(), disabled: new_busy(),
                        unread: folder_unread(),
                        on_open: move |folder| { folder_view.set(folder); folder_pick.set(None); } }
                }
                if !calendar_open() && folder_view().is_none() && panel.is_none() && !flag_filter() {
                    newmsg::EmptyInbox { sources:collection.peek().sources.clone(), revision:revision(), busy,
                        on_new:move |_|empty_compose(Default::default()),
                        on_resume:move |entry|compose.set(Some(newmsg::Compose::resume(entry))) }
                }
                if folder_view().is_some() {
                    section { class: if panel.is_some() { "reader" } else { "reader folder-reader" }, hidden: calendar_open(),
                        folders::FolderReader { item: picked.clone(), origin: picked_origin.clone(), can_restore,
                            dir: picked.as_ref().and_then(|p| collection.peek().sources.get(p.key.source).and_then(|s| s.directory.clone())),
                            busy, status: shown_status.clone(), on_restore: move |k| {
                                spawn(async move {
                                    if save_empty_editor(false).await { restore.call((k, None)); }
                                });
                            } }
                    }
                }
                if let Some(panel) = panel {
                    section { class:"compose", hidden:calendar_open(), inert:syncing().then_some(""), aria_label: tr("新邮件", "New message"),
                        {panel}
                    }
                }
            }
        };
    }
    let key = mail.read().keys[active].clone();
    let source_index = key.source;
    let source = collection.peek().sources[key.source].clone();
    let origins: Vec<Mark> = if source_labels.is_empty() {
        Vec::new()
    } else {
        mail.read()
            .keys
            .iter()
            .map(|key| source_labels[key.source].clone())
            .collect()
    };
    let view = rsx! {
        MailboxView {
            unread:flags, drafts: drafted(), read_error, on_read:move |change|set_read.call(change), read_busy: marking(),
            flagged: flagged(), on_flag: move |change| set_flagged.call(change),
            flag_filter: flag_filter(), on_flag_filter: move |_| toggle_flag_filter.call(()), folder_unread: folder_unread(),
            key: "{key.source}:{editor_revision}:{key.id}", active, saved, load_error, source, origins, me:collection.peek().me.clone(),
            cli_draft: initial(),
            conversations: mail.read().conversations.clone(), emails: mail.read().emails.clone(), keys: mail.read().keys.clone(), active_id: key.id.clone(),
            selected: selected(), contact_scroll_top, timeline_place, plain_view, list_focus,
            on_select: move |i| { initial.set(None); reply_open.set(None); pinned.set(None); focus.set(None); folder_pick.set(None); selected.set(i); },
            search_query, search_outcome: search_outcome(), focus: focus(),
            on_found: move |index: usize| {
                let key = mail.peek().keys[index].clone();
                if let Some(i) = mail.peek().conversation_for(&key, &mail.peek().conversations) {
                    initial.set(None);
                    reply_open.set(None);
                    pinned.set(None);
                    folder_pick.set(None);
                    selected.set(i);
                    focus.set(Some(key));
                }
            },
            on_message:move |i:usize| {initial.set(None); reply_open.set(None); folder_pick.set(None); pinned.set(Some(mail.peek().keys[i].clone()));},
            on_reply:move |i:usize| {
                let key = mail.peek().keys[i].clone();
                initial.set(None); folder_pick.set(None);
                reply_open.set(Some(ReplyPanel { key: key.clone(), open: true, focus: true }));
                pinned.set(Some(key));
            },
            reply_open, parked,
            filed_items: items, folder_view, folder_pick, folder_status: shown_status, calendar_open, calendar_revision: revision(), calendar_state,
            picked, picked_origin, can_restore, source_labels, view_shown, unread_counts, view_menu,
            on_view: move |next| change_view.call(next),
            on_restore: { let key = key.clone(); move |k| restore.call((k, Some(key.clone()))) },
            syncing: syncing(), sync_status: sync_status(), on_dismiss_status: move |_| sync_status.set(None), on_sync: { let key = key.clone(); move |mode| { initial.set(None); sync.call((mode,Some(key.clone()))); } },
            server_status: server_status(),
            on_search_server: move |query: String| search_server.call((query, Some(key.clone()))),
            background_tick:tick(),dialog,managed,
            compose, new_busy, incoming: mailto, sources: collection.peek().sources.clone(), source_index,
        }
    };
    // Dioxus 在动态子节点中比较 key，原信变化时需重建编辑器及其异步任务。
    rsx! { {view} }
}

#[component]
fn MailRail(
    mut calendar_open: Signal<bool>,
    selftest: bool,
    on_settings: EventHandler<()>,
) -> Element {
    rsx! {
        nav { class: "rail", aria_label: tr("主导航", "Main navigation"),
            button { class: if calendar_open() { "rail-item" } else { "rail-item active" },
                aria_label: tr("邮件", "Mail"), aria_pressed: "{!calendar_open()}", onclick: move |_| calendar_open.set(false),
                Glyph { icon: Icon::Mail } span { {tr("邮件", "Mail")} } }
            button { class: if calendar_open() { "rail-item active" } else { "rail-item" },
                aria_label: tr("日历", "Calendar"), aria_pressed: "{calendar_open()}", onclick: move |_| calendar_open.set(true),
                Glyph { icon: Icon::Calendar } span { {tr("日历", "Calendar")} } }
            if !selftest {
                button { class:"rail-item settings-trigger", title: tr("邮箱账号、AI 与语言设置", "Mail accounts, AI and language settings"), onclick:move |_| on_settings.call(()),
                    aria_label: tr("设置", "Settings"),
                    Glyph { icon: Icon::Settings } span { {tr("设置", "Settings")} } }
            }
        }
    }
}

/// 某封原信的回信面板展开还是收起。
#[derive(Clone, PartialEq)]
struct ReplyPanel {
    key: MessageKey,
    open: bool,
    /// 刚在另一封邮件上点了“回复”：界面重建后把光标放进写信框。
    focus: bool,
}

/// 切换前先保存写信框，然后打开的目标。
#[derive(Clone, Copy)]
enum Navigate {
    Conversation {
        keyboard: bool,
    },
    Message,
    Found {
        keyboard: bool,
    },
    /// 回复另一封邮件：它成为当前邮件，并展开回信面板。
    Reply,
}

#[component]
fn MailboxView(
    active: usize,
    saved: Option<LocalDraft>,
    load_error: Option<String>,
    cli_draft: Option<String>,
    conversations: Arc<Vec<conversation::Conversation>>,
    emails: Arc<Vec<Email>>,
    keys: Arc<Vec<MessageKey>>,
    active_id: String,
    source: Source,
    me: Vec<String>,
    origins: Vec<Mark>,
    on_message: EventHandler<usize>,
    on_reply: EventHandler<usize>,
    mut reply_open: Signal<Option<ReplyPanel>>,
    mut parked: Signal<Vec<newmsg::Compose>>,
    unread: Vec<bool>,
    drafts: Vec<bool>,
    read_error: String,
    on_read: EventHandler<(usize, bool)>,
    read_busy: bool,
    /// 每封邮件是否加了旗标，与 `emails` 一一对应。
    flagged: Vec<bool>,
    /// 给一组邮件加上（`true`）或去掉（`false`）旗标。
    on_flag: EventHandler<(Vec<usize>, bool)>,
    /// 旗标筛选是否打开：联系人列表和邮件列表只显示加了旗标的邮件。
    flag_filter: bool,
    /// 打开或关掉旗标筛选；调用前先保存写信框。
    on_flag_filter: EventHandler<()>,
    /// 有未读邮件的文件夹，在文件夹图标上画小点。
    folder_unread: Vec<mail_store::SpecialFolder>,
    selected: usize,
    contact_scroll_top: Signal<f64>,
    timeline_place: Signal<inbox::TimelinePlace>,
    mut list_focus: Signal<bool>,
    plain_view: Signal<std::collections::HashSet<MessageKey>>,
    on_select: EventHandler<usize>,
    syncing: bool,
    sync_status: Option<String>,
    on_dismiss_status: EventHandler<()>,
    on_sync: EventHandler<LoginMode>,
    background_tick: u64,
    managed: bool,
    dialog: Signal<Option<OpenSettings>>,
    mut search_query: Signal<String>,
    search_outcome: Option<search::Outcome>,
    focus: Option<MessageKey>,
    on_found: EventHandler<usize>,
    mut compose: Signal<Option<newmsg::Compose>>,
    new_busy: Signal<bool>,
    mut incoming: Signal<Option<mail_store::compose::NewDraft>>,
    sources: Vec<Source>,
    source_index: usize,
    server_status: Option<(String, String)>,
    on_search_server: EventHandler<String>,
    filed_items: Vec<folders::Item>,
    mut folder_view: Signal<Option<mail_store::SpecialFolder>>,
    mut folder_pick: Signal<Option<MessageKey>>,
    folder_status: Option<String>,
    picked: Option<folders::Item>,
    picked_origin: Option<Mark>,
    can_restore: bool,
    source_labels: Vec<Mark>,
    /// 与 `sources` 一一对应：是否显示在邮件列表中。
    view_shown: Vec<bool>,
    /// 各邮箱的未读数量。
    unread_counts: Vec<usize>,
    /// 切换显示的邮箱；调用前先保存写信框。
    on_view: EventHandler<Vec<bool>>,
    mut view_menu: Signal<bool>,
    on_restore: EventHandler<MessageKey>,
    mut calendar_open: Signal<bool>,
    calendar_revision: u64,
    calendar_state: calendar::CalendarState,
) -> Element {
    let args = ARGS.get().expect("args");
    let session = use_signal(|| source);
    let all_sources = use_signal(|| sources);
    let mut search_input = use_signal(|| 0u64);
    let mut search_target = use_signal(|| None::<std::rc::Rc<MountedData>>);
    let mut shortcut_root = use_signal(|| None::<std::rc::Rc<MountedData>>);
    let focus_index = focus
        .as_ref()
        .and_then(|key| keys.iter().position(|k| k == key));
    let me = use_signal(|| me);
    let conv = conversations[selected.min(conversations.len() - 1)].clone();
    let active_email = emails[active].clone();
    let ai_email = active_email.clone();
    let defaults = active_email.reply_all_recipients(&me.peek());
    let default_to = use_hook(|| format_list(&defaults.to));
    let default_cc = use_hook(|| format_list(&defaults.cc));
    let mut sender = use_signal(|| saved.as_ref().and_then(|d| d.sender.clone()));
    let mut to = use_signal(|| {
        saved
            .as_ref()
            .map_or_else(|| default_to.clone(), |d| d.to.clone())
    });
    let mut cc = use_signal(|| {
        saved
            .as_ref()
            .map_or_else(|| default_cc.clone(), |d| d.cc.clone())
    });
    let mut recipients_revision = use_signal(|| 0u64);
    let signature = use_signal(|| mail_html::signature_html(&session.peek().signature));
    let mut content = use_signal(|| {
        saved
            .as_ref()
            .map(|d| mail_html::clean_composer_html(&d.html))
            .unwrap_or_else(|| {
                let body = cli_draft
                    .as_deref()
                    .map(mail_html::text_to_html)
                    .unwrap_or_default();
                mail_html::signed_body(&body, &signature.peek())
            })
    });
    let sending = use_signal(|| false);
    let mut previous = use_signal(|| saved.clone());
    let mut save_error = use_signal(|| load_error.clone());
    let parent = use_hook(|| active_id.clone());
    let draft_unreadable = load_error.is_some();
    let persist = use_callback(move |draft: LocalDraft| {
        // 同步也在写草稿库。同步中写信框是锁定的，没有新输入；同步中切换过来时，
        // 载入的草稿不在这里回写，同步结束后会重新载入。
        if syncing {
            return true;
        }
        let config = session.peek();
        let Some(dir) = config.directory.as_deref() else {
            return true;
        };
        let changed = draft.sender.is_some()
            || draft.to != default_to
            || draft.cc != default_cc
            || !mail_html::empty_signed_body(&draft.html, &signature.peek());
        if load_error.is_some() {
            return !changed;
        }
        let next = changed.then_some(draft);
        if previous.peek().as_ref() == next.as_ref() {
            return true;
        }
        match drafts::save(dir, &parent, previous.peek().as_ref(), next.as_ref()) {
            Ok(()) => (),
            Err(e) => {
                save_error.set(Some(e.to_string()));
                return false;
            }
        }
        previous.set(next);
        save_error.set(None);
        true
    });
    use_effect(move || {
        persist.call(LocalDraft {
            sender: sender(),
            to: to(),
            cc: cc(),
            html: content(),
        });
    });
    let mut copies = use_signal(|| {
        session
            .peek()
            .directory
            .as_deref()
            .map(|dir| drafts::copies(dir, &active_id))
            .transpose()
    });
    // 回信面板是否展开：默认收起，只浏览；点了“回复”、这封有未发的回信（含本地副本）
    // 或读取草稿出错时展开。
    let current = keys[active].clone();
    let mut replying = use_signal(|| {
        let has_copies = matches!(&*copies.peek(), Ok(Some(items)) if !items.is_empty())
            || copies.peek().is_err();
        match reply_open.peek().as_ref() {
            _ if args.selftest => true,
            Some(panel) if panel.key == current => panel.open,
            _ => saved.is_some() || cli_draft.is_some() || draft_unreadable || has_copies,
        }
    });
    // 每次点“回复”加一；回信面板显示出来之后（effect 在界面更新后运行）再把光标放进写信框。
    // 在另一封邮件上点了“回复”时，界面按新原信重建，重建后同样聚焦。
    let mut focus_request = use_signal(|| {
        let requested = reply_open
            .peek()
            .as_ref()
            .is_some_and(|p| p.focus && p.open && p.key == current);
        u32::from(requested)
    });
    let mut editor_target = use_signal(|| None::<std::rc::Rc<MountedData>>);
    let mut editor_focused = use_signal(|| false);
    use_effect(move || {
        if focus_request() > 0 {
            if platform::WEBVIEW {
                focus_editor();
            } else if let Some(target) = editor_target.read().clone() {
                spawn(async move {
                    let _ = target.set_focus(true).await;
                });
            }
        }
    });
    use_effect(move || {
        if reply_open.peek().as_ref().is_some_and(|p| p.focus)
            && let Some(p) = reply_open.write().as_mut()
        {
            p.focus = false;
        }
    });
    let show_reply = use_callback({
        let current = current.clone();
        move |open: bool| {
            replying.set(open);
            reply_open.set(Some(ReplyPanel {
                key: current.clone(),
                open,
                focus: false,
            }));
            if open {
                focus_request += 1;
            }
        }
    });
    // 回到转发的原信时，重新打开离开时收起的转发。
    use_effect({
        let current = current.clone();
        move || {
            if compose.peek().is_some() {
                return;
            }
            let at = parked.peek().iter().position(|c| {
                c.source == current.source
                    && c.draft.forward.as_deref() == Some(current.id.as_str())
            });
            let Some(at) = at else { return };
            let mut state = parked.write().remove(at);
            match state.refresh(&all_sources.peek()) {
                Ok(true) => compose.set(Some(state)),
                Ok(false) => {}
                Err(e) => save_error.set(Some(e)),
            }
        }
    });
    let ai_busy = use_signal(|| false);
    let flush = use_callback(move |draft: LocalDraft| {
        sender.set(draft.sender.clone());
        to.set(draft.to.clone());
        cc.set(draft.cc.clone());
        content.set(draft.html.clone());
        persist.call(draft)
    });
    let current_draft = move || {
        composer::flush();
        LocalDraft {
            sender: sender.peek().clone(),
            to: to.peek().clone(),
            cc: cc.peek().clone(),
            html: content.peek().clone(),
        }
    };
    // 先保存右栏（回信或新邮件）中尚未送达 Rust 的文字。`only_idle` 时光标在输入控件中则不保存。
    let save_editors = move |only_idle: bool| async move {
        if !platform::WEBVIEW
            && only_idle
            && *editor_focused.peek()
            && (*replying.peek() || compose.peek().is_some())
        {
            return false;
        }
        if compose.peek().is_some() {
            let sources = all_sources.peek().clone();
            match newmsg::save_open(compose, &sources, only_idle).await {
                Ok(saved) => saved,
                Err(e) => {
                    save_error.set(Some(e));
                    false
                }
            }
        } else if !platform::WEBVIEW {
            persist.call(current_draft())
        } else {
            let draft = if only_idle {
                reply::idle_draft().await
            } else {
                reply::read_draft().await
            };
            draft.is_some_and(|d| flush.call(d))
        }
    };
    // 打开设置窗口。更改邮箱账号会重新载入邮箱，所以先保存写信框；同步、发送或分析中不保存，也不允许更改账号。
    let open_settings = move |tab: Option<SettingsTab>| {
        if syncing || sending() || ai_busy() || new_busy() {
            settings_window::open(dialog, tab, false);
            return;
        }
        spawn(async move {
            let saved = save_editors(false).await;
            settings_window::open(dialog, tab, saved);
        });
    };
    // 新邮件默认从当前邮箱发出；当前邮箱没有账号时用第一个有账号的邮箱。转发从收到原信的邮箱发出。
    let mut open_new = move |draft: mail_store::compose::NewDraft, from: Option<usize>| {
        let sources = all_sources.peek();
        let sender = if let Some(source) = from {
            source
        } else if sources
            .get(source_index)
            .is_some_and(|s| s.account.is_some())
        {
            source_index
        } else {
            sources
                .iter()
                .position(|s| s.account.is_some())
                .unwrap_or(source_index)
        };
        let mut state = newmsg::Compose::new(sender, draft, &sources[sender].signature);
        drop(sources);
        if let Err(e) = state.store(&all_sources.peek()) {
            save_error.set(Some(e));
        }
        compose.set(Some(state));
        calendar_open.set(false);
    };
    use_effect(move || {
        if incoming.read().is_none() {
            return;
        }
        let Some(draft) = incoming.write().take() else {
            return;
        };
        spawn(async move {
            if save_editors(false).await {
                open_new(draft, None);
            } else {
                save_error.set(Some(
                    tr(
                        "保存当前草稿失败，未能打开邮件链接",
                        "Could not save the current draft, so the email link was not opened",
                    )
                    .into(),
                ));
            }
        });
    });
    // 先保存 DOM 中尚未送达 Rust 的文字，成功后才切换原信或对话。
    // 同步中写信框已在同步前保存并锁定，不用再保存，直接切换：同步不锁住联系人列表和阅读区。
    let navigate = use_callback(move |(i, target): (usize, Navigate)| {
        if sending() || ai_busy() || new_busy() {
            return;
        }
        let mut go = move || {
            // 写到一半的转发随邮件收起（草稿已保存），回到原信时再打开。
            if compose
                .peek()
                .as_ref()
                .is_some_and(|c| c.draft.forward.is_some())
                && let Some(state) = compose.write().take()
            {
                parked.write().push(state);
            }
            match target {
                Navigate::Conversation { keyboard } => {
                    on_select.call(i);
                    if keyboard {
                        list_focus.set(true);
                    }
                }
                Navigate::Message => on_message.call(i),
                Navigate::Found { keyboard } => {
                    on_found.call(i);
                    if keyboard {
                        list_focus.set(true);
                    }
                }
                Navigate::Reply => on_reply.call(i),
            }
        };
        if syncing {
            go();
            return;
        }
        spawn(async move {
            if save_editors(false).await {
                go();
            }
        });
    });
    // 回复一封邮件：是当前邮件就展开回信面板，否则先切换过去再展开。
    let open_reply = use_callback(move |i: usize| {
        if i == active {
            // 新邮件或转发占着右栏时，先保存并收起它，再展开回信。
            if compose.peek().is_none() {
                show_reply.call(true);
            } else if !(sending() || syncing || ai_busy() || new_busy()) {
                spawn(async move {
                    // 没有邮箱目录时新邮件只在内存中，收起就丢了：留着它，由用户先关闭。
                    let unsaved = compose.peek().as_ref().is_some_and(|c| {
                        c.draft.forward.is_none()
                            && all_sources
                                .peek()
                                .get(c.source)
                                .is_none_or(|s| s.directory.is_none())
                    });
                    if save_editors(false).await && !unsaved {
                        if let Some(state) = compose.write().take()
                            && state.draft.forward.is_some()
                        {
                            parked.write().push(state);
                        }
                        show_reply.call(true);
                    }
                });
            }
        } else {
            navigate.call((i, Navigate::Reply));
        }
    });
    // 把一封邮件译成界面语言。
    let translate = use_callback({
        let keys = keys.clone();
        let emails = emails.clone();
        move |i: usize| {
            if let (Some(key), Some(email)) = (keys.get(i), emails.get(i)) {
                translate::start(
                    key.clone(),
                    &email.html,
                    AiSettings {
                        conn: ai_settings::CURRENT(),
                        ..args.ai.clone()
                    },
                );
            }
        }
    });
    // AI 分析一封邮件：结果显示在它下面，所以先让它成为当前邮件。
    let analyze = use_callback({
        let keys = keys.clone();
        let emails = emails.clone();
        move |i: usize| {
            if let (Some(key), Some(email)) = (keys.get(i), emails.get(i)) {
                ai_panel::start_analysis(
                    key.clone(),
                    email.clone(),
                    AiSettings {
                        conn: ai_settings::CURRENT(),
                        ..args.ai.clone()
                    },
                );
            }
            if i != active {
                navigate.call((i, Navigate::Message));
            }
        }
    });
    // 运行“生成日程”或自定义操作：结果显示在这封邮件下面，所以先让它成为当前邮件。
    let run_action = use_callback({
        let keys = keys.clone();
        let emails = emails.clone();
        move |(i, action): (usize, actions::MessageAction)| {
            if let (Some(key), Some(email)) = (keys.get(i), emails.get(i)) {
                actions::start(
                    key.clone(),
                    email.clone(),
                    action,
                    AiSettings {
                        conn: ai_settings::CURRENT(),
                        ..args.ai.clone()
                    },
                );
            }
            if i != active {
                navigate.call((i, Navigate::Message));
            }
        }
    });
    let mut last_tick = use_signal(|| background_tick);
    use_effect(use_reactive!(|(background_tick, syncing)| {
        if *last_tick.peek() == background_tick {
            return;
        }
        last_tick.set(background_tick);
        if syncing
            || *sending.peek()
            || *ai_busy.peek()
            || dialog.peek().is_some()
            || *new_busy.peek()
        {
            return;
        }
        spawn(async move {
            if save_editors(true).await
                && !*sending.peek()
                && !*ai_busy.peek()
                && !dialog.peek().is_some()
                && !*new_busy.peek()
            {
                on_sync.call(LoginMode::SavedOnly);
            }
        });
    }));
    let can_sync = session.peek().account.is_some() && session.peek().directory.is_some();
    // 阅读区显示文件夹区的邮件（从文件夹或搜索结果中的归档邮件打开）。
    let folder_mode = !args.selftest && (picked.is_some() || folder_view().is_some());
    // 作为动态子节点插入，换一封新邮件时按 key 重建面板和编辑器。
    let new_panel = compose
        .read()
        .as_ref()
        .map(|c| format!("{}:{}", c.id, c.version))
        .map(|id| {
            rsx! {
                newmsg::NewMessage {
                    key: "{id}", compose, sources: all_sources.peek().clone(),
                    my_name: args.ai.my_name.clone(), managed, syncing, busy: new_busy,
                    on_sent: move |_| on_sync.call(LoginMode::Interactive),
                }
            }
        });
    let new_open = new_panel.is_some();
    let next_view = use_callback(move |next: Vec<bool>| {
        if sending() || ai_busy() || new_busy() {
            return;
        }
        // 同步中写信框已保存并锁定，直接切换。
        if syncing {
            on_view.call(next);
            return;
        }
        spawn(async move {
            if save_editors(false).await {
                on_view.call(next);
            } else {
                save_error.set(Some(
                    tr(
                        "保存当前草稿失败，未切换邮箱",
                        "Could not save the current draft, so the mailbox view was not changed",
                    )
                    .into(),
                ));
            }
        });
    });
    let compose_new = use_callback(move |()| {
        if args.selftest
            || syncing
            || sending()
            || ai_busy()
            || new_busy()
            || compose.peek().is_some()
        {
            return;
        }
        spawn(async move {
            if save_editors(false).await {
                open_new(Default::default(), None);
            } else {
                save_error.set(Some(
                    tr(
                        "保存当前回信失败，请重试",
                        "Could not save the current reply. Please try again",
                    )
                    .into(),
                ));
            }
        });
    });
    let forward = use_callback({
        let emails = emails.clone();
        let keys = keys.clone();
        move |i: usize| {
            if sending() || syncing || ai_busy() || new_busy() {
                return;
            }
            let draft = newmsg::forward_draft(&emails[i], &keys[i].id);
            let source = keys[i].source;
            spawn(async move {
                if save_editors(false).await {
                    open_new(draft, Some(source));
                } else {
                    save_error.set(Some(
                        tr(
                            "保存当前草稿失败，未能打开转发",
                            "Could not save the current draft, so forwarding was not opened",
                        )
                        .into(),
                    ));
                }
            });
        }
    });
    let search_step = use_callback({
        let hits: Vec<_> = search_outcome
            .as_ref()
            .into_iter()
            .flat_map(|outcome| &outcome.found)
            .filter_map(|hit| {
                search::Hit::resolve(&hit.key, &keys, &filed_items)
                    .map(|target| (hit.key.clone(), target))
            })
            .collect();
        let focus = focus.clone();
        move |next: bool| {
            let selected = folder_pick.peek().clone().or_else(|| focus.clone());
            let selected = hits
                .iter()
                .position(|(key, _)| Some(key) == selected.as_ref());
            if let Some(at) = shortcuts::adjacent(selected, hits.len(), next) {
                match &hits[at] {
                    (_, search::Hit::Mail(index)) => {
                        navigate.call((*index, Navigate::Found { keyboard: true }))
                    }
                    (key, search::Hit::Filed(_)) if !ai_busy() => {
                        folder_pick.set(Some(key.clone()));
                        list_focus.set(true);
                    }
                    _ => {}
                }
            }
        }
    });
    // 文件夹列表中的 J / K：选中相邻的一封，焦点跟过去。
    let folder_step = use_callback({
        let filed_items = filed_items.clone();
        move |next: bool| {
            let Some(folder) = *folder_view.peek() else {
                return;
            };
            if ai_busy() {
                return;
            }
            let key = shortcuts::adjacent_filed(
                filed_items.iter(),
                folder,
                folder_pick.peek().as_ref(),
                next,
            );
            if let Some(key) = key {
                folder_pick.set(Some(key));
                list_focus.set(true);
            }
        }
    });
    let mailbox_count = source_labels.len();
    let conversation_count = conversations.len();
    let account_label = session
        .peek()
        .account
        .as_ref()
        .map(|a| a.address().to_owned());
    rsx! {
        style { {STYLE} }
        div { class: "app",
            onmounted: move |event| shortcut_root.set(Some(event.data())),
            shortcuts::RowFocus { root: shortcut_root, request: list_focus }
            shortcuts::MailBindings {
                root: shortcut_root,
                on_action: move |action| {
                    use shortcuts::MailAction;
                    if calendar_open() || dialog.peek().is_some() { return; }
                    match action {
                        MailAction::Search => if let Some(target) = search_target.peek().clone() {
                            spawn(async move { let _ = target.set_focus(true).await; });
                        },
                        MailAction::Compose => compose_new.call(()),
                        MailAction::Reply if !folder_mode && !sending() && !syncing && !ai_busy() => open_reply.call(active),
                        MailAction::Forward if !folder_mode => forward.call(active),
                        MailAction::Previous | MailAction::Next => {
                            let next = matches!(action, MailAction::Next);
                            if !search_query.peek().trim().is_empty() && folder_view.peek().is_none() {
                                search_step.call(next);
                            } else if folder_view.peek().is_some() {
                                folder_step.call(next);
                            } else if !folder_mode
                                && let Some(at) = shortcuts::adjacent(Some(selected), conversation_count, next)
                            {
                                navigate.call((at, Navigate::Conversation { keyboard: true }));
                            }
                        }
                        MailAction::Mailbox(index) if mailbox_count > 1 && index <= mailbox_count => {
                            view_menu.set(false);
                            next_view.call(if index == 0 { vec![true; mailbox_count] } else { account_view::only(mailbox_count, index - 1) });
                        }
                        _ => {}
                    }
                }
            }
            MailRail { calendar_open,
                selftest: args.selftest,
                on_settings: move |_| open_settings(None),
            }
            if calendar_open() {
                calendar::CalendarView { sources: all_sources.peek().clone(), labels: source_labels.clone(), shown: view_shown.clone(), revision: calendar_revision, managed, state: calendar_state, syncing }
            }
            div { class: "conv-col", hidden: calendar_open(),
                if can_sync || !args.selftest {
                    SyncBar {
                        account: account_label.clone(),
                        marks: source_labels.clone(), shown: view_shown.clone(), unread: unread_counts.clone(), view_menu,
                        view_disabled: sending() || ai_busy() || new_busy(),
                        on_view: next_view,
                        syncing,
                        can_sync,
                        sync_disabled: syncing || sending() || ai_busy() || new_busy(),
                        on_sync: move |_| {
                            spawn(async move {
                                if save_editors(false).await {
                                    on_sync.call(LoginMode::Interactive);
                                } else {
                                    save_error.set(Some(tr("读取写信框失败，请重试同步", "Could not read the editor. Please try syncing again").into()));
                                }
                            });
                        },
                        show_compose: !args.selftest,
                        compose_disabled: syncing || sending() || ai_busy() || new_busy() || compose.read().is_some(),
                        on_compose: compose_new,
                    }
                }
                if !read_error.is_empty() { p {class:"send-status error", "{read_error}"} }
                div { class: "search-bar",
                    Glyph { icon: Icon::Search }
                    input {
                        key: "{search_input}", id: "ld-search", r#type: "search",
                        placeholder: tr("搜索邮件  /", "Search mail  /"), aria_label: tr("搜索本机邮件", "Search mail on this computer"),
                        onmounted: move |event| search_target.set(Some(event.data())),
                        oninput: move |e| { folder_view.set(None); search_query.set(e.value()) },
                        onkeydown: move |e| if e.key() == Key::Named(NamedKey::Escape) { search_query.set(String::new()); search_input += 1; },
                        ..platform::initial_field(&search_query.peek()),
                    }
                    if !search_query().is_empty() {
                        button { class: "ghost small", onclick: move |_| { search_query.set(String::new()); search_input += 1; }, {tr("清除", "Clear")} }
                    }
                }
                inbox::FlagFilter { on: flag_filter, disabled: sending() || ai_busy() || new_busy(),
                    on_toggle: move |_| {
                        spawn(async move {
                            if save_editors(false).await {
                                on_flag_filter.call(());
                            } else {
                                save_error.set(Some(tr("保存当前草稿失败，未切换旗标筛选", "Could not save the current draft, so the flag filter was not changed").into()));
                            }
                        });
                    },
                }
                if let Some(folder) = folder_view() {
                    folders::FolderList {
                        folder, items: filed_items.clone(), picked: folder_pick(), origins: source_labels.clone(), me: me.peek().clone(),
                        on_pick: move |k| { if !ai_busy() { folder_pick.set(Some(k)); } },
                        on_close: move |_| { folder_view.set(None); folder_pick.set(None); },
                    }
                } else if search_query().trim().is_empty() {
                    ConversationList {
                        scroll_top: contact_scroll_top,
                        unread:unread.clone(),
                        flagged: flagged.clone(), on_flag, flag_busy: read_busy || syncing,
                        drafts: drafts.clone(),
                        conversations: conversations.clone(),
                        emails: emails.clone(),
                        keys: keys.clone(),
                        marks: source_labels.clone(),
                        me: me.peek().clone(),
                        selected,
                        on_select: move |i: usize| { if i != selected || folder_pick.peek().is_some() { navigate.call((i, Navigate::Conversation { keyboard: false })); } },
                    }
                } else {
                    search::Results {
                        outcome: search_outcome, emails: emails.clone(), keys: keys.clone(),
                        origins: origins.clone(), me: me.peek().clone(), focus: focus.clone(),
                        filed: filed_items.clone(), picked: folder_pick(), source_labels: source_labels.clone(),
                        on_open_filed: move |k| { if !ai_busy() { folder_pick.set(Some(k)); } },
                        on_open: move |i| navigate.call((i, Navigate::Found { keyboard: false })),
                        can_search_server: all_sources.peek().iter().any(|s| s.account.is_some() && s.directory.is_some()),
                        busy: syncing || sending() || ai_busy() || new_busy(),
                        server_status,
                        on_search_server: move |_| {
                            spawn(async move {
                                if save_editors(false).await {
                                    on_search_server.call(search_query.peek().clone());
                                } else {
                                    save_error.set(Some(tr("保存当前草稿失败，未在服务器上搜索", "Could not save the current draft, so the server was not searched").into()));
                                }
                            });
                        },
                    }
                }
                SyncStatus { status: sync_status.clone(), syncing, on_dismiss: on_dismiss_status }
                if !args.selftest {
                    folders::FolderNav { items: filed_items.clone(), active: folder_view(),
                        inbox_unread: unread.iter().any(|&u| u), unread: folder_unread.clone(),
                        disabled: sending() || ai_busy() || new_busy(),
                        on_open: move |folder| { folder_view.set(folder); folder_pick.set(None); } }
                }
            }
            if folder_mode {
                section { class: if new_panel.is_some() { "reader" } else { "reader folder-reader" }, hidden: calendar_open(),
                    folders::FolderReader { item: picked.clone(), origin: picked_origin.clone(), can_restore,
                        dir: picked.as_ref().and_then(|p| all_sources.peek().get(p.key.source).and_then(|s| s.directory.clone())),
                        busy: syncing || sending() || ai_busy() || new_busy(), status: folder_status.clone(),
                        on_restore: move |k| {
                            spawn(async move {
                                if save_editors(false).await {
                                    on_restore.call(k);
                                } else {
                                    save_error.set(Some(tr("保存当前草稿失败，未移回收件箱", "Could not save the current draft, so nothing was moved back to the inbox").into()));
                                }
                            });
                        },
                    }
                }
            }
            // 同步中阅读区照常可读、可滚动；回复、转发和标记已读按钮另行停用。
            section { class: if !new_open && !replying() { "reader wide" } else { "reader" }, hidden: folder_mode || calendar_open(),
                Timeline {
                    no_ai: args.selftest,
                    // AI 分析显示在当前邮件下面：先选答案，生成草稿时才展开回信面板，草稿写进写信框。
                    // AI 生成的草稿会写进写信框，同步中锁定。
                    assistant: (!args.selftest).then(|| rsx! {
                        div { inert: syncing.then_some(""), style: "display:contents",
                        AiPanel {
                            key: "{ai_settings::CURRENT.read().id}",
                            message: current.clone(),
                            email: ai_email.clone(),
                            received: !inbox::is_me(&ai_email.from, &me.peek()),
                            on_reply: move |_| open_reply.call(active),
                            on_translate: move |_| translate.call(active),
                            settings: AiSettings { conn: ai_settings::CURRENT(), ..args.ai.clone() }, busy:ai_busy,
                            on_settings: move |_| open_settings(Some(SettingsTab::Ai)),
                            content,
                            account: session.peek().account.clone(),
                            mailbox_dir: session.peek().directory.clone(),
                            managed,
                            calendars: calendar::writable(&all_sources.peek()),
                            labels: source_labels.clone(),
                        }
                        actions::ActionResults {
                            message: current.clone(),
                            email: ai_email.clone(),
                            settings: AiSettings { conn: ai_settings::CURRENT(), ..args.ai.clone() },
                            account: session.peek().account.clone(),
                            mailbox_dir: session.peek().directory.clone(),
                            managed,
                            calendars: calendar::writable(&all_sources.peek()),
                            labels: source_labels.clone(),
                        }
                        }
                    }),
                    on_translate: move |i: usize| translate.call(i),
                    on_analyze: move |i: usize| analyze.call(i),
                    on_action: move |(i, action)| run_action.call((i, action)),
                    unread:unread.clone(), on_read, read_busy, can_mark_read:can_sync,
                    flagged: flagged.clone(), on_flag: move |(i, flag): (usize, bool)| on_flag.call((vec![i], flag)),
                    conversation: conv.clone(),
                    emails: emails.clone(),
                    keys: keys.clone(),
                    place: timeline_place,
                    plain: plain_view,
                    me: me.peek().clone(),
                    dirs: all_sources.peek().iter().map(|s| s.directory.clone()).collect(),
                    active, focus: focus_index, origins:origins.clone(), on_message:move |i|navigate.call((i,Navigate::Message)),
                    replying: replying() && !new_open,
                    on_reply: move |i: usize| open_reply.call(i),
                    on_forward: move |i| forward.call(i),
                    disabled:sending() || syncing || ai_busy(),
                }
                if args.selftest {
                    // 只在自检时出现：不经清洗、只靠 CSP + sandbox 的第二道防线。
                    iframe {
                        id: "ld-raw-frame",
                        class: "email-frame raw",
                        "sandbox": "",
                        srcdoc: mail_html::wrap_email_document(&active_email.html, false),
                    }
                    // 对照组：允许脚本的 iframe 必须能发出消息，证明检测本身有效。
                    iframe {
                        id: "ld-control-frame",
                        class: "email-frame raw",
                        "sandbox": "allow-scripts",
                        srcdoc: "<script>parent.postMessage('control-ran','*')</script>",
                    }
                }
            }
            if let Some(panel) = new_panel {
                section { class: "compose", inert: syncing.then_some(""), aria_label: tr("新邮件", "New message"), hidden: calendar_open(),
                    onfocusin: move |_| editor_focused.set(true),
                    onfocusout: move |_| editor_focused.set(false),
                    {panel}
                }
            } else {
            // 只浏览时、查看文件夹区时隐藏回信面板，但保留编辑器及其草稿。
            section { class: "compose", inert: syncing.then_some(""), hidden: folder_mode || calendar_open() || !replying(),
                onfocusin: move |_| editor_focused.set(true),
                onfocusout: move |_| editor_focused.set(false),
                div { class: "new-head",
                    h2 { {t!("回复 {}", "Reply to {}", active_email.from.display_name())} }
                    button { class: "ghost small", disabled: sending(),
                        title: tr("收起回信面板，写好的内容会保留", "Hide the reply panel. What you have written is kept"),
                        onclick: move |_| show_reply.call(false),
                        {tr("收起", "Hide")} }
                }
                if let Some(mark) = origins.get(active) { div {class:"meta msg-origin", span { {tr("发件邮箱", "From")} } account_view::AccountTag { mark: mark.clone(), full: true } } }
                if let Some(err) = save_error.read().as_ref() {
                    div { class: "send-status error", {t!("本地草稿保存失败：{err}", "Could not save the local draft: {err}")} }
                }
                if let Err(e) = &*copies.read() { div { class:"send-status error", {t!("读取本地副本失败：{e}", "Could not read local copies: {e}")} } }
                if let Ok(Some(items)) = &*copies.read() {
                    for (id, copy) in items.clone() {
                        details { key: "{id}",
                            summary { {tr("本地草稿副本", "Local draft copy")} }
                            if let Some(address) = &copy.sender { div { {t!("发件地址 {address}", "From {address}")} } }
                            div { {t!("收件人 {}", "To {}", copy.to)} }
                            div { {t!("抄送 {}", "Cc {}", copy.cc)} }
                            pre { "{mail_html::html_to_text(&copy.html)}" }
                            button { class:"ghost small", disabled: sending() || syncing, onclick: {
                                let parent = active_id.clone();
                                move |_| {
                                    let config=session.peek();
                                    let Some(dir) = config.directory.as_deref() else {return};
                                    let parent = parent.clone();
                                    let dir=dir.to_path_buf();
                                    spawn(async move {
                                        let live = if platform::WEBVIEW {
                                            let Some(live) = reply::read_draft().await else { return };
                                            live
                                        } else {
                                            current_draft()
                                        };
                                        if !persist.call(live) {return}
                                        let restored = drafts::restore_copy(&dir,&parent,id,previous.peek().as_ref());
                                        match restored {
                                            Ok(chosen) => {
                                                let clean = mail_html::clean_composer_html(&chosen.html);
                                                write_editor_html(&clean);
                                                previous.set(Some(chosen.clone()));
                                                sender.set(chosen.sender);
                                                to.set(chosen.to);
                                                cc.set(chosen.cc);
                                                recipients_revision += 1;
                                                content.set(clean);
                                                copies.set(drafts::copies(&dir,&parent).map(Some));
                                            }
                                            Err(e)=>save_error.set(Some(e.to_string())),
                                        }
                                    });
                                }
                            }, {tr("使用这份副本", "Use this copy")} }
                        }
                    }
                }
                ReplyBar {
                    email: active_email.clone(),
                    original_id: active_id.clone(),
                    me: me.peek().clone(),
                    my_name: args.ai.my_name.clone(),
                    account: session.peek().account.clone(), mailbox_dir:session.peek().directory.clone(), managed,
                    content, sender, to, cc, recipients_revision: recipients_revision(), busy: sending, syncing,
                    on_sent: move |(sent, remote): (LocalDraft, Option<drafts::RemoteDraft>)| {
                        if sender() != sent.sender || content() != sent.html || to() != sent.to || cc() != sent.cc {
                            on_sync.call(LoginMode::Interactive);
                            return;
                        }
                        // 已发送：清空写信框，同步后回信出现在时间线里。
                        if let Some(dir) = session.peek().directory.as_deref() {
                            let result = drafts::sent(dir,&active_id,previous.peek().as_ref(),remote.as_ref());
                            if let Err(e) = result {
                                save_error.set(Some(e.to_string()));
                                return;
                            }
                            previous.set(None);
                        }
                        let blank = mail_html::signed_body("", &signature.peek());
                        write_editor_html(&blank);
                        content.set(blank.clone());
                        let defaults = active_email.reply_all_recipients(&me.peek());
                        to.set(format_list(&defaults.to));
                        cc.set(format_list(&defaults.cc));
                        recipients_revision += 1;
                        sender.set(None);
                        persist.call(LocalDraft { sender: None, to: to(), cc: cc(), html: blank });
                        // 回信已发出，回到浏览。
                        replying.set(false);
                        reply_open.set(Some(ReplyPanel { key: current.clone(), open: false, focus: false }));
                        on_sync.call(LoginMode::Interactive);
                    },
                    div { inert: sending().then_some(""), style: "display:contents",
                        Composer { content, disabled: sending() || syncing, on_mount: move |target| editor_target.set(Some(target)) }
                    }
                }
            }
            }
        }
    }
}
