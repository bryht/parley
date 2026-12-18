//! 按人浏览：左栏对话列表与中间的对话时间线（PLAN 第 2 节）。

use crate::account_view::AccountStripe;
use crate::accounts::Mark;
use crate::collection::MessageKey;
use crate::lang::tr;
use crate::mail_html;
use conversation::{Conversation, base_subject};
use dioxus::prelude::*;
use mail_core::{Email, Mailbox};
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::Arc;

pub fn is_me(m: &Mailbox, me: &[String]) -> bool {
    me.iter().any(|a| a.eq_ignore_ascii_case(m.address.trim()))
}

/// 邮件列表中一封邮件的“对方”：自己发出的是收件人，收到的是发件人。
/// 第一项表示是不是自己发出的；列表中自己发出的显示为“我 → 收件人”。
pub fn counterpart(email: &Email, me: &[String]) -> (bool, String) {
    if !is_me(&email.from, me) {
        return (false, email.from.display_name().to_string());
    }
    let to: Vec<Mailbox> = email.to.iter().filter(|m| !is_me(m, me)).cloned().collect();
    let to = if to.is_empty() {
        tr("我自己", "Me").to_string()
    } else {
        joined_names(&to)
    };
    (true, to)
}

/// 收发方向标记：自己发出的用向外的箭头，收到的用向内的箭头。
/// `label` 为真时在箭头旁写出“发出”或“收到”。
#[component]
pub fn DirectionMark(sent: bool, #[props(default)] label: bool) -> Element {
    let (icon, class, name, short) = if sent {
        (
            crate::icons::Icon::Outgoing,
            "dir sent",
            { tr("我发出的邮件", "Sent by me") },
            { tr("发出", "Sent") },
        )
    } else {
        (
            crate::icons::Icon::Incoming,
            "dir received",
            { tr("收到的邮件", "Received") },
            { tr("收到", "Received") },
        )
    };
    rsx! {
        span { class, title: name, role: "img", aria_label: name,
            span { class: "dir-icon", aria_hidden: "true", dangerous_inner_html: icon.svg() }
            if label { span { aria_hidden: "true", "{short}" } }
        }
    }
}

/// 对话中要回复的那封：最近一封别人发来的邮件；都是自己发的则取最近一封。
pub fn active_message(conv: &Conversation, emails: &[Email], me: &[String]) -> usize {
    conv.messages
        .iter()
        .rev()
        .copied()
        .find(|&i| !is_me(&emails[i].from, me))
        .or(conv.messages.last().copied())
        .unwrap_or(0)
}

fn initials(m: &Mailbox) -> String {
    m.display_name()
        .chars()
        .find(|c| c.is_alphanumeric())
        .map(|c| c.to_uppercase().collect())
        .unwrap_or_else(|| "?".into())
}

/// 按地址给头像一个稳定的颜色。
fn avatar_color(m: &Mailbox) -> &'static str {
    const COLORS: [&str; 6] = [
        "#1f5b3f", "#7a4b9c", "#a8571d", "#2f5f8f", "#8f2f4f", "#4f6f2f",
    ];
    let sum: usize = m.normalized().bytes().map(usize::from).sum();
    COLORS[sum % COLORS.len()]
}

fn joined_names(people: &[Mailbox]) -> String {
    people
        .iter()
        .map(|m| m.display_name().to_string())
        .collect::<Vec<_>>()
        .join(tr("、", ", "))
}

#[derive(Props, Clone, PartialEq)]
pub struct ConversationListProps {
    pub scroll_top: Signal<f64>,
    pub unread: Vec<bool>,
    /// 每封邮件是否加了旗标，与 `emails` 一一对应。有旗标的对话已排在最前。
    #[props(default)]
    pub flagged: Vec<bool>,
    /// 给一组邮件加上或去掉旗标（右键菜单“取消全部旗标”）。
    #[props(default)]
    pub on_flag: EventHandler<(Vec<usize>, bool)>,
    /// 正在同步或修改旗标：菜单项暂时不可用。
    #[props(default)]
    pub flag_busy: bool,
    /// 每封邮件下是否有未发的回信草稿，与 `emails` 一一对应。
    #[props(default)]
    pub drafts: Vec<bool>,
    pub conversations: Arc<Vec<Conversation>>,
    pub emails: Arc<Vec<Email>>,
    /// 与 `emails` 一一对应的标识，用来找出每段往来来自哪些邮箱。
    #[props(default)]
    pub keys: Arc<Vec<MessageKey>>,
    /// 各邮箱的颜色和简称；只有一个邮箱时为空，不显示色点。
    #[props(default)]
    pub marks: Vec<Mark>,
    pub me: Vec<String>,
    pub selected: usize,
    pub on_select: EventHandler<usize>,
}

/// 重建后的滚动区域在显示之前就回到原来的位置。
///
/// 点联系人会重建整个邮件界面，联系人列表也随之重新创建，滚动位置从顶端开始。等 `onmounted`
/// 传回 Rust 再滚动要隔一个来回，网页已经先画出了列表顶端，看起来就是整列跳了一下。
/// 这里在网页中监视新插入的节点：带 `data-keep-top` 的滚动区域一插入就滚到属性记下的位置，
/// 赶在浏览器画下一帧之前（MutationObserver 的回调在本轮 DOM 修改完成后、绘制之前执行）。
/// 只处理新插入的滚动区域，列表原地更新（增删行）时不动它的位置。
pub const KEEP_SCROLL_JS: &str = r#"
if (!window.__ldKeepScroll) {
  window.__ldKeepScroll = true;
  const restore = el => {
    const top = parseFloat(el.dataset.keepTop);
    if (top > 0 && Math.abs(el.scrollTop - top) >= 1) el.scrollTop = top;
  };
  new MutationObserver(records => {
    for (const record of records) {
      for (const node of record.addedNodes) {
        if (node.nodeType !== Node.ELEMENT_NODE) continue;
        if (node.matches('[data-keep-top]')) restore(node);
        node.querySelectorAll('[data-keep-top]').forEach(restore);
      }
    }
  }).observe(document.body, { childList: true, subtree: true });
}
"#;

