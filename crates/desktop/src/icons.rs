//! 界面图标：线条风格的内联 SVG，颜色跟随文字（currentColor）。
//! 图标只作装饰（aria-hidden），按钮的可访问名称仍由旁边的文字给出。

use dioxus::prelude::*;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Icon {
    Compose,
    Mail,
    Calendar,
    Account,
    /// 收件箱。
    Inbox,
    Archive,
    Spam,
    Trash,
    Search,
    Sync,
    Forward,
    Reply,
    Sparkle,
    Settings,
    Link,
    BulletList,
    NumberedList,
    ClearFormat,
    Send,
    /// 自己发出的邮件。
    Outgoing,
    /// 收到的邮件。
    Incoming,
    Plus,
    Back,
    /// 应用专用密码、API 密钥。
    Key,
    /// 本机运行（Ollama 等）。
    Computer,
    /// 命令行工具（Claude Code）。
    Terminal,
    /// 网络接口。
    Globe,
    /// 翻译来信。
    Translate,
    /// 关闭提示。
    Close,
    /// 邮件操作（设置）。
    Bolt,
    /// 键盘快捷键。
    Keyboard,
    /// 切换纯文本 / 原格式显示。
    PlainText,
    /// 附件（回形针）。
    Attachment,
    /// 下拉框、展开菜单的箭头。
    ChevronDown,
    /// 收起菜单的箭头。
    ChevronUp,
    /// 上一个（月）。只有 Native 界面自己画的月历用到。
    #[cfg_attr(feature = "webview", allow(dead_code))]
    ChevronLeft,
    /// 下一个（月）。
    #[cfg_attr(feature = "webview", allow(dead_code))]
    ChevronRight,
    /// 上移。
    ArrowUp,
    /// 下移。
    ArrowDown,
    /// 旗标（未加）。
    Flag,
    /// 已加的旗标（实心）。
    FlagFilled,
}