#[component]
pub fn ConversationList(props: ConversationListProps) -> Element {
    let mut scroll_top = props.scroll_top;
    // 只在创建时用到：重建列表时由 KEEP_SCROLL_JS 在绘制前滚回这里。读取时不订阅，滚动不引起重新渲染。
    let keep_top = *scroll_top.peek();
    // 右键菜单：对话序号和鼠标位置。
    let mut menu = use_signal(|| None::<(usize, f64, f64)>);
    rsx! {
        section { class: "conv-list",
            "data-keep-top": "{keep_top}",
            onscroll: move |event| scroll_top.set(event.scroll_top()),
            // 网页中的脚本还没装好时（第一次显示）的后备；位置已经对了就什么也不做。
            onmounted: move |event| async move {
                let top = *scroll_top.peek();
                // Native 在排版前写入滚动位置，排版后按新内容校正，第一帧就画在原处。
                if top > 0.0 && !crate::platform::restore_scroll_top(&event.data(), top) {
                    let _ = event.scroll((0.0, top).into(), ScrollBehavior::Instant).await;
                }
            },
            div { class: "conv-list-title",
                span { {tr("联系人", "People")} }
                span { class: "conv-list-count", "{props.conversations.len()}" }
            }
            for (i, c) in props.conversations.iter().enumerate() {
                {
                    let latest = &props.emails[*c.messages.last().unwrap_or(&0)];
                    let latest_mine = is_me(&latest.from, &props.me);
                    let names = if c.participants.is_empty() {
                        tr("我自己", "Me").to_string()
                    } else {
                        joined_names(&c.participants)
                    };
                    let cc: Vec<Mailbox> = latest
                        .cc
                        .iter()
                        .filter(|m| !is_me(m, &props.me))
                        .cloned()
                        .collect();
                    let second = if cc.is_empty() {
                        base_subject(&latest.subject)
                    } else {
                        format!("Cc {}", joined_names(&cc))
                    };
                    let unread_count = c.messages.iter().filter(|&&i| props.unread.get(i).copied().unwrap_or(false)).count();
                    let has_draft = c.messages.iter().any(|&i| props.drafts.get(i).copied().unwrap_or(false));
                    let flag_count = c.messages.iter().filter(|&&i| props.flagged.get(i).copied().unwrap_or(false)).count();
                    let on_select = props.on_select;
                    let mut class = String::from("conv-row");
                    if i == props.selected { class.push_str(" selected"); }
                    if unread_count > 0 { class.push_str(" unread"); }
                    if flag_count > 0 { class.push_str(" flagged"); }
                    if menu().is_some_and(|(m, _, _)| m == i) { class.push_str(" menu-open"); }
                    let extra = c.participants.len().saturating_sub(2);
                    // 这段往来出现在哪些邮箱：按邮箱顺序各一个色点。
                    let mut sources: Vec<usize> = c.messages.iter().filter_map(|&i| props.keys.get(i).map(|k| k.source)).collect();
                    sources.sort_unstable();
                    sources.dedup();
                    let dots: Vec<Mark> = sources.iter().filter_map(|&s| props.marks.get(s).cloned()).collect();
                    let via = dots.iter().map(|m| m.name.as_str()).collect::<Vec<_>>().join(tr("、", ", "));
                    let stripe: Vec<&'static str> = dots.iter().map(|m| m.color).collect();
                    if !stripe.is_empty() { class.push_str(" marked"); }
                    rsx! {
                        div {
                            key: "{c.id}",
                            class: "{class}",
                            role: "button", tabindex: "0", aria_label: t!("打开与 {names} 的对话", "Open conversation with {names}"),
                            aria_current: (i == props.selected).then_some("true"),
                            title: "{names}",
                            onkeydown: move |event| {
                                if event.key() == Key::Named(NamedKey::Enter) || event.key() == Key::Character(" ".into()) { event.prevent_default(); on_select.call(i); }
                            },
                            onclick: move |_| on_select.call(i),
                            oncontextmenu: move |e| {
                                e.prevent_default();
                                let at = e.client_coordinates();
                                menu.set(Some((i, at.x, at.y)));
                            },
                            if !stripe.is_empty() {
                                span { class: "conv-accounts", role: "img", title: "{via}", aria_label: t!("邮箱：{via}", "Mailbox: {via}"),
                                    AccountStripe { colors: stripe.clone() }
                                }
                            }
                            div { class: "avatars",
                                for m in c.participants.iter().take(2) {
                                    span {
                                        class: "avatar",
                                        style: "background:{avatar_color(m)}",
                                        "{initials(m)}"
                                    }
                                }
                                if c.participants.is_empty() {
                                    span { class: "avatar", style: "background:#6b6f76", {tr("我", "Me")} }
                                }
                            }
                            div { class: "conv-text",
                                div { class: "conv-names",
                                    "{names}"
                                    if extra > 0 { span { class: "conv-list-count", " +{extra}" } }
                                    if c.forwarded_from.is_some() {
                                        span { class: "tag", {tr("转发", "Forward")} }
                                    }
                                }
                                div { class: "conv-second",
                                    DirectionMark { sent: latest_mine }
                                    if has_draft { span { class: "draft-flag", {tr("草稿 · ", "Draft · ")} } }
                                    "{second}"
                                }
                            }
                            div { class: "conv-meta",
                                span { class: "conv-date", title: "{crate::dates::exact(latest.date.as_deref())}",
                                    "{crate::dates::short(latest.date.as_deref())}" }
                                if flag_count > 0 || unread_count > 0 {
                                    span { class: "conv-badges",
                                        if flag_count > 0 {
                                            span { class: "conv-flag", role: "img",
                                                title: t!("{flag_count} 封有旗标", "{flag_count} flagged"),
                                                aria_label: t!("{flag_count} 封有旗标", "{flag_count} flagged"),
                                                crate::icons::Glyph { icon: crate::icons::Icon::FlagFilled } }
                                        }
                                        if unread_count > 0 {
                                            span { class: "unread-badge", aria_label: t!("{unread_count} 封未读", "{unread_count} unread"), "{unread_count}" }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
            if let Some((index, x, y)) = menu() {
                {
                    let ids: Vec<usize> = props
                        .conversations
                        .get(index)
                        .map(|c| c.messages.iter().copied().filter(|&i| props.flagged.get(i).copied().unwrap_or(false)).collect())
                        .unwrap_or_default();
                    let none = ids.is_empty();
                    let on_flag = props.on_flag;
                    rsx! {
                        div { class: "context-backdrop",
                            onclick: move |_| menu.set(None),
                            onwheel: move |_| menu.set(None),
                            oncontextmenu: move |e| { e.prevent_default(); menu.set(None); },
                        }
                        div { class: "context-menu", role: "menu", aria_label: tr("联系人操作", "Person actions"),
                            style: "left: min({x}px, calc(100vw - 172px)); top: min({y}px, calc(100vh - 50px));",
                            oncontextmenu: move |e| e.prevent_default(),
                            button { class: "context-item", role: "menuitem", r#type: "button", autofocus: true,
                                disabled: none || props.flag_busy,
                                title: if none { tr("这个联系人没有加旗标的邮件", "No flagged messages with this person") } else { "" },
                                onclick: move |e| {
                                    e.stop_propagation();
                                    menu.set(None);
                                    on_flag.call((ids.clone(), false));
                                },
                                {tr("取消全部旗标", "Unflag all")} }
                        }
                    }
                }
            }
        }
    }
}

/// 时间线的位置。点任意一封邮件都会重建整个界面（回信栏属于被点的那封），
/// 所以位置放在上层，重建后接着原来的地方看，不回到顶部。
#[derive(Clone, PartialEq, Default)]
pub struct TimelinePlace {
    /// 位置所属的对话（用对话里最早一封的标识）；换了对话就从头开始。
    conversation: Option<MessageKey>,
    top: f64,
    /// 已经滚动过去的搜索结果。同一个结果只滚动一次，之后点其他邮件不会被拉回来。
    found: Option<usize>,
    /// 当前对话中卡片底部已滚入视野、还没交去标为已读的未读邮件。
    bottom_seen: Vec<MessageKey>,
    /// 当前对话中用户手动标回未读的邮件：离开这个对话之前不再自动标为已读。
    kept_unread: HashSet<MessageKey>,
}

impl TimelinePlace {
    /// 进入一个对话时要滚动到的位置：回到同一个对话时接着看，换了对话从头开始。
    fn enter(&mut self, conversation: Option<MessageKey>) -> f64 {
        self.visit(conversation);
        self.top
    }

    /// 换了对话就从头开始：位置、已看到底部的邮件和手动标回未读的记录都清除。
    fn visit(&mut self, conversation: Option<MessageKey>) {
        if self.conversation != conversation {
            self.conversation = conversation;
            self.top = 0.0;
            self.bottom_seen.clear();
            self.kept_unread.clear();
        }
    }

    /// 一封未读邮件的卡片底部滚入了时间线的可见区域（浏览到了这封邮件的底部）。
    /// 检查可能先于时间线的 `onmounted` 完成，所以这里也先确认对话。
    fn saw_bottom(&mut self, conversation: Option<MessageKey>, key: MessageKey) {
        self.visit(conversation);
        if !self.kept_unread.contains(&key) && !self.bottom_seen.contains(&key) {
            self.bottom_seen.push(key);
        }
    }

    /// 用户把这封邮件手动标回未读：留在这个对话里时不再自动标为已读。
    fn keep_unread(&mut self, key: MessageKey) {
        self.bottom_seen.retain(|k| k != &key);
        self.kept_unread.insert(key);
    }

    /// 有没有等着自动标为已读的邮件。
    pub fn has_seen(&self) -> bool {
        !self.bottom_seen.is_empty()
    }

    /// 取出下一封要自动标为已读的邮件。取出后不再重试：失败时要等它再次滚入视野。
    pub fn take_seen(&mut self) -> Option<MessageKey> {
        (!self.bottom_seen.is_empty()).then(|| self.bottom_seen.remove(0))
    }

    /// 搜索结果是否还要滚动过去。没有搜索结果时清除记录，之后再次搜到同一封仍会滚动。
    fn scroll_to_found(&mut self, focus: Option<usize>) -> bool {
        let fresh = focus.is_some() && self.found != focus;
        self.found = focus;
        fresh
    }
}

/// 点击邮件正文（iframe）时，外层页面收不到点击事件，只能看到焦点落进了那个 iframe：
/// 读 `document.activeElement`，换到别的邮件时就像点了那封邮件一样（由卡片的 `onclick` 处理）。
/// 页面失去焦点（第一次点进 iframe）时立刻检查，邮件之间切换时没有任何事件，靠定时检查补上。
const FRAME_FOCUS_JS: &str = r#"
if (!window.__ldFrameFocus) {
  window.__ldFrameFocus = true;
  let last = null;
  const check = () => {
    const el = document.activeElement;
    if (el === last) return;
    last = el;
    if (!el || el.tagName !== 'IFRAME' || !el.classList.contains('msg-frame')) return;
    const msg = el.closest('.msg');
    if (msg && !msg.classList.contains('active')) msg.click();
  };
  window.addEventListener('blur', check);
  setInterval(check, 100);
}
"#;

#[derive(Props, Clone, PartialEq)]
pub struct TimelineProps {
    pub unread: Vec<bool>,
    pub can_mark_read: bool,
    /// 正在修改已读状态：已读/未读按钮暂时不可用。
    #[props(default)]
    pub read_busy: bool,
    /// 把一封邮件标为已读（`true`）或未读（`false`）。
    pub on_read: EventHandler<(usize, bool)>,
    /// 每封邮件是否加了旗标，与 `emails` 一一对应。
    #[props(default)]
    pub flagged: Vec<bool>,
    /// 给一封邮件加上（`true`）或去掉（`false`）旗标。
    #[props(default)]
    pub on_flag: EventHandler<(usize, bool)>,
    pub conversation: Conversation,
    pub emails: Arc<Vec<Email>>,
    /// 与 `emails` 一一对应的标识。
    pub keys: Arc<Vec<MessageKey>>,
    pub place: Signal<TimelinePlace>,
    /// 改为只看纯文本（不看原格式）的邮件；放在上层，点击邮件重建界面后仍保留。
    pub plain: Signal<HashSet<MessageKey>>,
    /// 自己的地址和别名：自己发出的邮件换一种底色。
    #[props(default)]
    pub me: Vec<String>,
    /// 当前邮件：点选的那封，“回复”默认回复它。
    pub active: usize,
    /// 回信面板展开着，正在回复当前邮件。
    pub replying: bool,
    /// 回复这封邮件：它成为当前邮件，并展开回信面板。
    pub on_reply: EventHandler<usize>,
    /// 从搜索结果打开的原信：滚动到这里。
    pub focus: Option<usize>,
    /// 每封邮件来自哪个邮箱，与 `emails` 一一对应；只有一个邮箱时为空。
    pub origins: Vec<Mark>,
    /// 各来源邮箱的本地目录（按 `MessageKey::source` 取），打开附件时从中读取 MIME 原文。
    #[props(default)]
    pub dirs: Vec<Option<std::path::PathBuf>>,
    pub on_message: EventHandler<usize>,
    /// 在新邮件面板中转发这封邮件。
    pub on_forward: EventHandler<usize>,
    /// 把这封邮件译成界面语言（已有译文时由时间线自己切换译文和原文）。
    pub on_translate: EventHandler<usize>,
    /// 用 AI 分析这封邮件：它成为当前邮件，分析结果显示在它下面。
    pub on_analyze: EventHandler<usize>,
    /// 运行“生成日程”或自定义操作：这封邮件成为当前邮件，结果显示在它下面。
    pub on_action: EventHandler<(usize, crate::actions::MessageAction)>,
    /// 显示在当前邮件信头下面的 AI 分析（摘要、问题、日程）和其他操作的结果。
    #[props(default)]
    pub assistant: Option<Element>,
    /// 不显示 AI 操作按钮（自检）。
    #[props(default)]
    pub no_ai: bool,
    pub disabled: bool,
}

fn list(v: &[Mailbox]) -> String {
    v.iter()
        .map(|m| m.to_string())
        .collect::<Vec<_>>()
        .join(", ")
}

/// 找出卡片底部已在时间线可见区域内的未读邮件。隐藏的时间线（日历、文件夹区）高度为零，不算可见。
///
/// 两个前端都只读卡片位置，不为此在卡片里增删元素，也不用 IntersectionObserver（Dioxus 的 `onvisible`）：
/// 在 WebKitGTK 中，这两种做法都会让网页进程在发信后时间线重建时中止。
async fn visible_bottoms(
    view: Option<Rc<MountedData>>,
    cards: Vec<(MessageKey, Rc<MountedData>)>,
) -> Vec<MessageKey> {
    let Some(view) = view else { return Vec::new() };
    let Ok(view) = view.get_client_rect().await else {
        return Vec::new();
    };
    if view.size.height <= 0.0 {
        return Vec::new();
    }
    let mut keys = Vec::new();
    for (key, card) in cards {
        if let Ok(card) = card.get_client_rect().await {
            let bottom = card.origin.y + card.size.height;
            if card.size.height > 0.0
                && bottom >= view.origin.y
                && bottom <= view.origin.y + view.size.height + 1.0
            {
                keys.push(key);
            }
        }
    }
    keys
}

#[component]
pub fn Timeline(props: TimelineProps) -> Element {
    let mut place = props.place;
    let mut plain = props.plain;
    let conv = &props.conversation;
    let title = if conv.participants.is_empty() {
        tr("我自己", "Me").to_string()
    } else {
        joined_names(&conv.participants)
    };
    let thread_of = |i: usize| conv.threads.iter().position(|t| t.messages.contains(&i));
    let actions = crate::actions::current();
    // 时间线从新到旧显示，最新一封在最上面。
    let order: Vec<usize> = conv.messages.iter().rev().copied().collect();
    let conversation_key = conv
        .messages
        .first()
        .and_then(|&i| props.keys.get(i))
        .cloned();
    let focus = props.focus;
    use_effect(use_reactive!(|focus| {
        if focus.is_none() {
            place.write().scroll_to_found(None);
        }
    }));
    use_effect(|| {
        if crate::platform::WEBVIEW {
            document::eval(FRAME_FOCUS_JS);
        }
    });
    let unread_here: Vec<MessageKey> = conv
        .messages
        .iter()
        .filter(|&&i| props.unread.get(i).copied().unwrap_or(false))
        .filter_map(|&i| props.keys.get(i).cloned())
        .collect();
    let to_check = unread_here.clone();
    let mut viewport = use_signal(|| None::<Rc<MountedData>>);
    let mut cards = use_signal(HashMap::<MessageKey, Rc<MountedData>>::new);
    // 检查哪些未读邮件的底部在视野内。滚动时一次只查一次，查的期间又滚动了就再查一次。
    let mut checking = use_signal(|| (false, false));
    let check_bottoms = use_callback(move |conversation: Option<MessageKey>| {
        if checking.peek().0 {
            checking.write().1 = true;
            return;
        }
        checking.set((true, false));
        let to_check = to_check.clone();
        spawn(async move {
            loop {
                // onmounted 之后等排版完成，避免把初始高度为零的卡片算成可见。
                tokio::time::sleep(std::time::Duration::from_millis(32)).await;
                let view = viewport.peek().clone();
                let entries = to_check
                    .iter()
                    .filter_map(|key| {
                        cards
                            .peek()
                            .get(key)
                            .map(|node| (key.clone(), node.clone()))
                    })
                    .collect();
                let found = visible_bottoms(view, entries).await;
                for key in found {
                    place.write().saw_bottom(conversation.clone(), key);
                }
                if !checking.peek().1 {
                    break;
                }
                checking.set((true, false));
            }
            checking.set((false, false));
        });
    });
    // 未读邮件变化后（例如新邮件、标回未读的邮件），视野内的底部要重新检查。
    let check_conversation = conversation_key.clone();
    use_effect(use_reactive!(|unread_here| {
        let _ = unread_here;
        if props.can_mark_read {
            check_bottoms.call(check_conversation.clone());
        }
    }));
    let summary = if conv.threads.len() > 1 {
        t!(
            "{} 封邮件 · {} 个话题",
            "{} messages · {} topics",
            conv.messages.len(),
            conv.threads.len()
        )
    } else {
        match conv.messages.len() {
            1 => tr("1 封邮件", "1 message").to_owned(),
            n => t!("{n} 封邮件", "{n} messages"),
        }
    };

    rsx! {
        header { class: "mail-header",
            div {
                h1 { title: "{title}", "{title}" }
                div { class: "meta", "{summary}" }
            }
        }
        div { class: "timeline",
            onscroll: {
                let conversation = conversation_key.clone();
                move |event: ScrollEvent| {
                    place.write().top = event.scroll_top();
                    if props.can_mark_read {
                        check_bottoms.call(conversation.clone());
                    }
                }
            },
            onmounted: {
                let conversation = conversation_key.clone();
                move |event: MountedEvent| {
                    viewport.set(Some(event.data()));
                    let top = place.write().enter(conversation.clone());
                    let conversation = conversation.clone();
                    async move {
                        if top > 0.0 && !crate::platform::restore_scroll_top(&event.data(), top) {
                            let _ = event.scroll((0.0, top).into(), ScrollBehavior::Instant).await;
                        }
                        if props.can_mark_read {
                            check_bottoms.call(conversation);
                        }
                    }
                }
            },
            for (n, &i) in order.iter().enumerate() {
                {
                    let e = &props.emails[i];
                    let thread = thread_of(i);
                    let new_topic = n == 0 || thread_of(order[n - 1]) != thread;
                    let subject = thread.map(|t| conv.threads[t].subject.clone()).unwrap_or_default();
                    let is_active = i == props.active;
                    let is_found = props.focus == Some(i);
                    let mine = is_me(&e.from, &props.me);
                    // 默认都按原信排版显示；可改为只看这封新写的纯文本（不含引用的历史）。
                    let text = e.new_content();
                    let has_context = e.has_quoted_history();
                    let key = props.keys.get(i).cloned();
                    let can_toggle = !text.is_empty() && key.is_some();
                    let text_view = can_toggle && key.as_ref().is_some_and(|k| plain.read().contains(k));
                    let translated = key.as_ref().and_then(crate::translate::get);
                    let translated_shown = translated.as_ref().filter(|t| t.shown).cloned();
                    let text_view = text_view && translated_shown.is_none();
                    let analyzed = key.as_ref().and_then(crate::ai_panel::analysis_state);
                    let analyzing = matches!(analyzed, Some(crate::ai_panel::Analyzed::Working));
                    let can_analyze = !mine && !props.no_ai && key.is_some();
                    // “生成日程”和自定义操作：自己发出的邮件也可以用。
                    let can_run = !props.no_ai && key.is_some();
                    let toggle_label = match (text_view, has_context) {
                        (true, _) => tr("查看原格式", "Show original formatting"),
                        (false, true) => tr("仅看新内容", "Show new content only"),
                        (false, false) => tr("查看纯文本", "Show plain text"),
                    };
                    let srcdoc = (!text_view).then(|| {
                        let inline_dir = key.as_ref().and_then(|k| props.dirs.get(k.source).cloned().flatten());
                        let inline = crate::inline_images::images(key.as_ref(), inline_dir.as_deref(), &e.html);
                        let inline = inline.as_deref().map(Vec::as_slice);
                        match &translated_shown {
                            // 译文由清洗后的标签和转义过的文字组成，不再清洗一遍。
                            Some(t) => mail_html::wrap_email_document(&mail_html::with_inline_images(&t.html, inline), crate::settings::remote_images()),
                            None => mail_html::email_srcdoc(&e.html, crate::settings::remote_images(), inline),
                        }
                    });
                    let translate_key = key.clone();
                    let (translate_label, translate_busy) = match &translated {
                        Some(crate::translate::Translated { status: crate::translate::Status::Working { done, total }, .. }) => (
                            if *total > 1 { t!("正在翻译… {done}/{total}", "Translating… {done}/{total}") } else { tr("正在翻译…", "Translating…").to_owned() },
                            true,
                        ),
                        Some(t) if t.shown && t.status == crate::translate::Status::Done => (tr("显示原文", "Show original").to_owned(), false),
                        Some(t) if t.status == crate::translate::Status::Done => (tr("显示译文", "Show translation").to_owned(), false),
                        _ => (String::new(), false),
                    };
                    let unread = props.unread.get(i).copied().unwrap_or(false);
                    // 只有收件箱中的来信有已读状态；自己发出的邮件不能标为未读。
                    let can_unread = props.can_mark_read && !unread && !mine && key.is_some();
                    let read_disabled = props.disabled || props.read_busy;
                    let is_flagged = props.flagged.get(i).copied().unwrap_or(false);
                    let can_flag = props.can_mark_read && key.is_some();
                    let card_key = key.clone();
                    let unread_key = key.clone();
                    let attachment_key = key.clone();
                    let attachment_dir = key.as_ref().and_then(|k| props.dirs.get(k.source).cloned().flatten());
                    let origin = props.origins.get(i).cloned();
                    let show_recipients = e.to.iter().chain(&e.cc).any(|m| {
                        !is_me(m, &props.me)
                            && origin.as_ref().is_none_or(|o| !o.address.eq_ignore_ascii_case(m.address.trim()))
                    });
                    let mut class = String::from("msg");
                    if is_found { class.push_str(" found"); } else if is_active { class.push_str(" active"); }
                    class.push_str(if mine { " mine" } else { " received" });
                    rsx! {
                        div { key: "{i}", style: "display:contents",
                            if new_topic {
                                div { class: "topic", {t!("话题：{subject}", "Topic: {subject}")} }
                            }
                            // 点邮件的任何一处都选中这封作为当前邮件；只有点“回复”才展开回信面板。
                            div { class: "{class}",
                                onclick: move |_| if !is_active { props.on_message.call(i) },
                                id: if is_found { "ld-found" } else { "" },
                                onmounted: move |event| {
                                    if let Some(key) = card_key.clone() {
                                        cards.write().insert(key, event.data());
                                    }
                                },
                                "data-current": if is_active { "true" } else { "false" },
                                // 滚轮停在正文上时先把整张卡片（含邮件头）滚到列表顶部再滚正文，邮件头留在顶部。
                                "data-scroll-anchor": "true",
                                role: if is_found || is_active { "article" } else { "" },
                                aria_label: if is_found { t!("搜索结果：{}", "Search result: {}", e.subject) } else if is_active { t!("当前邮件：{}", "Current message: {}", e.subject) } else { String::new() },
                                if is_found {
                                    div { class: "found-label",
                                        onmounted: move |e| async move {
                                            if place.write().scroll_to_found(Some(i)) {
                                                let _ = e.scroll_to(ScrollBehavior::Instant).await;
                                            }
                                        },
                                        {tr("搜索结果", "Search result")}
                                    }
                                }
                                div { class: "msg-head",
                                    span { class: "avatar", style: "background:{avatar_color(&e.from)}", aria_hidden: "true", "{initials(&e.from)}" }
                                    div { class: "msg-people",
                                        div { class: "msg-from",
                                            b { if mine { {tr("我", "Me")} } else { "{e.from.display_name()}" } }
                                            span { class: "msg-address", "{e.from.address}" }
                                        }
                                        // 收件邮箱一行：“来源邮箱 ▏地址”，细线是这个邮箱在各处用的颜色。
                                        if let Some(mark) = origin.clone() {
                                            div { class: "msg-origin", title: "{mark.address}",
                                                span { if mine { {tr("发件邮箱", "Sent from")} } else { {tr("来源邮箱", "Received in")} } }
                                                AccountStripe { colors: vec![mark.color] }
                                                span { class: "msg-mailbox", "{mark.address}" }
                                            }
                                        }
                                        // 只发给自己的邮件不再重复收件人；有别人一起收到时才列出。
                                        if show_recipients {
                                            div { class: "msg-recipients", title: "To: {list(&e.to)}\nCc: {list(&e.cc)}",
                                                if !e.to.is_empty() {
                                                    span { class: "msg-recipient", span { class: "k", {tr("致", "to")} } span { "{joined_names(&e.to)}" } }
                                                }
                                                if !e.cc.is_empty() {
                                                    span { class: "msg-recipient", span { class: "k", {tr("抄送", "cc")} } span { "{joined_names(&e.cc)}" } }
                                                }
                                            }
                                        }
                                    }
                                    div { class: "msg-when",
                                        if unread { span { class: "unread-pill", {tr("未读", "Unread")} } }
                                        if is_flagged {
                                            span { class: "msg-flag", role: "img", title: tr("已加旗标", "Flagged"), aria_label: tr("已加旗标", "Flagged"),
                                                crate::icons::Glyph { icon: crate::icons::Icon::FlagFilled } }
                                        }
                                        span { class: "msg-time", title: "{crate::dates::exact(e.date.as_deref())}", "{crate::dates::long(e.date.as_deref())}" }
                                    }
                                }
                                div { class: "msg-toolbar",
                                    // 设置中配置的 AI 操作，按设置的顺序显示在“回复”“转发”左边。
                                    for action in actions.iter().filter(|a| a.shown()).cloned() {
                                        match action.kind {
                                            crate::actions::ActionKind::Analyze => rsx! {
                                                if can_analyze {
                                                    button { key: "{action.id}", class: "ghost small msg-analyze", disabled: analyzing,
                                                        title: action.kind.description(),
                                                        aria_label: t!("{} · {}", "{} · {}", action.label(), e.subject),
                                                        onclick: move |event| { event.stop_propagation(); props.on_analyze.call(i) },
                                                        crate::icons::Glyph { icon: action.kind.icon() }
                                                        if analyzing { {tr("正在分析…", "Analyzing…")} } else { "{action.label()}" } }
                                                }
                                            },
                                            crate::actions::ActionKind::Translate => {
                                                let translate_key = translate_key.clone();
                                                let label = if translated.is_none() { action.label() } else { translate_label.clone() };
                                                rsx! {
                                                    if key.is_some() {
                                                        button { key: "{action.id}", class: "ghost small msg-translate", disabled: translate_busy,
                                                            title: action.kind.description(),
                                                            aria_label: t!("{} · {}", "{} · {}", label, e.subject),
                                                            onclick: move |event| {
                                                                event.stop_propagation();
                                                                let Some(k) = translate_key.clone() else { return };
                                                                match crate::translate::get(&k) {
                                                                    Some(t) if t.status == crate::translate::Status::Done => crate::translate::set_shown(&k, !t.shown),
                                                                    Some(crate::translate::Translated { status: crate::translate::Status::Working { .. }, .. }) => {}
                                                                    _ => props.on_translate.call(i),
                                                                }
                                                            },
                                                            crate::icons::Glyph { icon: action.kind.icon() } "{label}" }
                                                    }
                                                }
                                            }
                                            crate::actions::ActionKind::Event | crate::actions::ActionKind::Custom => {
                                                let running = key.as_ref().is_some_and(|k| crate::actions::outcome(k, &action.id) == Some(crate::actions::Outcome::Working));
                                                let title = if action.kind == crate::actions::ActionKind::Custom { action.prompt.trim().to_owned() } else { action.kind.description().to_owned() };
                                                let class = if action.kind == crate::actions::ActionKind::Event { "ghost small msg-event" } else { "ghost small msg-custom" };
                                                let run = action.clone();
                                                rsx! {
                                                    if can_run {
                                                        button { key: "{action.id}", class, disabled: running,
                                                            title,
                                                            aria_label: t!("{} · {}", "{} · {}", action.label(), e.subject),
                                                            onclick: move |event| { event.stop_propagation(); props.on_action.call((i, run.clone())) },
                                                            crate::icons::Glyph { icon: action.kind.icon() }
                                                            if running { {tr("正在处理…", "Working…")} } else { "{action.label()}" } }
                                                    }
                                                }
                                            }
                                        }
                                    }
                                    // 右侧一组：放不下时整组换到下一行并保持靠右。
                                    div { class: "msg-toolbar-end",
                                    if unread && props.can_mark_read {
                                        button { class:"ghost small", disabled:read_disabled, aria_label:props.origins.get(i).map(|m|t!("标为已读 · {}", "Mark as read · {}", m.address)), onclick: move |event| { event.stop_propagation(); props.on_read.call((i, true)) }, {tr("标为已读", "Mark as read")} }
                                    }
                                    // 任何一封都能回复：点击后展开回信面板，回复这封。正在回复的那封不再显示。
                                    if !(is_active && props.replying) {
                                        button { class: "ghost small msg-reply", disabled: props.disabled,
                                            aria_label: match props.origins.get(i) { Some(m) => t!("从 {} 回复 {}", "Reply to {1} from {0}", m.address, e.subject), None => t!("回复 {}", "Reply to {}", e.subject) },
                                            onclick: move |event| { event.stop_propagation(); props.on_reply.call(i) },
                                            crate::icons::Glyph { icon: crate::icons::Icon::Reply } {tr("回复", "Reply")} }
                                    }
                                    button { class: "ghost small icon-button msg-forward", disabled: props.disabled,
                                        title: tr("转发", "Forward"),
                                        aria_label: t!("转发 {}", "Forward {}", e.subject), onclick: move |event| { event.stop_propagation(); props.on_forward.call(i) },
                                        crate::icons::Glyph { icon: crate::icons::Icon::Forward } }
                                    if can_flag {
                                        button { class: if is_flagged { "ghost small icon-button msg-flag-toggle on" } else { "ghost small icon-button msg-flag-toggle" },
                                            disabled: read_disabled,
                                            title: if is_flagged { tr("取消旗标", "Unflag") } else { tr("加旗标", "Flag") },
                                            aria_label: if is_flagged { t!("取消旗标 · {}", "Unflag · {}", e.subject) } else { t!("加旗标 · {}", "Flag · {}", e.subject) },
                                            "aria-pressed": if is_flagged { "true" } else { "false" },
                                            onclick: move |event| { event.stop_propagation(); props.on_flag.call((i, !is_flagged)) },
                                            crate::icons::Glyph { icon: if is_flagged { crate::icons::Icon::FlagFilled } else { crate::icons::Icon::Flag } } }
                                    }
                                    if can_unread {
                                        button { class:"ghost small icon-button msg-unread", disabled:read_disabled,
                                            title: tr("标为未读", "Mark as unread"),
                                            aria_label: match props.origins.get(i) { Some(m) => t!("标为未读 · {}", "Mark as unread · {}", m.address), None => tr("标为未读", "Mark as unread").to_owned() },
                                            onclick: move |event| {
                                                event.stop_propagation();
                                                if let Some(key) = unread_key.clone() { place.write().keep_unread(key); }
                                                props.on_read.call((i, false))
                                            },
                                            crate::icons::Glyph { icon: crate::icons::Icon::Mail } }
                                    }
                                    if can_toggle && translated_shown.is_none() {
                                        button { class: "ghost small icon-button msg-plain",
                                            title: toggle_label, aria_label: toggle_label,
                                            "aria-pressed": if text_view { "true" } else { "false" },
                                            onclick: move |event| {
                                                event.stop_propagation();
                                                if let Some(key) = key.clone() {
                                                    let mut set = plain.write();
                                                    if !set.remove(&key) { set.insert(key); }
                                                }
                                            },
                                            crate::icons::Glyph { icon: crate::icons::Icon::PlainText } }
                                    }
                                    }
                                }
                                if is_active && let Some(card) = props.assistant.clone() {
                                    {card}
                                }
                                if let Some(t) = &translated {
                                    match &t.status {
                                        crate::translate::Status::Failed(err) => rsx! {
                                            div { class: "ai-error translate-note", role: "alert",
                                                {t!("翻译失败：{err}", "Translation failed: {err}")}
                                                if t.shown { {tr(" 已译好的部分照常显示。", " The parts already translated are shown.")} }
                                            }
                                        },
                                        _ if t.shown => rsx! {
                                            div { class: "ai-note translate-note", role: "status",
                                                crate::icons::Glyph { icon: crate::icons::Icon::Translate }
                                                if t.source_language.is_empty() {
                                                    {tr("AI 译文，可能有误。", "Translated by AI; it may contain mistakes.")}
                                                } else {
                                                    {t!("AI 译文（原文：{}），可能有误。", "Translated by AI from {}; it may contain mistakes.", crate::translate::language_name(&t.source_language))}
                                                }
                                            }
                                        },
                                        _ => rsx! {},
                                    }
                                }
                                if !e.attachments.is_empty() {
                                    crate::attachments::AttachmentList {
                                        attachments: e.attachments.clone(),
                                        message: attachment_key,
                                        dir: attachment_dir,
                                    }
                                }
                                if let Some(srcdoc) = srcdoc {
                                    crate::platform::MessageBody {
                                        srcdoc,
                                        title: t!("邮件正文：{}", "Message body: {}", e.subject),
                                        active: is_active,
                                        on_activate: move |_| if !is_active { props.on_message.call(i) },
                                    }
                                } else {
                                    pre { class: "msg-text", "{text}" }
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

/// 搜索框下的旗标筛选开关：点一下只显示加了旗标的邮件，再点一下关掉。
#[component]
pub fn FlagFilter(on: bool, disabled: bool, on_toggle: EventHandler<()>) -> Element {
    rsx! {
        div { class: "filter-bar",
            button {
                class: if on { "filter-toggle on" } else { "filter-toggle" },
                "aria-pressed": if on { "true" } else { "false" },
                aria_label: tr("只看加了旗标的邮件", "Show only flagged mail"),
                disabled,
                onclick: move |_| on_toggle.call(()),
                crate::icons::Glyph { icon: if on { crate::icons::Icon::FlagFilled } else { crate::icons::Icon::Flag } }
                span { {tr("只看旗标", "Flagged")} }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mail(from: &str, to: &str, ts: &str) -> Email {
        let raw = format!("From: {from}\r\nTo: {to}\r\nSubject: s\r\nDate: {ts}\r\n\r\nx");
        Email::parse(raw.as_bytes()).unwrap()
    }

    #[test]
    fn active_message_is_latest_from_someone_else() {
        let emails = vec![
            mail(
                "maya@example.com",
                "lin@example.com",
                "01 Mar 2026 09:00:00 +0000",
            ),
            mail(
                "lin@example.com",
                "maya@example.com",
                "02 Mar 2026 09:00:00 +0000",
            ),
        ];
        let convs = conversation::group(&emails, &["lin@example.com".into()]);
        assert_eq!(
            active_message(&convs[0], &emails, &["LIN@example.com".into()]),
            0
        );
        // 不知道自己的地址时取最近一封。
        assert_eq!(active_message(&convs[0], &emails, &[]), 1);
    }

    #[test]
    fn counterpart_names_the_other_side() {
        let me = ["lin@example.com".to_string()];
        let received = mail(
            "Maya <maya@example.com>",
            "lin@example.com",
            "01 Mar 2026 09:00:00 +0000",
        );
        assert_eq!(counterpart(&received, &me), (false, "Maya".into()));
        let sent = mail(
            "LIN@example.com",
            "Maya <maya@example.com>, lin@example.com",
            "02 Mar 2026 09:00:00 +0000",
        );
        assert_eq!(counterpart(&sent, &me), (true, "Maya".into()));
        let note = mail(
            "lin@example.com",
            "lin@example.com",
            "03 Mar 2026 09:00:00 +0000",
        );
        assert_eq!(counterpart(&note, &me), (true, "Me".into()));
    }

    fn key(id: &str) -> Option<MessageKey> {
        Some(MessageKey {
            source: 0,
            id: id.into(),
        })
    }

    #[test]
    fn timeline_resumes_in_the_same_conversation_only() {
        let mut place = TimelinePlace::default();
        assert_eq!(place.enter(key("a")), 0.0);
        place.top = 840.0;
        // 点击另一封邮件会重建界面：同一个对话接着原来的位置。
        assert_eq!(place.enter(key("a")), 840.0);
        // 换了对话从头开始，再回来也不沿用旧位置。
        assert_eq!(place.enter(key("b")), 0.0);
        assert_eq!(place.enter(key("a")), 0.0);
    }

    #[test]
    fn messages_read_to_the_bottom_are_queued_once_unless_kept_unread() {
        let mut place = TimelinePlace::default();
        let one = key("1").unwrap();
        let two = key("2").unwrap();
        // 卡片底部的可见事件可能先于时间线挂载到达，挂载时不能把它清掉。
        place.saw_bottom(key("a"), one.clone());
        place.saw_bottom(key("a"), one.clone());
        place.enter(key("a"));
        assert!(place.has_seen());
        assert_eq!(place.take_seen(), Some(one.clone()));
        assert_eq!(place.take_seen(), None);
        // 手动标回未读后，留在这个对话里时再滚到底部也不会自动标为已读。
        place.keep_unread(one.clone());
        place.saw_bottom(key("a"), one.clone());
        place.saw_bottom(key("a"), two.clone());
        assert_eq!(place.take_seen(), Some(two));
        assert!(!place.has_seen());
        // 离开后再回来，浏览到底部又会标为已读。
        place.saw_bottom(key("b"), key("3").unwrap());
        place.enter(key("a"));
        assert!(!place.has_seen());
        place.saw_bottom(key("a"), one.clone());
        assert_eq!(place.take_seen(), Some(one));
    }

    #[test]
    fn found_message_is_scrolled_to_once() {
        let mut place = TimelinePlace::default();
        assert!(!place.scroll_to_found(None));
        assert!(place.scroll_to_found(Some(3)));
        // 点其他邮件重建界面后，同一个搜索结果不再把列表拉回去。
        assert!(!place.scroll_to_found(Some(3)));
        assert!(place.scroll_to_found(Some(4)));
        // 离开搜索结果后再搜到同一封，仍然滚动过去。
        assert!(!place.scroll_to_found(None));
        assert!(place.scroll_to_found(Some(4)));
    }

    #[test]
    fn initials_and_colors_are_stable() {
        let m = Mailbox::new(Some("maya patel"), "maya@example.com");
        assert_eq!(initials(&m), "M");
        assert_eq!(avatar_color(&m), avatar_color(&m.clone()));
        assert_eq!(initials(&Mailbox::new(Some("王磊"), "w@example.cn")), "王");
    }
}