impl Icon {
    fn paths(self) -> &'static str {
        match self {
            Icon::Compose => r#"<path d="M4 20h4L19 9l-4-4L4 16z"/><path d="M13.5 6.5l4 4"/>"#,
            Icon::Mail => {
                r#"<rect x="3" y="5" width="18" height="14" rx="2.5"/><path d="M4 7l8 6 8-6"/>"#
            }
            Icon::Calendar => {
                r#"<rect x="3.5" y="5" width="17" height="15" rx="2.5"/><path d="M3.5 10h17M8 3v4M16 3v4"/>"#
            }
            Icon::Account => {
                r#"<circle cx="12" cy="8" r="4"/><path d="M4 20.5c.8-3.6 4-5.5 8-5.5s7.2 1.9 8 5.5"/>"#
            }
            Icon::Inbox => {
                r#"<path d="M3.5 13.5h4.5l1.5 2.5h5l1.5-2.5h4.5"/><path d="M6 5h12l2.5 8.5V18a2 2 0 0 1-2 2h-13a2 2 0 0 1-2-2v-4.5z"/>"#
            }
            Icon::Archive => {
                r#"<rect x="3" y="4" width="18" height="4.5" rx="1.5"/><path d="M5 8.5V18a2 2 0 0 0 2 2h10a2 2 0 0 0 2-2V8.5M10 12.5h4"/>"#
            }
            Icon::Spam => {
                r#"<path d="M12 3l8 3v5.5c0 4.8-3.3 8.3-8 9.5-4.7-1.2-8-4.7-8-9.5V6z"/><path d="M12 8v4.5M12 16v.01"/>"#
            }
            Icon::Trash => {
                r#"<path d="M4 7h16M9.5 7V4.5h5V7M6 7l1 12.5h10L18 7M10 11v5M14 11v5"/>"#
            }
            Icon::Search => r#"<circle cx="11" cy="11" r="6.5"/><path d="M20 20l-4.2-4.2"/>"#,
            Icon::Sync => {
                r#"<path d="M19.5 12a7.5 7.5 0 0 1-13.1 5M4.5 12a7.5 7.5 0 0 1 13.1-5"/><path d="M18 3.5V7h-3.5M6 20.5V17h3.5"/>"#
            }
            Icon::Forward => r#"<path d="M14 5l6 6-6 6"/><path d="M20 11H10a6 6 0 0 0-6 6v1.5"/>"#,
            Icon::Reply => r#"<path d="M10 5L4 11l6 6"/><path d="M4 11h10a6 6 0 0 1 6 6v1.5"/>"#,
            Icon::Bolt => r#"<path d="M13 3L5 13.5h6L10 21l8-10.5h-6z"/>"#,
            Icon::Sparkle => {
                r#"<path d="M12 3.5l1.9 5.1 5.1 1.9-5.1 1.9L12 17.5l-1.9-5.1L5 10.5l5.1-1.9z"/><path d="M18.5 16v4M16.5 18h4"/>"#
            }
            Icon::Settings => {
                r#"<path d="M4 6h9M17 6h3M4 12h3M11 12h9M4 18h11M19 18h1"/><circle cx="15" cy="6" r="2"/><circle cx="9" cy="12" r="2"/><circle cx="17" cy="18" r="2"/>"#
            }
            Icon::Link => {
                r#"<path d="M10 14a4 4 0 0 0 5.66 0l3-3a4 4 0 0 0-5.66-5.66l-1 1"/><path d="M14 10a4 4 0 0 0-5.66 0l-3 3a4 4 0 0 0 5.66 5.66l1-1"/>"#
            }
            Icon::BulletList => {
                r#"<path d="M9 6.5h11M9 12h11M9 17.5h11"/><circle cx="4.5" cy="6.5" r=".9"/><circle cx="4.5" cy="12" r=".9"/><circle cx="4.5" cy="17.5" r=".9"/>"#
            }
            Icon::NumberedList => {
                r#"<path d="M10 6.5h10M10 12h10M10 17.5h10M4 5l1.5-1v5M3.5 14.5c.3-.9 2.5-1 2.5.3 0 1-2.5 2-2.5 3.2H6"/>"#
            }
            Icon::ClearFormat => r#"<path d="M5 5h12M11 5L8 19M14 14l6 6M20 14l-6 6"/>"#,
            Icon::Send => {
                r#"<path d="M20.5 3.5L10 14"/><path d="M20.5 3.5l-6.5 17-4-6.5-6.5-4z"/>"#
            }
            Icon::Outgoing => r#"<path d="M7 17L17 7"/><path d="M9 7h8v8"/>"#,
            Icon::Incoming => r#"<path d="M17 7L7 17"/><path d="M15 17H7V9"/>"#,
            Icon::Plus => r#"<path d="M12 5v14M5 12h14"/>"#,
            Icon::Close => r#"<path d="M6 6l12 12M18 6L6 18"/>"#,
            Icon::Keyboard => {
                r#"<rect x="2.5" y="6" width="19" height="12" rx="2.5"/><path d="M6 10h.01M9.5 10h.01M13 10h.01M16.5 10h.01M6 14h.01M18 14h.01M9 14h6"/>"#
            }
            Icon::PlainText => r#"<path d="M5 6.5h14M5 11h14M5 15.5h9M5 20h6"/>"#,
            Icon::Attachment => {
                r#"<path d="M20 11.5l-7.8 7.8a5 5 0 0 1-7.1-7.1l8.5-8.5a3.3 3.3 0 0 1 4.7 4.7l-8.5 8.5a1.7 1.7 0 0 1-2.4-2.4l7.8-7.8"/>"#
            }
            Icon::Back => r#"<path d="M15 5l-7 7 7 7"/>"#,
            Icon::ChevronDown => r#"<path d="M6 9l6 6 6-6"/>"#,
            Icon::ChevronUp => r#"<path d="M6 15l6-6 6 6"/>"#,
            Icon::ChevronLeft => r#"<path d="M15 6l-6 6 6 6"/>"#,
            Icon::ChevronRight => r#"<path d="M9 6l6 6-6 6"/>"#,
            Icon::ArrowUp => r#"<path d="M12 19V5M6 11l6-6 6 6"/>"#,
            Icon::ArrowDown => r#"<path d="M12 5v14M6 13l6 6 6-6"/>"#,
            Icon::Flag => r#"<path d="M5.5 21V4"/><path d="M5.5 4.5h12l-2.5 4.25 2.5 4.25h-12"/>"#,
            Icon::FlagFilled => {
                r#"<path d="M5.5 21V4"/><path d="M5.5 4.5h12l-2.5 4.25 2.5 4.25h-12z" fill="currentColor"/>"#
            }
            Icon::Key => {
                r#"<circle cx="8" cy="15" r="4"/><path d="M11 12l8.5-8.5M16 7l2.5 2.5M14 9l2 2"/>"#
            }
            Icon::Computer => {
                r#"<rect x="3" y="4.5" width="18" height="12" rx="2"/><path d="M8.5 20h7M12 16.5V20"/>"#
            }
            Icon::Terminal => {
                r#"<rect x="3" y="4.5" width="18" height="15" rx="2.5"/><path d="M7 10l3 2.5L7 15M12.5 15H17"/>"#
            }
            Icon::Globe => {
                r#"<circle cx="12" cy="12" r="8.5"/><path d="M3.5 12h17M12 3.5c2.5 2.6 3.5 5.4 3.5 8.5s-1 5.9-3.5 8.5c-2.5-2.6-3.5-5.4-3.5-8.5s1-5.9 3.5-8.5z"/>"#
            }
            Icon::Translate => {
                r#"<path d="M3.5 6h9M8 3.5V6M5.5 6c.6 3.2 2.8 5.8 6 7.5M10.5 6c-.6 3.2-2.8 5.8-6 7.5"/><path d="M12.5 20.5l4-9.5 4 9.5M14 17h5"/>"#
            }
        }
    }

    pub fn svg(self) -> String {
        format!(
            "<svg viewBox=\"0 0 24 24\" width=\"16\" height=\"16\" fill=\"none\" stroke=\"currentColor\" \
             stroke-width=\"1.8\" stroke-linecap=\"round\" stroke-linejoin=\"round\" focusable=\"false\">{}</svg>",
            self.paths()
        )
    }
}

/// 发送快捷键的写法。
pub const SEND_SHORTCUT: &str = if cfg!(target_os = "macos") {
    "⌘ Enter"
} else {
    "Ctrl Enter"
};

/// 装饰性图标。
#[component]
pub fn Glyph(icon: Icon) -> Element {
    rsx! { span { class: "icon", aria_hidden: "true", dangerous_inner_html: icon.svg() } }
}
