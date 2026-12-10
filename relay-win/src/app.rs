use crate::i18n::{self, tr, Language};
use crate::backend::Backend;
use crate::db::Db;
use crate::icons::{self, Icon};
use crate::model::{is_placeholder, Message, Store, Thread, DAY_MS};
use crate::theme::{self, Palette};
use crate::{cache, notify, vault};
use chrono::{Datelike, TimeZone};
use eframe::egui::{
    self, Align, Align2, Color32, CornerRadius, FontId, Layout, Margin, RichText, Sense, Vec2,
};
use serde_json::json;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::time::{Duration, Instant};
use unicode_segmentation::UnicodeSegmentation;

const REACTIONS: [&str; 6] = ["👍", "❤️", "😂", "😮", "😢", "😡"];
const ROW_H: f32 = 62.0;
const TEXT_SCALES: [u16; 9] = [80, 85, 90, 95, 100, 110, 120, 130, 140];
const READ_ATTEMPT_LIMIT: u32 = 6;

#[derive(PartialEq)]
enum Screen {
    Login,
    Main,
}

enum Action {
    Select(String),
    Send,
    RestoreFailedDraft,
    Attach,
    React { thread: String, id: String, emoji: String, from_me: bool },
    Unsend { thread: String, id: String },
    StartEdit { id: String, text: String },
    StartReply { id: String, text: String, sender: String },
    CancelCompose,
    Mute { thread: String, muted: bool },
    DeleteThread(String),
    LoadEarlier,
    SyncOpenHistory(String),
    ResolveReactionActor(String),
    ResolveThreadAvatar(String),
    JumpToQuote { thread: String, reply: String },
    OpenUrl(String),
    SaveFile(String),
    Settings,
    Copy(String),
    CopyImage(String),
    Logout,
    Retry,
    RestoreHistory,
    ToggleTheme,
    ScrollBottom,
    ViewImage { thread: String, id: String },
    Play(String),
    Call { thread: String, video: bool },
    SendSticker { thread: String, id: String },
    MoreThreads,
}

/// Left-rail tabs, like Messenger web's sidebar (and Telegram's folders).
#[derive(Clone, PartialEq, Eq, Hash)]
enum Tab {
    Chats,
    Marketplace,
    Requests,
    Archive,
    Community(String),
}

/// Which tab a thread lives in (None = hidden: spam, disabled, ...).
fn tab_of(t: &Thread) -> Option<Tab> {
    let in_community = (17..=21).contains(&t.ttype) && !t.parent.is_empty() && t.parent != "0" && t.parent != "-1";
    if in_community {
        return Some(Tab::Community(t.parent.clone()));
    }
    if t.ttype == 5 {
        return Some(Tab::Marketplace);
    }
    match t.folder.as_str() {
        "" | "inbox" => Some(Tab::Chats),
        "requests" => Some(Tab::Requests),
        "archived" => Some(Tab::Archive),
        _ => None,
    }
}

/// What a click on a spot inside a bubble does (the bubble itself also senses clicks).
enum Hit {
    Url(String),
    Image(String),
    Play(String),
    File(String),
}

/// Full-window picture viewer with zoom, pan and previous/next.
struct Viewer {
    /// (message id, original media source) of every picture in the thread
    items: Vec<(String, String)>,
    index: usize,
    zoom: f32,
    offset: Vec2,
}

struct OutgoingFiles {
    thread: String,
    files: Vec<(PathBuf, bool)>,
}

#[derive(Default)]
struct Draft {
    text: String,
    reply: Option<(String, String, String)>,
    editing: Option<String>,
    mentions: Vec<(String, String, bool)>,
}

struct PendingSend {
    thread: String,
    tag: String,
    draft: Draft,
}

#[derive(Default)]
struct SendDrafts {
    pending: BTreeMap<u64, PendingSend>,
    failed: VecDeque<PendingSend>,
    composing: HashMap<String, Draft>,
}

struct ReadReceipt {
    target_ts: f64,
    last_id: String,
    messages: Vec<(String, String)>,
    request_id: Option<u64>,
    retry_at: Option<Instant>,
    failures: u32,
}

struct PendingSession {
    backend: Backend,
    cookies: Option<String>, // Present when the user submitted a new session.
    state: SessionVerification,
}

enum SessionVerification {
    Waiting(Instant),
    ConfirmCleanup { account: String, deadline: Instant },
}

#[derive(Default)]
struct OlderHistoryCursor {
    open_id: String,
    open_ts: i64,
    open_exhausted: bool,
    encrypted_before: i64,
}

impl OlderHistoryCursor {
    fn from_message(message: Option<&Message>) -> Self {
        let Some(message) = message else { return Self::default() };
        let ts = message.ts as i64;
        Self {
            open_id: message.id.split('#').next().unwrap_or(&message.id).to_owned(),
            open_ts: ts,
            encrypted_before: if ts > 0 { ts + 999 } else { 0 },
            ..Self::default()
        }
    }
}

const HELPER_ACCOUNT_FILES: &[&str] = &[
    "history-device.json", "wadevice.db-shm", "wadevice.db-wal", "wadevice.db-journal", "wadevice.db",
];
const HELPER_MEDIA_DIRS: &[&str] = &["media-cache", "media"];

fn helper_account_dirs() -> Vec<PathBuf> {
    let mut dirs = vec![crate::paths::helper_data_dir(), vault::data_dir()];
    #[cfg(windows)]
    if let Some(roaming) = crate::paths::roaming_helper_data_dir() {
        dirs.push(roaming);
    }
    dirs.sort_unstable();
    dirs.dedup();
    dirs
}

fn has_helper_account_data() -> std::io::Result<bool> {
    for dir in helper_account_dirs() {
        for name in HELPER_ACCOUNT_FILES {
            if dir.join(name).try_exists()? {
                return Ok(true);
            }
        }
        for name in HELPER_MEDIA_DIRS {
            match std::fs::read_dir(dir.join(name)) {
                Ok(mut entries) => {
                    if entries.next().transpose()?.is_some() {
                        return Ok(true);
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
                Err(e) => return Err(e),
            }
        }
    }
    Ok(false)
}

fn remove_account_files(dir: &std::path::Path, names: &[&str]) -> std::io::Result<()> {
    for name in names {
        match std::fs::remove_file(dir.join(name)) {
            Ok(()) => (),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

fn clear_helper_account_data(dir: &std::path::Path) -> std::io::Result<()> {
    remove_account_files(dir, HELPER_ACCOUNT_FILES)?;
    for name in HELPER_MEDIA_DIRS {
        match std::fs::remove_dir_all(dir.join(name)) {
            Ok(()) => (),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

pub struct App {
    ctx: egui::Context,
    store: Store,
    backend: Option<Backend>,
    screen: Screen,
    cookies: Option<String>,
    paste: String,
    login_status: String,
    login_rx: Option<Receiver<String>>,
    pending_session: Option<PendingSession>,
    reauth_required: bool,
    selected: Option<String>,
    input: String,
    reply: Option<(String, String, String)>,
    editing: Option<String>,
    search: String,
    tag: u64,
    last_toast: Instant,
    reconnect_at: Option<Instant>,
    pick_tx: Sender<(String, Vec<PathBuf>)>,
    pick_rx: Receiver<(String, Vec<PathBuf>)>,
    image_copy_rx: Option<Receiver<Result<image::RgbaImage, String>>>,
    image_copy_feedback: Option<(&'static str, Instant)>,
    requested: HashSet<String>,
    resolved_avatars: std::collections::HashMap<String, (String, String)>,
    avatar_attempts: std::collections::HashMap<String, Instant>,
    focus_input: bool,
    pin: String,
    history_asked: bool,
    open_history_sync: std::collections::HashMap<String, String>,
    older_loading: HashSet<String>,
    /// Server pagination is independent of the oldest message revealed from SQLite.
    older_history_cursors: HashMap<String, OlderHistoryCursor>,
    top_scrolls: u8,
    last_top_scroll: Option<Instant>,
    was_at_chat_top: bool,
    next_inbox_history_check: Instant,
    inbox_history_attempts: std::collections::HashMap<String, (f64, Instant)>,
    // The original top row and the last observed first row while history is being prepended.
    history_anchor: Option<(String, String, String)>,
    scroll_to_message: Option<(String, Align)>,
    quote_highlight: Option<(String, Instant)>,
    pending_quote: Option<(String, Message)>,
    more_threads_asked: bool,
    backend_started: Instant,
    dark: bool,
    scroll_bottom: bool,
    seen_len: usize,
    /// threads already checked for old attachment messages that lack their picture
    repaired: HashSet<String>,
    viewer: Option<Viewer>,
    tab: Tab,
    emoji_open: bool,
    sticker_open: bool,
    /// failed connection attempts in a row (drives the retry delay)
    retry: u32,
    last_title: String,
    settings_open: bool,
    text_scale: u16,
    cache_mb: u64,
    cache_used: u64,
    cache_checked: Instant,
    memory_checked: Instant,
    autostart: bool,
    send_drafts: SendDrafts,
    /// when the oldest not yet shown notification arrived (a burst is collected into one toast)
    pending_since: Option<Instant>,
    /// measured height of each message row (by id -> (layout signature, height, media_ready)), so rows
    /// far outside the window can be skipped while invalidating when text/media/link/grouping changes
    row_heights: std::collections::HashMap<String, (u64, f32, bool)>,
    /// last incoming message id acknowledged to server per thread (so arriving history re-syncs E2EE receipts)
    last_read_msg_id: std::collections::HashMap<String, String>,
    read_receipts: HashMap<String, ReadReceipt>,
    read_request_id: u64,
    /// per chat: is the view parked at the newest message (then it follows new/growing content)
    stuck_bottom: std::collections::HashMap<String, bool>,
    /// message hits for the text in the search box: (thread, text, time)
    search_hits: Vec<(String, String, f64)>,
    search_for: String,
    /// files waiting for "send?" confirmation: (path, temporary copy to delete afterwards)
    outgoing: Option<OutgoingFiles>,
    #[cfg(windows)]
    paste_down: bool,
    #[cfg(target_os = "macos")]
    paste_monitor: Option<crate::paste::PasteMonitor>,
    tray: Option<tray_icon::TrayIcon>,
    #[cfg(windows)]
    hwnd: Option<isize>,
    /// closing the window keeps the program running in the tray
    tray_on: bool,
    sidebar_w: f32,
    unread_only: bool,
    unread_list_members: HashSet<String>,
    mention_idx: usize,
    mention_at: Option<usize>,
    mention_dismissed_at: Option<usize>,
    /// `(user_id, inserted_name, is_everyone)` picked from the @mention popup for the current draft
    draft_mentions: Vec<(String, String, bool)>,
    /// Right-click context menu on the message input: `(click_pos, sel_min_char, sel_max_char, can_paste)`
    composer_menu: Option<(egui::Pos2, usize, usize, bool)>,
}

fn now_ms() -> u128 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0)
}

/// Local time zone offset, looked up at most once a minute (asking Windows for it is slow and a
/// chat with hundreds of messages needs it several times per message on every frame).
fn local_offset() -> chrono::FixedOffset {
    use std::sync::Mutex;
    static CACHE: Mutex<Option<(std::time::Instant, i32)>> = Mutex::new(None);
    let mut g = CACHE.lock().unwrap();
    let secs = match *g {
        Some((at, s)) if at.elapsed() < Duration::from_secs(60) => s,
        _ => {
            let s = chrono::Local::now().offset().local_minus_utc();
            *g = Some((std::time::Instant::now(), s));
            s
        }
    };
    chrono::FixedOffset::east_opt(secs).unwrap_or_else(|| chrono::FixedOffset::east_opt(0).unwrap())
}

fn local(ts: f64) -> Option<chrono::DateTime<chrono::FixedOffset>> {
    local_offset().timestamp_millis_opt(ts as i64).single()
}

fn hhmm(ts: f64) -> String {
    local(ts).map(|t| t.format("%H:%M").to_string()).unwrap_or_default()
}

/// Chat-list time: today HH:MM, within a week the weekday, otherwise dd/mm.
fn list_time(ts: f64) -> String {
    let Some(t) = local(ts) else { return String::new() };
    let now = chrono::Local::now();
    let days = (now.date_naive() - t.date_naive()).num_days();
    if days <= 0 {
        t.format("%H:%M").to_string()
    } else if days < 7 {
        i18n::text(["CN", "T2", "T3", "T4", "T5", "T6", "T7"], ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"])[t.weekday().num_days_from_sunday() as usize].to_string()
    } else {
        t.format("%d/%m").to_string()
    }
}

fn day_label(ts: f64) -> String {
    let Some(t) = local(ts) else { return String::new() };
    let days = (chrono::Local::now().date_naive() - t.date_naive()).num_days();
    match days {
        0 => tr!("Hôm nay", "Today").into(),
        1 => tr!("Hôm qua", "Yesterday").into(),
        _ => t.format("%d/%m/%Y").to_string(),
    }
}

fn media_uri(r: &str) -> String {
    crate::cache::image_uri(r)
}

/// One toast for a batch of (thread, chat name, text): a single message as it is, several in the
/// same chat as a count plus the latest text, several chats as a short summary.
fn summarize_notifications(batch: &[(String, String, String)]) -> (String, String, String) {
    let mut threads: Vec<(&str, &str)> = Vec::new(); // (thread, name) in order of first message
    for (th, name, _) in batch {
        if !threads.iter().any(|(t, _)| t == th) {
            threads.push((th.as_str(), name.as_str()));
        }
    }
    let (last_th, last_name, last_text) = batch.last().map(|(a, b, c)| (a.as_str(), b.as_str(), c.as_str())).unwrap_or(("", "", ""));
    if batch.len() == 1 {
        return (last_name.to_string(), last_text.to_string(), last_th.to_string());
    }
    if threads.len() == 1 {
        return (last_name.to_string(), tr!("{} tin nhắn mới · {}", "{} new messages · {}"; batch.len(), last_text), last_th.to_string());
    }
    let names: Vec<&str> = threads.iter().take(3).map(|(_, n)| *n).collect();
    let more = threads.len().saturating_sub(3);
    let from = if more > 0 { tr!("{} và {} cuộc trò chuyện khác", "{} and {} other conversations"; names.join(", "), more) } else { names.join(", ") };
    ("Russenger".to_string(), tr!("{} tin nhắn mới từ {} cuộc trò chuyện: {}", "{} new messages from {} conversations: {}"; batch.len(), threads.len(), from), "summary".to_string())
}

fn typing_label(store: &Store, thread: &Thread, ctx: &egui::Context) -> Option<String> {
    let senders = store.typing.get(&thread.id)?;
    let next_expiry = senders.values().min()?;
    ctx.request_repaint_after(next_expiry.saturating_duration_since(Instant::now()));

    let mut names: Vec<_> = senders.keys().filter_map(|id| store.typing_name(thread, id)).collect();
    names.sort_unstable();
    let unknown = senders.len() - names.len();
    if names.is_empty() {
        return Some(if unknown == 1 {
            tr!("Có người đang nhập…", "Someone is typing…").to_owned()
        } else {
            tr!("{unknown} người đang nhập…", "{unknown} people are typing…";)
        });
    }
    if unknown > 0 {
        let listed = names.join(", ");
        return Some(if unknown == 1 {
            tr!("{listed} và 1 người khác đang nhập…", "{listed} and 1 other are typing…";)
        } else {
            tr!("{listed} và {unknown} người khác đang nhập…", "{listed} and {unknown} others are typing…";)
        });
    }
    let (last, others) = names.split_last()?;
    Some(if others.is_empty() {
        tr!("{last} đang nhập…", "{last} is typing…";)
    } else {
        tr!("{} và {last} đang nhập…", "{} and {last} are typing…"; others.join(", "))
    })
}

/// The part of a message around the first match of `q`, for a search result line.
fn around(text: &str, q: &str) -> String {
    let lt = text.to_lowercase();
    let Some(i) = lt.find(&q.to_lowercase()) else { return text.to_string() };
    let chars: Vec<char> = text.chars().collect();
    let start = lt[..i].chars().count().saturating_sub(12).min(chars.len());
    let s: String = chars[start..].iter().collect();
    if start > 0 { format!("…{s}") } else { s }
}

fn fmt_bytes(b: u64) -> String {
    if b >= 1 << 30 {
        format!("{:.1} GB", b as f64 / (1u64 << 30) as f64)
    } else {
        format!("{:.0} MB", b as f64 / (1u64 << 20) as f64)
    }
}

/// Truncate `text` with an ellipsis so it fits `max_w` (binary search on char count).
fn fit_text(ui: &egui::Ui, text: &str, font: &FontId, max_w: f32) -> String {
    let width = |s: &str| ui.painter().layout_no_wrap(s.to_string(), font.clone(), Color32::WHITE).size().x;
    let line: String = text.lines().next().unwrap_or("").to_string();
    if width(&line) <= max_w {
        return line;
    }
    let chars: Vec<char> = line.chars().collect();
    let (mut lo, mut hi) = (0usize, chars.len());
    while lo < hi {
        let mid = (lo + hi + 1) / 2;
        let s: String = chars[..mid].iter().collect::<String>() + "…";
        if width(&s) <= max_w {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    chars[..lo].iter().collect::<String>() + "…"
}

fn chat_preview_text(snippet: &str) -> &str {
    let line = snippet.lines().next().unwrap_or("");
    let content = line.rsplit_once(": ").map_or(line, |(_, content)| content);
    match content {
        "📷 Photo" | "📷 Ảnh" => tr!("Ảnh", "Photo"),
        "🎬 Video" => "Video",
        _ => line,
    }
}

fn preview_excerpt(text: &str, limit: usize) -> &str {
    text.grapheme_indices(true).nth(limit).map_or(text, |(end, _)| &text[..end])
}

fn word_slices<'a>(s: &'a str) -> Vec<&'a str> {
    let mut out = Vec::new();
    let mut start = 0;
    let mut seen_space = false;
    for (i, ch) in s.char_indices() {
        if ch.is_whitespace() {
            seen_space = true;
        } else if seen_space {
            out.push(&s[start..i]);
            start = i;
            seen_space = false;
        }
    }
    if start < s.len() {
        out.push(&s[start..]);
    }
    out
}

fn draw_emoji_text(ui: &mut egui::Ui, text: &str, font: FontId, color: Color32, emoji_size: f32, selectable: bool) {
    let avail_w = ui.available_width().max(1.0);
    if !crate::emoji::contains_emoji(text) {
        let mut job = egui::text::LayoutJob::simple(text.to_owned(), font, color, avail_w);
        job.halign = Align::LEFT;
        let galley = ui.fonts(|f| f.layout_job(job));
        let width = galley.size().x.ceil().min(avail_w).max(1.0);
        ui.allocate_ui_with_layout(Vec2::new(width, 0.0), Layout::top_down(Align::Min), |ui| {
            ui.add(egui::Label::new(galley).selectable(selectable));
        });
        return;
    }

    enum InlineRun<'a> {
        Text(&'a str),
        Emoji(&'a str),
    }

    struct VisualLine<'a> {
        runs: Vec<InlineRun<'a>>,
        width: f32,
    }

    let measure_text = |piece: &str| -> f32 {
        ui.fonts(|f| f.layout_no_wrap(piece.to_owned(), font.clone(), color).size().x)
    };
    let row_h = ui.fonts(|f| f.row_height(&font));
    let base_ptr = text.as_ptr() as usize;
    let mut lines: Vec<VisualLine<'_>> = Vec::new();

    for raw_para in text.split('\n') {
        let para = raw_para.strip_suffix('\r').unwrap_or(raw_para);
        if para.is_empty() {
            lines.push(VisualLine { runs: Vec::new(), width: 0.0 });
            continue;
        }
        let mut cur = VisualLine { runs: Vec::new(), width: 0.0 };
        for segment in crate::emoji::split(para) {
            match segment {
                crate::emoji::Seg::Emoji(emoji) => {
                    if !cur.runs.is_empty() && cur.width + emoji_size > avail_w {
                        lines.push(cur);
                        cur = VisualLine { runs: Vec::new(), width: 0.0 };
                    }
                    cur.runs.push(InlineRun::Emoji(emoji));
                    cur.width += emoji_size;
                }
                crate::emoji::Seg::Text(chunk) => {
                    for word in word_slices(chunk) {
                        let w = measure_text(word);
                        if !cur.runs.is_empty() && cur.width + w > avail_w {
                            lines.push(cur);
                            cur = VisualLine { runs: Vec::new(), width: 0.0 };
                        }
                        if let Some(InlineRun::Text(prev)) = cur.runs.last_mut() {
                            let prev_start = prev.as_ptr() as usize - base_ptr;
                            let word_end = (word.as_ptr() as usize - base_ptr) + word.len();
                            if prev_start + prev.len() == word.as_ptr() as usize - base_ptr {
                                *prev = &text[prev_start..word_end];
                                cur.width = (cur.width + w).min(avail_w);
                                continue;
                            }
                        }
                        cur.runs.push(InlineRun::Text(word));
                        cur.width = (cur.width + w).min(avail_w);
                    }
                }
            }
        }
        lines.push(cur);
    }

    let block_width = lines.iter().map(|l| l.width.ceil()).fold(1.0_f32, f32::max).min(avail_w);
    ui.allocate_ui_with_layout(Vec2::new(block_width, 0.0), Layout::top_down(Align::Min), |ui| {
        ui.spacing_mut().item_spacing = Vec2::new(0.0, 2.0);
        for line in lines {
            if line.runs.is_empty() {
                ui.add_space(row_h);
                continue;
            }
            if let [InlineRun::Text(only)] = line.runs.as_slice() {
                let mut job = egui::text::LayoutJob::simple((*only).to_owned(), font.clone(), color, block_width);
                job.halign = Align::LEFT;
                let galley = ui.fonts(|f| f.layout_job(job));
                ui.add(egui::Label::new(galley).selectable(selectable));
                continue;
            }
            let has_emoji = line.runs.iter().any(|r| matches!(r, InlineRun::Emoji(_)));
            let line_h = if has_emoji { emoji_size.max(row_h) } else { row_h };
            ui.allocate_ui_with_layout(Vec2::new(block_width, line_h), Layout::left_to_right(Align::Center), |ui| {
                ui.spacing_mut().item_spacing = Vec2::ZERO;
                for run in line.runs {
                    match run {
                        InlineRun::Text(piece) => {
                            let mut job = egui::text::LayoutJob::simple(piece.to_owned(), font.clone(), color, block_width);
                            job.halign = Align::LEFT;
                            let galley = ui.fonts(|f| f.layout_job(job));
                            ui.add(egui::Label::new(galley).selectable(selectable));
                        }
                        InlineRun::Emoji(emoji) => {
                            ui.add(egui::Image::new(crate::emoji::uri(emoji))
                                .fit_to_exact_size(Vec2::splat(emoji_size))
                                .alt_text(emoji));
                        }
                    }
                }
            });
        }
    });
}

fn paint_chat_preview(ui: &egui::Ui, origin: egui::Pos2, snippet: &str, max_width: f32, color: Color32) {
    let preview = chat_preview_text(snippet);
    let translated;
    let text = if i18n::current() == Language::English {
        if let Some(body) = preview.strip_prefix("Bạn: ") {
            translated = format!("You: {body}");
            &translated
        } else {
            preview
        }
    } else {
        preview
    };
    paint_preview_line(ui, origin, text, max_width, theme::body(ui, 13.5), color);
}

fn paint_preview_line(ui: &egui::Ui, origin: egui::Pos2, text: &str, max_width: f32, font: FontId, color: Color32) {
    use crate::emoji::Seg;

    if max_width <= 0.0 {
        return;
    }
    let painter = ui.painter();
    let measure = |text: &str| painter.layout_no_wrap(text.to_owned(), font.clone(), color).size().x;
    let emoji_size = 14.0 * theme::text_scale(ui);
    let runs: Vec<_> = crate::emoji::split(text).into_iter().map(|segment| {
        let width = match segment {
            Seg::Text(text) => measure(text),
            Seg::Emoji(_) => emoji_size,
        };
        (segment, width)
    }).collect();
    let truncated = runs.iter().map(|(_, width)| width).sum::<f32>() > max_width;
    let ellipsis_width = if truncated { measure("…") } else { 0.0 };
    let mut offset = 0.0;
    for (run, width) in runs {
        let cursor = origin + Vec2::new(offset, 0.0);
        if truncated && offset + width + ellipsis_width > max_width {
            let last = match run {
                Seg::Text(text) => fit_text(ui, &format!("{text}…"), &font, max_width - offset),
                Seg::Emoji(_) => "…".to_owned(),
            };
            painter.text(cursor, Align2::LEFT_TOP, last, font, color);
            break;
        }
        match run {
            Seg::Text(text) => { painter.text(cursor, Align2::LEFT_TOP, text, font.clone(), color); }
            Seg::Emoji(emoji) => {
                let image_rect = egui::Rect::from_min_size(cursor + Vec2::new(0.0, 1.0), Vec2::splat(emoji_size));
                let image = egui::Image::new(crate::emoji::uri(emoji)).fit_to_exact_size(image_rect.size());
                match image.load_for_size(ui.ctx(), image_rect.size()) {
                    Ok(egui::load::TexturePoll::Ready { texture }) => egui::Image::from_texture(texture).paint_at(ui, image_rect),
                    Ok(egui::load::TexturePoll::Pending { .. }) => {}
                    Err(_) => { painter.text(image_rect.center(), Align2::CENTER_CENTER, "•", font.clone(), color); }
                }
            }
        }
        offset += width;
    }
}

fn center_square_uv(size: Vec2) -> egui::Rect {
    if size.x > size.y && size.x > 0.0 {
        let pad = (1.0 - size.y / size.x) * 0.5;
        egui::Rect::from_min_max(egui::pos2(pad, 0.0), egui::pos2(1.0 - pad, 1.0))
    } else if size.y > size.x && size.y > 0.0 {
        let pad = (1.0 - size.x / size.y) * 0.5;
        egui::Rect::from_min_max(egui::pos2(0.0, pad), egui::pos2(1.0, 1.0 - pad))
    } else {
        egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0))
    }
}

fn fit_within(raw: Vec2, max_size: Vec2) -> Vec2 {
    if raw.x <= 0.0 || raw.y <= 0.0 {
        return Vec2::splat(1.0);
    }
    let scale = (max_size.x / raw.x).min(max_size.y / raw.y).min(1.0);
    (raw * scale).max(Vec2::splat(1.0))
}

/// Draw the first usable image, or a stable initials badge while pictures load.
fn avatar<'a>(
    ui: &mut egui::Ui,
    sources: impl IntoIterator<Item = &'a str>,
    name: &str,
    key: &str,
    size: f32,
) -> bool {
    let (rect, _) = ui.allocate_exact_size(Vec2::splat(size), Sense::hover());
    let mut pending = false;
    for source in sources.into_iter().filter(|source| !source.is_empty()) {
        let uri = crate::cache::image_uri(source);
        match ctx_texture(ui, &uri, size) {
            Ok(egui::load::TexturePoll::Ready { texture }) => {
                egui::Image::from_texture(texture)
                    .uv(center_square_uv(texture.size))
                    .maintain_aspect_ratio(false)
                    .corner_radius(CornerRadius::same((size / 2.0).round() as u8))
                    .paint_at(ui, rect);
                return true;
            }
            Ok(egui::load::TexturePoll::Pending { .. }) => pending = true,
            Err(_) => {}
        }
    }
    ui.painter().circle_filled(rect.center(), size / 2.0, theme::avatar_color(key));
    let ch = name.chars().find(|c| c.is_alphanumeric()).map(|c| c.to_uppercase().to_string()).unwrap_or_else(|| "?".into());
    ui.painter().text(rect.center(), Align2::CENTER_CENTER, ch, egui::FontId::new(size * 0.42, egui::FontFamily::Name("semibold".into())), Color32::WHITE);
    pending
}

fn ctx_texture(ui: &egui::Ui, uri: &str, size: f32) -> egui::load::TextureLoadResult {
    ui.ctx().try_load_texture(uri, egui::TextureOptions::LINEAR, Vec2::splat(size).into())
}

fn paint_message_time(
    ui: &egui::Ui,
    pos: egui::Pos2,
    galley: std::sync::Arc<egui::Galley>,
    color: Color32,
    status: Option<Icon>,
) {
    if let Some(icon) = status {
        let center = pos + Vec2::new(galley.size().x + 9.0, galley.size().y * 0.5);
        icons::paint(ui.painter(), icon, egui::Rect::from_center_size(center, Vec2::splat(12.0)), color);
    }
    ui.painter().galley(pos, galley, color);
}

/// `russenger --demo`: fake data for checking the layout (no backend, no database).
fn demo_store() -> Store {
    let now = now_ms() as f64;
    let mut st = Store::default();
    st.self_id = "me".into();
    st.ready = true;
    st.history_state = "none".into();
    let names = [
        ("100", "Minh Anh", "Ok, mai gặp nhé 👍", 0.0, true, false),
        ("101", "Nhóm Gia đình", "Mẹ: Cuối tuần về ăn cơm", 3_600_000.0, true, true),
        ("102", "Team Dev", "Build xong rồi, anh check giúp em", 7_200_000.0, false, false),
        ("103", "Trang", "Đã gửi một ảnh", 86_400_000.0 * 1.2, false, false),
        ("104", "Hùng Nguyễn", "Hẹn cuối tuần cafe nhé, nhớ mang theo laptop để cài lại máy giúp mình", 86_400_000.0 * 3.0, false, false),
        ("105", "Lan", "Cảm ơn bạn nhiều!", 86_400_000.0 * 12.0, false, false),
    ];
    for (id, name, snip, ago, unread, muted) in names {
        st.threads.insert(
            id.into(),
            Thread { id: id.into(), name: name.into(), snippet: snip.into(), last_activity: now - ago, unread, muted, contact: if id == "101" || id == "102" { None } else { Some(id.into()) }, ..Default::default() },
        );
        st.contacts.insert(id.into(), name.into());
    }
    // tabs: marketplace, requests, archive, two communities with channels
    let mk = |id: &str, name: &str, snip: &str, ago: f64, unread: bool, ttype: i64, parent: &str, folder: &str| Thread {
        id: id.into(),
        name: name.into(),
        snippet: snip.into(),
        last_activity: now - ago,
        unread,
        ttype,
        parent: parent.into(),
        folder: folder.into(),
        ..Default::default()
    };
    for t in [
        mk("m1", "Bán Steam Deck OLED 1TB", "Còn hàng không bạn?", 5_400_000.0, true, 5, "", "inbox"),
        mk("r1", "Người lạ", "Chào bạn, mình muốn hỏi chút", 7_200_000.0, true, 1, "", "requests"),
        mk("a1", "Nhóm cũ", "Ok hết rồi nhé", 86_400_000.0 * 40.0, false, 2, "", "archived"),
        mk("c1a", "Thông báo chung", "Nội quy cộng đồng", 600_000.0, true, 18, "c1", "inbox"),
        mk("c1b", "Hỏi đáp phần cứng", "Có ai biết cách thay keo tản nhiệt?", 1_200_000.0, true, 18, "c1", "inbox"),
        mk("c2a", "Mua bán giao lưu", "Bán máy chơi game cũ", 9_000_000.0, false, 18, "c2", "inbox"),
    ] {
        st.threads.insert(t.id.clone(), t);
    }
    st.communities.insert("c1".into(), crate::model::Community { name: "Hội PC Handheld Việt Nam".into(), members: 457, ..Default::default() });
    st.communities.insert("c2".into(), crate::model::Community { name: "Group Không Người".into(), members: 180, ..Default::default() });
    st.contacts.insert("200".into(), "Mẹ".into());
    st.contacts.insert("201".into(), "Chị Hai".into());
    let m = |id: &str, sender: &str, text: &str, ago: f64| Message { id: id.into(), sender: sender.into(), text: text.into(), ts: now - ago, ..Default::default() };
    // emoji checks: mixed text, emoji only (big, no bubble) and a sticker (no bubble)
    let emoji_mix = m("e1", "100", "Hôm nay vui quá 😄🎉 đi chơi nhé 👍", 10.0 * 60_000.0);
    let emoji_big = m("e2", "me", "😂🔥", 9.0 * 60_000.0);
    let mut sticker = m("e3", "100", "", 8.0 * 60_000.0);
    sticker.media_kind = Some("sticker".into());
    sticker.media_ref = Some("https://www.gstatic.com/webp/gallery/4.webp".into());
    let min = 60_000.0;
    let mut a = vec![
        m("a1", "100", "Chào bạn, hôm nay rảnh không?", 86_400_000.0 + 40.0 * min),
        m("a2", "me", "Rảnh nè, có chuyện gì thế?", 86_400_000.0 + 38.0 * min),
        m("a3", "100", "Mình muốn hỏi về cái app Russenger bạn đang làm", 40.0 * min),
        m("a4", "100", "Giao diện giờ trông giống Telegram luôn đó", 39.0 * min),
        m("a5", "100", "Đẹp ghê 😄", 38.5 * min),
        m("a6", "me", "Cảm ơn! Vẫn đang chỉnh thêm vài chỗ", 20.0 * min),
        m("a7", "me", "Bong bóng gộp theo người gửi, có chip ngày ở trên", 19.0 * min),
        m("a8", "100", "Ok, mai gặp nhé 👍", 2.0 * min),
    ];
    a[7].reply_text = Some(a[4].text.clone());
    a[7].reply_id = Some(a[4].id.clone());
    // a shared-link card
    let mut card = m("a12", "100", "https://www.example.com/bai-viet", 120_000.0);
    card.link = Some(crate::model::LinkPreview {
        title: "Bài viết mẫu về Russenger".into(),
        description: "Mô tả ngắn của trang được chia sẻ, hiển thị bên dưới tiêu đề.".into(),
        source: "example.com".into(),
        url: "https://www.example.com/bai-viet".into(),
        image: "https://www.gstatic.com/webp/gallery/2.jpg".into(),
        ..Default::default()
    });
    // image checks: a remote URL and a local file
    let mut img_url = m("a9", "100", "[Photo]", 90_000.0);
    img_url.text = String::new();
    img_url.media_kind = Some("image".into());
    img_url.media_ref = Some("https://www.gstatic.com/webp/gallery/1.jpg".into());
    let mut img_file = m("a10", "me", "", 60_000.0);
    img_file.media_kind = Some("image".into());
    img_file.media_ref = Some(vault::data_dir().join("icon.png").to_string_lossy().into_owned());
    let mut img_file2 = m("a11", "100", "", 30_000.0);
    img_file2.media_kind = Some("image".into());
    img_file2.media_ref = img_file.media_ref.clone();
    a.push(emoji_mix);
    a.push(emoji_big);
    a.push(sticker);
    a[1].reactions = vec![("100".into(), "❤️".into())];
    if !std::env::args().any(|x| x == "--demo-emoji") {
        a.push(img_url);
        a.push(img_file);
        a.push(img_file2);
        a.push(card);
    } else {
        // a video with its preview picture
        let mut video = m("a13", "100", "", 10_000.0);
        video.media_kind = Some("video".into());
        video.media_ref = img_file.media_ref.clone();
        st.media.insert("a13~t".into(), ("thumb".into(), "https://www.gstatic.com/webp/gallery/1.jpg".into()));
        a.push(video);
    }
    a[5].reactions = vec![("100".into(), "❤".into())];
    a[2].reactions = vec![("me".into(), "👍".into()), ("100".into(), "👍".into())];
    st.messages.insert("100".into(), a);
    st.messages.insert(
        "101".into(),
        vec![m("b1", "200", "Cuối tuần về ăn cơm nhé con", 90.0 * min), m("b2", "201", "Em nhớ mang theo cháu", 88.0 * min), m("b3", "201", "Chị làm món cá kho", 87.0 * min), m("b4", "me", "Dạ con về", 60.0 * min)],
    );
    st
}

fn rail_item_bg(ui: &egui::Ui, rect: egui::Rect, resp: &egui::Response, selected: bool, p: &Palette) {
    let t = ui.ctx().animate_bool_with_time(resp.id, resp.hovered(), 0.1);
    let fill = if selected { p.accent.gamma_multiply(0.18) } else { p.row_hover.gamma_multiply(t) };
    ui.painter().rect_filled(rect.shrink2(Vec2::new(6.0, 1.0)), CornerRadius::same(10), fill);
}

/// Small unread counter at the top-right corner of a rail item.
fn rail_badge(ui: &egui::Ui, rect: egui::Rect, n: usize, p: &Palette) {
    if n == 0 {
        return;
    }
    let text = if n > 99 { "99+".to_string() } else { n.to_string() };
    let g = ui.painter().layout_no_wrap(text, theme::semibold(ui, 10.0), Color32::WHITE);
    let size = Vec2::new((g.size().x + 10.0).max(18.0), (g.size().y + 2.0).max(17.0));
    let r = egui::Rect::from_min_size(egui::pos2(rect.right() - size.x - 6.0, rect.top() + 3.0), size);
    ui.painter().rect_filled(r, CornerRadius::same(9), p.unread);
    ui.painter().galley(r.center() - g.size() / 2.0, g, Color32::WHITE);
}

/// Centered pill that hugs its text (date separators, system messages).
fn chip(ui: &mut egui::Ui, text: &str, fill: Color32) {
    let g = ui.painter().layout(text.to_string(), theme::body(ui, 12.0), Color32::WHITE, (ui.available_width() - 60.0).max(80.0));
    let size = g.size() + Vec2::new(20.0, 6.0);
    let (rect, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), size.y), Sense::hover());
    let r = egui::Rect::from_center_size(rect.center(), size);
    ui.painter().rect_filled(r, CornerRadius::same(12), fill);
    ui.painter().galley(r.min + Vec2::new(10.0, 3.0), g, Color32::WHITE);
}

#[derive(Clone)]
struct MentionCandidate {
    id: String,
    name: String,
    subtitle: String,
    is_everyone: bool,
}

/// Folds Vietnamese diacritics + case so typing `@hien` matches `Nguyễn Văn Nhật Hiền`.
fn fold_vi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        for lc in ch.to_lowercase() {
            let mapped = match lc {
                'à' | 'á' | 'ả' | 'ã' | 'ạ' | 'ă' | 'ằ' | 'ắ' | 'ẳ' | 'ẵ' | 'ặ' | 'â' | 'ầ' | 'ấ' | 'ẩ' | 'ẫ' | 'ậ' => 'a',
                'đ' => 'd',
                'è' | 'é' | 'ẻ' | 'ẽ' | 'ẹ' | 'ê' | 'ề' | 'ế' | 'ể' | 'ễ' | 'ệ' => 'e',
                'ì' | 'í' | 'ỉ' | 'ĩ' | 'ị' => 'i',
                'ò' | 'ó' | 'ỏ' | 'õ' | 'ọ' | 'ô' | 'ồ' | 'ố' | 'ổ' | 'ỗ' | 'ộ' | 'ơ' | 'ờ' | 'ớ' | 'ở' | 'ỡ' | 'ợ' => 'o',
                'ù' | 'ú' | 'ủ' | 'ũ' | 'ụ' | 'ư' | 'ừ' | 'ứ' | 'ử' | 'ữ' | 'ự' => 'u',
                'ỳ' | 'ý' | 'ỷ' | 'ỹ' | 'ỵ' => 'y',
                c => c,
            };
            out.push(mapped);
        }
    }
    out
}

/// Finds an active `@query` right before `cursor_chars` on the current line:
/// returns `(at_char_idx, at_byte_idx, cursor_byte_idx, query)`.
fn active_mention_query(text: &str, cursor_chars: usize) -> Option<(usize, usize, usize, String)> {
    let chars: Vec<(usize, char)> = text.char_indices().collect();
    let cur = cursor_chars.min(chars.len());
    if cur == 0 {
        return None;
    }
    let cursor_byte = if cur < chars.len() { chars[cur].0 } else { text.len() };
    let mut i = cur;
    while i > 0 {
        i -= 1;
        let (byte_pos, ch) = chars[i];
        if ch == '\n' || ch == '\r' || ch == '\t' {
            return None;
        }
        if ch == '@' {
            let valid_before = if i == 0 {
                true
            } else {
                let prev = chars[i - 1].1;
                prev.is_whitespace() || matches!(prev, '(' | '[' | '{' | '"' | '\'' | ',')
            };
            if !valid_before {
                return None;
            }
            let query = &text[byte_pos + ch.len_utf8()..cursor_byte];
            if query.starts_with(char::is_whitespace) {
                return None;
            }
            let q_chars = query.chars().count();
            let spaces = query.chars().filter(|&c| c == ' ').count();
            if q_chars > 28 || spaces > 3 {
                return None;
            }
            return Some((i, byte_pos, cursor_byte, query.to_string()));
        }
    }
    None
}

fn match_mention_tier(name: &str, nick: Option<&str>, q_fold: &str) -> Option<u8> {
    if q_fold.is_empty() {
        return Some(0);
    }
    let nf = fold_vi(name);
    let kf = nick.map(fold_vi);
    if nf.split_whitespace().any(|w| w.starts_with(q_fold))
        || kf.as_deref().map(|k| k.split_whitespace().any(|w| w.starts_with(q_fold))).unwrap_or(false)
    {
        return Some(1);
    }
    if nf.starts_with(q_fold) || kf.as_deref().map(|k| k.starts_with(q_fold)).unwrap_or(false) {
        return Some(2);
    }
    if nf.contains(q_fold) || kf.as_deref().map(|k| k.contains(q_fold)).unwrap_or(false) {
        return Some(3);
    }
    None
}

fn char_to_byte(text: &str, char_idx: usize) -> usize {
    text.char_indices().nth(char_idx).map(|(b, _)| b).unwrap_or(text.len())
}

struct RowMeta {
    first: bool,
    last: bool,
    new_day: bool,
}

/// Group consecutive messages: same sender, same day, < 5 min apart, not system.
fn row_metas(msgs: &[Message]) -> Vec<RowMeta> {
    let same = |a: &Message, b: &Message| {
        !a.system
            && !b.system
            && a.sender == b.sender
            && (b.ts - a.ts).abs() < 300_000.0
            && local(a.ts).map(|t| t.date_naive()) == local(b.ts).map(|t| t.date_naive())
    };
    let mut v = Vec::with_capacity(msgs.len());
    for i in 0..msgs.len() {
        let grouped_prev = i > 0 && same(&msgs[i - 1], &msgs[i]);
        let grouped_next = i + 1 < msgs.len() && same(&msgs[i], &msgs[i + 1]);
        let new_day = i == 0 || local(msgs[i - 1].ts).map(|t| t.date_naive()) != local(msgs[i].ts).map(|t| t.date_naive());
        v.push(RowMeta { first: !grouped_prev, last: !grouped_next, new_day });
    }
    v
}

impl App {
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        let db = Db::open().ok();
        let language = db.as_ref().and_then(|db| db.get_setting("language"));
        i18n::set(Language::from_code(language.as_deref().unwrap_or("vi")));
        let dark = db.as_ref().and_then(|d| d.get_setting("theme")).map(|t| t != "light").unwrap_or(true);
        theme::apply(&cc.egui_ctx, dark);
        let text_scale = db
            .as_ref()
            .and_then(|d| d.get_setting("text_scale"))
            .and_then(|value| value.parse().ok())
            .filter(|value| TEXT_SCALES.contains(value))
            .unwrap_or(100);
        theme::set_text_scale(&cc.egui_ctx, f32::from(text_scale) / 100.0);
        let cache_mb: u64 = db.as_ref().and_then(|d| d.get_setting("cache_mb")).and_then(|v| v.parse().ok()).unwrap_or(1024);
        crate::cache::init(&cc.egui_ctx, cache_mb);
        let db_tray = db.as_ref().and_then(|d| d.get_setting("tray")).map(|v| v != "off").unwrap_or(true);
        let sidebar_w: f32 = db
            .as_ref()
            .and_then(|d| d.get_setting("sidebar_w"))
            .and_then(|v| v.parse::<f32>().ok())
            .unwrap_or(330.0)
            .clamp(260.0, 520.0);

        let demo = std::env::args().any(|a| a == "--demo");
        let reauth_required = !demo && db.as_ref().and_then(|db| db.get_setting("reauth_required")).as_deref() == Some("on");
        let (pick_tx, pick_rx) = channel();

        let mut app = App {
            ctx: cc.egui_ctx.clone(),
            store: if demo { demo_store() } else { Store::with_db(db) },
            backend: None,
            screen: Screen::Login,
            cookies: if demo { None } else { vault::load_cookies() },
            paste: String::new(),
            login_status: String::new(),
            login_rx: None,
            pending_session: None,
            reauth_required,
            selected: None,
            input: String::new(),
            reply: None,
            editing: None,
            search: String::new(),
            tag: 0,
            last_toast: Instant::now() - Duration::from_secs(60),
            reconnect_at: None,
            pick_tx,
            pick_rx,
            image_copy_rx: None,
            image_copy_feedback: None,
            requested: HashSet::new(),
            resolved_avatars: Default::default(),
            avatar_attempts: Default::default(),
            focus_input: false,
            pin: String::new(),
            history_asked: false,
            open_history_sync: Default::default(),
            older_loading: Default::default(),
            older_history_cursors: Default::default(),
            top_scrolls: 0,
            last_top_scroll: None,
            was_at_chat_top: false,
            next_inbox_history_check: Instant::now(),
            inbox_history_attempts: Default::default(),
            history_anchor: None,
            scroll_to_message: None,
            quote_highlight: None,
            pending_quote: None,
            more_threads_asked: false,
            backend_started: Instant::now(),
            dark,
            scroll_bottom: false,
            seen_len: 0,
            repaired: HashSet::new(),
            viewer: None,
            tab: Tab::Chats,
            emoji_open: false,
            sticker_open: false,
            retry: 0,
            last_title: String::new(),
            settings_open: false,
            text_scale,
            cache_mb,
            cache_used: 0,
            cache_checked: Instant::now(),
            memory_checked: Instant::now(),
            autostart: notify::autostart_enabled(),
            send_drafts: Default::default(),
            pending_since: None,
            row_heights: Default::default(),
            last_read_msg_id: Default::default(),
            read_receipts: Default::default(),
            read_request_id: 0,
            stuck_bottom: Default::default(),
            search_hits: Vec::new(),
            search_for: String::new(),
            outgoing: None,
            #[cfg(windows)]
            paste_down: false,
            #[cfg(target_os = "macos")]
            paste_monitor: crate::paste::PasteMonitor::install(cc.egui_ctx.clone()),
            tray: None,
            #[cfg(windows)]
            hwnd: None,
            tray_on: db_tray,
            sidebar_w,
            unread_only: false,
            unread_list_members: HashSet::new(),
            mention_idx: 0,
            mention_at: None,
            mention_dismissed_at: None,
            draft_mentions: Vec::new(),
            composer_menu: None,
        };
        {
            // a slow heartbeat so messages are still handled (and toasts shown) while the window is
            // hidden in the tray
            let c = cc.egui_ctx.clone();
            std::thread::spawn(move || loop {
                std::thread::sleep(Duration::from_millis(1000));
                if crate::tray::PARKED.load(std::sync::atomic::Ordering::Relaxed) {
                    c.request_repaint();
                }
            });
        }
        if !demo {
            #[cfg(target_os = "macos")]
            notify::initialize(&cc.egui_ctx);
            notify::watch_open_requests(cc.egui_ctx.clone());
        }
        #[cfg(windows)]
        {
            use raw_window_handle::{HasWindowHandle, RawWindowHandle};
            app.hwnd = cc.window_handle().ok().and_then(|h| match h.as_raw() {
                RawWindowHandle::Win32(w) => Some(w.hwnd.get()),
                _ => None,
            });
            if let Some(h) = app.hwnd {
                crate::tray::set_window_icons(h);
            }
            if let (Some(h), false) = (app.hwnd, demo) {
                app.tray = crate::tray::create(h);
            }
        }
        #[cfg(target_os = "macos")]
        if !demo {
            app.tray = crate::tray::create(cc.egui_ctx.clone());
        }
        if demo {
            app.screen = Screen::Main;
            app.selected = Some("100".into());
            if std::env::args().any(|a| a == "--demo-community") {
                app.tab = Tab::Community("c1".into());
                app.selected = None;
            }
            if std::env::args().any(|a| a == "--demo-viewer") {
                app.handle(Action::ViewImage { thread: "100".into(), id: "a10".into() });
            }
        } else if app.cookies.is_some() {
            app.screen = Screen::Main;
            #[cfg(target_os = "macos")]
            notify::enable_notifications();
            app.start_backend();
        } else if app.reauth_required {
            app.screen = Screen::Main;
        }
        app
    }

    fn start_backend(&mut self) {
        let Some(cookies) = self.cookies.clone() else { return };
        if self.pending_session.is_some() {
            return;
        }
        self.reset_backend_state();
        if let Err(e) = self.verify_session(&cookies, false) {
            self.store.last_error = Some(tr!("Không chạy được relay-helper: {e}", "Could not start the relay helper: {e}";));
        }
    }

    fn reset_backend_state(&mut self) {
        self.recover_interrupted_sends();
        self.retry_interrupted_reads();
        self.backend = None; // drop kills the old helper
        self.store.ready = false;
        self.store.exited = false;
        self.store.need_login = false;
        self.store.last_error = None;
        self.reconnect_at = None;
        self.history_asked = false;
        self.open_history_sync.clear();
        self.older_loading.clear();
        self.inbox_history_attempts.clear();
        self.history_anchor = None;
        self.more_threads_asked = false;
        self.backend_started = Instant::now();
        self.store.history_state.clear();
        self.store.typing.clear();
        self.last_read_msg_id.clear();
    }

    fn verify_session(&mut self, cookies: &str, interactive: bool) -> std::io::Result<()> {
        let c = self.ctx.clone();
        let mut backend = Backend::spawn(move || c.request_repaint())?;
        backend.verify_session(cookies)?;
        self.pending_session = Some(PendingSession {
            backend,
            cookies: interactive.then(|| cookies.to_owned()),
            state: SessionVerification::Waiting(Instant::now() + Duration::from_secs(50)),
        });
        Ok(())
    }

    /// Ask for older chats, starting after the oldest regular chat stored here.
    fn ask_more_threads(&mut self) {
        let oldest = self
            .store
            .threads
            .values()
            .filter(|t| !t.id.starts_with("e:") && tab_of(t) == Some(Tab::Chats) && t.last_activity > 0.0)
            .min_by(|a, b| a.last_activity.total_cmp(&b.last_activity))
            .map(|t| (t.id.clone(), t.last_activity as i64));
        let mut cmd = json!({"cmd": "loadMoreThreads"});
        if let Some((id, ts)) = oldest {
            if let Ok(k) = id.parse::<i64>() {
                cmd["refKey"] = json!(k);
                cmd["refTs"] = json!(ts);
            }
        }
        self.send_cmd(cmd);
    }

    fn send_cmd(&mut self, v: serde_json::Value) {
        let _ = self.dispatch_cmd(v);
    }

    fn dispatch_cmd(&mut self, v: serde_json::Value) -> std::io::Result<()> {
        self.backend.as_mut()
            .ok_or_else(|| std::io::Error::from(std::io::ErrorKind::NotConnected))?
            .send(v)
    }

    fn spawn_login_window(&mut self) {
        let exe = crate::paths::sibling_executable("russenger-login");
        let Some(exe) = exe.filter(|p| p.exists()) else {
            self.login_status = tr!("Không tìm thấy russenger-login cạnh ứng dụng.", "The Russenger login helper could not be found.").into();
            return;
        };
        let (tx, rx) = channel();
        let ctx = self.ctx.clone();
        std::thread::spawn(move || {
            let out = Command::new(exe).env(i18n::ENV, i18n::current().code())
                .stdin(Stdio::null()).stderr(Stdio::null()).output();
            let text = out.ok().map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string()).unwrap_or_default();
            let _ = tx.send(text);
            ctx.request_repaint();
        });
        self.login_rx = Some(rx);
        self.login_status = tr!("Đang chờ bạn đăng nhập trong cửa sổ Facebook…", "Waiting for you to sign in to Facebook…").into();
    }

    fn finish_login(&mut self, cookies: String) {
        if self.pending_session.is_some() || self.backend.is_some() {
            return;
        }
        match self.verify_session(&cookies, true) {
            Ok(()) => self.login_status = tr!("Đang xác minh phiên Facebook…", "Verifying the Facebook session…").into(),
            Err(e) => self.login_status = tr!("Không chạy được relay-helper: {e}", "Could not start the relay helper: {e}";),
        }
    }

    fn pump_session_verification(&mut self) {
        let Some(pending) = &self.pending_session else { return };
        let deadline = match pending.state {
            SessionVerification::Waiting(deadline) => deadline,
            SessionVerification::ConfirmCleanup { deadline, .. } => {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    self.pending_session = None;
                    self.report_verification_failure(true, false);
                } else {
                    self.ctx.request_repaint_after(remaining);
                }
                return;
            }
        };
        let deadline = deadline.saturating_duration_since(Instant::now());
        let event = loop {
            match pending.backend.events.try_recv() {
                Ok(event) if matches!(event["type"].as_str(), Some("sessionVerified" | "needLogin" | "error" | "exited")) => break event,
                Ok(_) => continue,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => break json!({"type": "exited"}),
                Err(_) if deadline.is_zero() => break json!({"type": "exited"}),
                Err(_) => {
                    self.ctx.request_repaint_after(deadline);
                    return;
                }
            }
        };
        let mut pending = self.pending_session.take().unwrap();
        let interactive = pending.cookies.is_some();
        let account = event["account"].as_str().and_then(|value| {
            value.parse::<i64>().ok().filter(|id| *id > 0).map(|id| (value, id))
        });
        let (Some("sessionVerified"), Some((account, verified_id))) = (event["type"].as_str(), account) else {
            self.report_verification_failure(interactive, event["type"] == "needLogin");
            return;
        };

        if self.store.db.is_none() {
            self.store.db = Db::open().ok();
        }
        let Some(db) = &self.store.db else {
            self.login_storage_error();
            return;
        };
        let Ok(saved) = db.account() else {
            self.login_storage_error();
            return;
        };
        let saved = saved.and_then(|id| id.parse::<i64>().ok()).filter(|id| *id > 0);
        let switching = saved.is_some_and(|id| id != verified_id);
        if switching && (self.reauth_required || !interactive) {
            if !interactive {
                self.require_login();
            }
            self.login_status = tr!("Hãy đăng nhập lại bằng cùng tài khoản Facebook.", "Sign in again with the same Facebook account.").into();
            return;
        }
        if saved.is_none() {
            let (Ok(has_chats), Ok(has_devices)) = (db.has_account_data(), has_helper_account_data()) else {
                self.login_storage_error();
                return;
            };
            if has_chats || has_devices {
                if interactive && !self.reauth_required {
                    pending.state = SessionVerification::ConfirmCleanup {
                        account: account.to_owned(),
                        deadline: Instant::now() + Duration::from_secs(120),
                    };
                    self.pending_session = Some(pending);
                    self.login_status = tr!("Không xác định được tài khoản của dữ liệu đã lưu. Bạn có thể xóa dữ liệu này để đăng nhập.", "The saved data has no account association. You can clear it to sign in.").into();
                    self.ctx.request_repaint_after(Duration::from_secs(120));
                } else {
                    if !interactive {
                        self.require_login();
                    }
                    self.login_status = tr!("Không xác định được tài khoản của dữ liệu đã lưu. Hãy đăng xuất để chọn cách tiếp tục.", "The saved data has no account association. Sign out to choose how to proceed.").into();
                }
                return;
            }
        }
        self.activate_verified_session(pending, account, switching);
    }

    fn confirm_unlinked_login(&mut self) {
        let Some(pending) = self.pending_session.take() else { return };
        let SessionVerification::ConfirmCleanup { account, deadline } = &pending.state else { return };
        if Instant::now() >= *deadline {
            self.report_verification_failure(true, false);
            return;
        }
        let account = account.clone();
        self.activate_verified_session(pending, &account, true);
    }

    fn report_verification_failure(&mut self, interactive: bool, rejected: bool) {
        if rejected {
            if !interactive {
                self.require_login();
            }
            self.login_status = tr!("Không xác minh được phiên Facebook. Hãy đăng nhập lại hoặc kiểm tra cookie c_user và xs.", "Facebook did not verify the session. Sign in again or check the c_user and xs cookies.").into();
        } else {
            self.login_status = tr!("Chưa xác minh được phiên Facebook. Hãy thử lại.", "Could not verify the Facebook session. Try again.").into();
            if !interactive {
                self.store.last_error = Some(self.login_status.clone());
                self.store.exited = true;
            }
        }
    }

    fn activate_verified_session(&mut self, mut pending: PendingSession, account: &str, switching: bool) {
        if !pending.backend.is_alive() {
            self.report_verification_failure(pending.cookies.is_some(), false);
            return;
        }
        if !self.prepare_verified_storage(pending.cookies.as_deref(), account, switching, vault::save_cookies) {
            self.login_storage_error();
            return;
        }
        if let Some(cookies) = pending.cookies {
            self.reset_backend_state();
            self.cookies = Some(cookies);
        }
        if pending.backend.activate_session(account).is_err() {
            self.login_status = tr!("Không kết nối được với relay-helper. Hãy thử lại.", "Could not connect to the relay helper. Try again.").into();
            self.store.last_error = Some(self.login_status.clone());
            self.store.exited = true;
            return;
        }
        self.backend = Some(pending.backend);
        self.backend_started = Instant::now();
        self.store.last_error = None;
        self.paste.clear();
        self.login_status.clear();
        self.screen = Screen::Main;
        #[cfg(target_os = "macos")]
        notify::enable_notifications();
    }

    fn prepare_verified_storage(
        &mut self,
        cookies: Option<&str>,
        account: &str,
        switching: bool,
        save_cookies: impl FnOnce(&str) -> bool,
    ) -> bool {
        // Saving a new credential can fail, for example if Keychain access is declined.
        // Stage it before deleting any account history. On restart the DB owner still
        // rejects credentials for a different account until cleanup has completed.
        if cookies.is_some_and(|value| !save_cookies(value)) {
            return false;
        }
        let prepared = (!switching || self.wipe_account_data().is_ok())
            && self.store.db.as_ref().is_some_and(|db| db.set_account(account).is_ok());
        if !prepared && cookies.is_some() && !self.cookies.as_deref().is_some_and(vault::save_cookies) {
            vault::clear_cookies();
        }
        prepared
    }

    fn login_storage_error(&mut self) {
        self.login_status = tr!("Không thể cập nhật dữ liệu tài khoản trên thiết bị. Hãy thử lại.", "Could not update this device’s account data. Try again.").into();
        self.store.last_error = Some(self.login_status.clone());
    }

    /// Delete everything stored for the previous account (messages, keys, pictures).
    fn wipe_account_data(&mut self) -> std::io::Result<()> {
        notify::clear_notifications();
        self.backend = None; // stops the helper so its files can be removed
        let d = vault::data_dir();
        // the Windows call window's browser profile holds the old account's Facebook session
        let _ = std::fs::remove_dir_all(d.join("webview-call"));
        cache::clear_account(|| {
            for dir in helper_account_dirs() {
                clear_helper_account_data(&dir)?;
            }
            Ok(())
        })?;
        self.store = Store::with_db(None); // closes relay.db
        let cleared = remove_account_files(&d, &["relay.db-shm", "relay.db-wal", "relay.db-journal", "relay.db"]);
        self.store = Store::with_db(Db::open().ok());
        cleared?;
        if let Some(db) = &self.store.db {
            db.set_setting("language", i18n::current().code());
        }
        self.clear_account_composer_state();
        if let Some(outgoing) = self.outgoing.take() {
            for (path, temporary) in outgoing.files {
                if temporary {
                    let _ = std::fs::remove_file(path);
                }
            }
        }
        (self.pick_tx, self.pick_rx) = channel();
        self.image_copy_rx = None;
        self.image_copy_feedback = None;
        self.requested.clear();
        self.resolved_avatars.clear();
        self.avatar_attempts.clear();
        self.selected = None;
        self.viewer = None;
        self.pin.clear();
        self.repaired.clear();
        self.search.clear();
        self.search_hits.clear();
        self.search_for.clear();
        self.unread_list_members.clear();
        self.row_heights.clear();
        self.stuck_bottom.clear();
        self.pending_since = None;
        self.open_history_sync.clear();
        self.older_loading.clear();
        self.older_history_cursors.clear();
        self.inbox_history_attempts.clear();
        self.history_anchor = None;
        self.scroll_to_message = None;
        self.quote_highlight = None;
        self.pending_quote = None;
        self.tab = Tab::Chats;
        Ok(())
    }

    fn logout(&mut self) {
        notify::clear_notifications();
        self.store.notifications.clear();
        self.store.typing.clear();
        // the sign-in window's browser profile keeps Facebook's own cookies; drop them so the next
        // sign-in really asks which account
        for dir in ["webview", "webview-call"] {
            let _ = std::fs::remove_dir_all(vault::data_dir().join(dir));
        }
        vault::clear_cookies();
        self.set_reauth_required(false);
        self.cookies = None;
        self.reset_backend_state();
        self.pending_session = None;
        self.selected = None;
        self.screen = Screen::Login;
        self.login_status = tr!("Đã đăng xuất. Đăng nhập lại cùng tài khoản thì tin nhắn đã lưu vẫn còn; đổi tài khoản sẽ xóa dữ liệu cũ.", "Signed out. Sign in with the same account to keep saved messages. Switching accounts clears the old data.").into();
    }

    fn set_reauth_required(&mut self, required: bool) {
        self.reauth_required = required;
        if let Some(db) = &self.store.db {
            db.set_setting("reauth_required", if required { "on" } else { "off" });
        }
    }

    fn require_login(&mut self) {
        self.recover_interrupted_sends();
        self.retry_interrupted_reads();
        self.set_reauth_required(true);
        vault::clear_cookies();
        self.cookies = None;
        self.backend = None;
        self.reconnect_at = None;
        self.retry = 0;
        self.login_status.clear();
        self.store.need_login = false;
        self.store.ready = false;
        self.store.exited = false;
    }

    fn pump_events(&mut self) {
        let mut evs = Vec::new();
        if let Some(b) = self.backend.as_ref() {
            while let Ok(ev) = b.events.try_recv() {
                evs.push(ev);
            }
        }
        let mut became_ready = false;
        if !evs.is_empty() {
            became_ready = evs.iter().any(|ev| ev.get("type").and_then(|v| v.as_str()) == Some("ready"));
            if let Some(db) = &self.store.db {
                db.begin();
            }
            for ev in &evs {
                if ev["type"] == "avatarResolved" {
                    if let (Some(thread), Some(source), Some(image)) =
                        (ev["thread"].as_str(), ev["source"].as_str(), ev["image"].as_str())
                    {
                        self.resolved_avatars.insert(thread.to_owned(), (source.to_owned(), image.to_owned()));
                    }
                } else if ev["type"] == "quoteFetched" {
                    let matches = self.pending_quote.as_ref().is_some_and(|(thread, reply)| {
                        ev["thread"].as_str() == Some(thread.as_str()) && ev["id"].as_str() == reply.reply_id.as_deref()
                    });
                    if matches {
                        if let Some((thread, reply)) = self.pending_quote.take() {
                            if !self.jump_to_quote(&thread, &reply) {
                                self.store.last_error = Some(tr!("Tin nhắn gốc chưa có trong lịch sử đã tải.", "The original message is outside the available history.").into());
                            }
                        }
                    }
                } else if ev["type"] == "openHistorySync" {
                    if let (Some(thread), Some(state)) = (ev["thread"].as_str(), ev["state"].as_str()) {
                        if ev["older"].as_bool().unwrap_or(false) {
                            self.older_loading.remove(thread);
                            let cursor = self.older_history_cursors.entry(thread.to_owned()).or_default();
                            if let (Some(id), Some(ts)) = (ev["beforeId"].as_str(), ev["beforeTs"].as_i64()) {
                                id.clone_into(&mut cursor.open_id);
                                cursor.open_ts = ts;
                            }
                            if state == "exhausted" {
                                if thread.starts_with("e:") {
                                    cursor.open_exhausted = true;
                                } else {
                                    self.store.history_done.insert(thread.to_owned());
                                }
                            }
                            continue;
                        }
                        self.open_history_sync.insert(thread.to_owned(), state.to_owned());
                        if let Some(db) = &self.store.db {
                            let key = format!("open_history_cursor/{thread}");
                            let cursor = match (ev["beforeId"].as_str(), ev["beforeTs"].as_i64()) {
                                (Some(id), Some(ts)) => json!({"beforeId": id, "beforeTs": ts}).to_string(),
                                _ => String::new(),
                            };
                            db.set_setting(&key, &cursor);
                        }
                    }
                } else {
                    if ev["type"] == "historyPage" && ev["older"].as_bool() != Some(false) {
                        if let Some(thread) = ev["thread"].as_str() {
                            self.older_loading.remove(thread);
                            if let Some(before) = ev["before"].as_i64().filter(|before| *before > 0) {
                                let cursor = self.older_history_cursors.entry(thread.to_owned()).or_default();
                                cursor.encrypted_before = before;
                            }
                        }
                    }
                    self.store.apply(ev);
                    match ev["type"].as_str() {
                        Some("sent" | "sendFailed") => {
                            if let Some(tag) = ev["clientTag"].as_str() {
                                self.finish_send(tag, ev["type"] == "sent");
                            }
                        }
                        Some("readResult") => self.finish_read_receipt(ev),
                        Some("e2eeConnected") => self.reset_read_backoff(true),
                        Some("exited") => {
                            self.recover_interrupted_sends();
                            self.retry_interrupted_reads();
                        }
                        _ => {}
                    }
                }
            }
            if let Some(db) = &self.store.db {
                db.commit();
            }
            if self.unread_list_members.iter().any(|id| !self.store.threads.contains_key(id)) {
                self.unread_list_members = self.unread_list_members.drain()
                    .map(|id| self.store.canonical_thread(&id))
                    .filter(|id| self.store.threads.contains_key(id))
                    .collect();
            }
            if let Some(sel) = self.selected.clone() {
                let canon = self.store.canonical_thread(&sel);
                if canon != sel {
                    self.store.ensure_loaded(&canon);
                    self.selected = Some(canon);
                }
            }
        }
        if became_ready && !self.store.need_login {
            self.reset_read_backoff(false);
            if self.reauth_required {
                self.set_reauth_required(false);
                self.login_status.clear();
            }
            if let Some(th) = self.selected.clone() {
                self.request_refresh(&th);
            }
        }
        if self.store.need_login {
            self.require_login();
        } else if self.store.exited && self.reconnect_at.is_none() && self.cookies.is_some() {
            // the helper is one-shot: respawn it, waiting longer after every failed attempt
            let wait = if self.store.ready { 3 } else { (10u64 << self.retry.min(5)).min(300) };
            if !self.store.ready {
                self.retry += 1;
            }
            self.reconnect_at = Some(Instant::now() + Duration::from_secs(wait));
        }
        if self.store.ready {
            self.retry = 0;
        }
        if let Some(at) = self.reconnect_at {
            if Instant::now() >= at {
                self.start_backend();
            } else {
                self.ctx.request_repaint_after(at - Instant::now());
            }
        }
    }

    fn pump_login(&mut self) {
        if let Some(rx) = &self.login_rx {
            if let Ok(text) = rx.try_recv() {
                self.login_rx = None;
                if text.is_empty() {
                    self.login_status = tr!("Cửa sổ đăng nhập đã đóng mà chưa đăng nhập.", "The sign-in window closed before you signed in.").into();
                } else {
                    self.finish_login(text);
                }
            }
        }
        while let Ok((thread, paths)) = self.pick_rx.try_recv() {
            if self.screen == Screen::Main && self.outgoing.is_none() {
                self.outgoing = Some(OutgoingFiles {
                    thread,
                    files: paths.into_iter().map(|path| (path, false)).collect(),
                });
            }
        }
    }

    fn open_history_cursor(&self, thread: &str) -> Option<serde_json::Value> {
        let saved = self.store.db.as_ref()?.get_setting(&format!("open_history_cursor/{thread}"))?;
        let cursor: serde_json::Value = serde_json::from_str(&saved).ok()?;
        (cursor["beforeTs"].as_f64()? > now_ms() as f64 - 7.0 * DAY_MS).then_some(cursor)
    }

    fn request_refresh(&mut self, thread: &str) {
        let since_ts = if self.store.ready {
            self.store.pre_sync_max_ts.remove(thread)
        } else {
            self.store.pre_sync_max_ts.get(thread).copied()
        }
        .unwrap_or(0.0);
        if let Some(b) = &mut self.backend {
            b.refresh_thread(thread, since_ts as i64);
        }
    }

    fn check_encrypted_inbox_history(&mut self) {
        let now = Instant::now();
        if !self.store.ready || self.store.history_state != "restored" || self.backend.is_none() {
            return;
        }
        if now < self.next_inbox_history_check {
            self.ctx.request_repaint_after(self.next_inbox_history_check - now);
            return;
        }
        self.next_inbox_history_check = now + Duration::from_secs(20);
        self.ctx.request_repaint_after(Duration::from_secs(20));
        let Some(db) = &self.store.db else { return };
        let cached = db.max_message_ts_by_thread();
        let cutoff = now_ms() as f64 - 7.0 * DAY_MS;
        let mut behind: Vec<_> = self.store.threads.values().filter_map(|thread| {
            if !thread.id.starts_with("e:") || thread.last_activity < cutoff || tab_of(thread) != Some(Tab::Chats) {
                return None;
            }
            let since = cached.get(&thread.id).copied().unwrap_or(0.0);
            if since + 999.0 >= thread.last_activity {
                return None;
            }
            if self.inbox_history_attempts.get(&thread.id).is_some_and(|&(activity, last)| {
                activity == thread.last_activity && now.duration_since(last) < Duration::from_secs(120)
            }) {
                return None;
            }
            Some((thread.id.clone(), thread.last_activity, since.max(cutoff)))
        }).collect();
        behind.sort_by(|a, b| b.1.total_cmp(&a.1));
        for (id, activity, since) in behind.into_iter().take(2) {
            self.inbox_history_attempts.insert(id.clone(), (activity, now));
            if let Some(backend) = &mut self.backend {
                backend.refresh_thread(&id, since as i64);
            }
        }
    }

    fn latest_incoming_id(&self, thread: &str) -> String {
        self.store
            .messages
            .get(thread)
            .and_then(|l| {
                l.iter()
                    .rev()
                    .find(|m| !m.pending && !m.system && !self.store.self_id.is_empty() && m.sender != self.store.self_id)
                    .map(|m| m.id.split('#').next().unwrap_or(&m.id).to_string())
            })
            .unwrap_or_default()
    }

    fn mark_read(&mut self, thread: &str) {
        // A notification or an incoming message can mark a chat read before the list is drawn.
        if self.unread_only && self.tab == Tab::Chats && self.search.is_empty()
            && self.store.threads.get(thread).is_some_and(|t| t.unread && tab_of(t) == Some(Tab::Chats))
        {
            self.unread_list_members.insert(thread.to_owned());
        }
        let max_msg_ts = self.store.messages.get(thread).into_iter().flatten()
            .filter(|m| !m.pending)
            .map(|m| m.ts)
            .fold(0.0f64, f64::max);
        if let Some(t) = self.store.threads.get_mut(thread) {
            let target_ts = t.last_activity.max(max_msg_ts).max(t.read_up_to);
            if t.unread || target_ts > t.read_up_to {
                t.unread = false;
                t.read_up_to = target_ts;
                if let Some(db) = &self.store.db {
                    db.save_thread(t);
                }
            }
        }
        self.sync_read_receipt(thread);
    }

    fn sync_read_receipt(&mut self, thread: &str) {
        if !self.store.ready || self.store.exited || self.backend.is_none() {
            return;
        }
        let Some(t) = self.store.threads.get(thread) else { return };
        // An open thread can become encrypted while a receipt is pending. Wait for
        // the previous attempt to finish before dispatching one for its new ID.
        let previous_key = self.read_receipts.keys()
            .find(|key| key.as_str() != thread && self.store.canonical_thread(key) == thread)
            .cloned();
        if let Some(previous) = previous_key {
            if self.read_receipts[&previous].request_id.is_some() {
                return;
            }
            self.read_receipts.remove(&previous);
        }
        let now = Instant::now();
        if self.read_receipts.get(thread).is_some_and(|receipt| {
            receipt.failures >= READ_ATTEMPT_LIMIT && t.read_up_to > receipt.target_ts
        }) {
            self.read_receipts.remove(thread);
        }
        if self.read_receipts.get(thread).is_some_and(|receipt| {
            receipt.request_id.is_some()
                || receipt.failures >= READ_ATTEMPT_LIMIT
                || receipt.retry_at.is_some_and(|at| at > now)
        }) || self.read_receipts.values().filter(|receipt| receipt.request_id.is_some()).count() >= 5 {
            return;
        }
        if !self.read_receipts.contains_key(thread) {
            let Some(receipt) = self.prepare_read_receipt(thread, t) else { return };
            self.read_receipts.insert(thread.to_owned(), receipt);
        }
        let receipt = &self.read_receipts[thread];
        self.read_request_id += 1;
        let request_id = self.read_request_id;
        let command = json!({
            "cmd": "markReadServer",
            "requestId": request_id,
            "thread": thread,
            "messages": receipt.messages,
            "ts": receipt.target_ts as i64,
        });
        if self.dispatch_cmd(command).is_ok() {
            let receipt = self.read_receipts.get_mut(thread).unwrap();
            receipt.request_id = Some(request_id);
            receipt.retry_at = None;
        } else {
            self.schedule_read_retry(thread);
        }
    }

    fn prepare_read_receipt(&self, thread: &str, t: &Thread) -> Option<ReadReceipt> {
        let (target_ts, prev_synced) = (t.read_up_to, t.synced_read_up_to);
        if target_ts <= 0.0 {
            return None;
        }
        let mut last_in: Option<(String, String)> = None;
        let mut messages: Vec<(String, String)> = Vec::new();
        if thread.starts_with("e:") && !self.store.self_id.is_empty() {
            if let Some(list) = self.store.messages.get(thread) {
                for m in list.iter().filter(|m| !m.pending && !m.system && m.sender != self.store.self_id && m.ts <= target_ts) {
                    let base_id = m.id.split('#').next().unwrap_or(&m.id).to_owned();
                    if m.ts > prev_synced - 1000.0 && !messages.iter().any(|(id, _)| *id == base_id) {
                        messages.push((base_id.clone(), m.sender.clone()));
                    }
                    last_in = Some((base_id, m.sender.clone()));
                }
            } else if let Some(db) = self.store.db.as_ref().filter(|_| t.last_activity <= target_ts) {
                if let Some((id, sender)) = db.latest_incoming(thread, &self.store.self_id) {
                    let base_id = id.split('#').next().unwrap_or(&id).to_owned();
                    last_in = Some((base_id, sender));
                }
            }
        }
        let (last_id, last_sender) = last_in.unwrap_or_default();
        let new_id = !last_id.is_empty() && self.last_read_msg_id.get(thread) != Some(&last_id);
        if target_ts <= prev_synced && !new_id {
            return None;
        }
        if new_id && !messages.iter().any(|(id, _)| *id == last_id) {
            messages.push((last_id.clone(), last_sender));
        }
        messages.drain(..messages.len().saturating_sub(25));
        Some(ReadReceipt {
            target_ts, last_id, messages, request_id: None, retry_at: None, failures: 0,
        })
    }

    fn schedule_read_retry(&mut self, thread: &str) {
        let Some(receipt) = self.read_receipts.get_mut(thread) else { return };
        receipt.request_id = None;
        let delay = Duration::from_secs((2 << receipt.failures.min(4)).min(30));
        receipt.failures += 1;
        if receipt.failures < READ_ATTEMPT_LIMIT {
            receipt.retry_at = Some(Instant::now() + delay);
            self.ctx.request_repaint_after(delay);
        } else {
            receipt.retry_at = None;
        }
    }

    fn finish_read_receipt(&mut self, ev: &serde_json::Value) {
        let Some(request_id) = ev["requestId"].as_u64() else { return };
        let Some(key) = self.read_receipts.iter().find_map(|(thread, receipt)| {
            (receipt.request_id == Some(request_id)).then(|| thread.clone())
        }) else { return };
        if ev["ok"].as_bool() != Some(true) {
            self.schedule_read_retry(&key);
            return;
        }
        let Some(pending) = self.read_receipts.remove(&key) else { return };
        let thread = self.store.canonical_thread(&key);
        if !pending.last_id.is_empty() {
            self.last_read_msg_id.insert(thread.clone(), pending.last_id);
        }
        if let Some(t) = self.store.threads.get_mut(&thread) {
            if pending.target_ts > t.synced_read_up_to {
                t.synced_read_up_to = pending.target_ts;
                if let Some(db) = &self.store.db {
                    db.save_thread(t);
                }
            }
        }
    }

    fn retry_interrupted_reads(&mut self) {
        for receipt in self.read_receipts.values_mut() {
            receipt.request_id = None;
            receipt.retry_at = None;
            receipt.failures = 0;
        }
    }

    fn reset_read_backoff(&mut self, encrypted_only: bool) {
        for (thread, receipt) in &mut self.read_receipts {
            if receipt.request_id.is_none() && (!encrypted_only || thread.starts_with("e:")) {
                receipt.retry_at = None;
                receipt.failures = 0;
            }
        }
    }

    /// Old attachment messages saved before pictures were tracked have no picture. Ask the
    /// helper to send that stretch of history again (once per thread and session).
    fn repair_media(&mut self, th: &str) {
        if self.repaired.contains(th) || !self.store.ready {
            return;
        }
        let encrypted = th.starts_with("e:");
        if encrypted && self.store.history_state.is_empty() {
            return; // state not known yet; try again later
        }
        let Some(list) = self.store.messages.get(th) else { return };
        let idx = list.iter().rposition(|m| is_placeholder(&m.text) && m.media_ref.is_none() && !m.pending);
        let cmd = idx.and_then(|i| {
            if encrypted {
                (self.store.history_state == "restored").then(|| json!({"cmd": "loadEncryptedHistory", "thread": th, "before": list[i].ts as i64 + 1}))
            } else {
                let message = &list[i];
                let id = message.id.split('#').next().unwrap_or(&message.id);
                Some(json!({"cmd": "loadEarlier", "thread": th, "oldestId": id, "oldestTs": message.ts as i64 + 1, "fromMe": message.sender == self.store.self_id}))
            }
        });
        self.repaired.insert(th.to_string());
        if let Some(c) = cmd {
            self.send_cmd(c);
        }
    }

    fn jump_to_quote(&mut self, thread: &str, reply: &Message) -> bool {
        let Some(original) = self.store.reveal_quoted_message(thread, reply) else { return false };
        self.history_anchor = None;
        self.scroll_bottom = false;
        self.stuck_bottom.insert(thread.to_owned(), false);
        self.scroll_to_message = Some((original.clone(), Align::Center));
        self.quote_highlight = Some((original, Instant::now() + Duration::from_secs(2)));
        self.ctx.request_repaint();
        self.ctx.request_repaint_after(Duration::from_secs(2));
        true
    }

    fn history_online(&self) -> bool {
        self.store.ready && self.backend.is_some() && !self.store.exited && !self.reauth_required
    }

    fn history_request_pending(&self, thread: &str) -> bool {
        self.history_online() && (self.store.history_busy || self.older_loading.contains(thread)
            || self.open_history_sync.get(thread).is_some_and(|state| state == "running"))
    }

    fn encrypted_history_available(&self, thread: &str) -> bool {
        thread.starts_with("e:") && self.store.history_state == "restored"
    }

    fn remote_history_available(&self, thread: &str) -> bool {
        self.history_online() && !self.store.history_done.contains(thread)
            && (self.encrypted_history_available(thread)
                || !self.older_history_cursors.get(thread).is_some_and(|cursor| cursor.open_exhausted))
    }

    fn load_earlier(&mut self, thread: &str) {
        self.top_scrolls = 0;
        self.last_top_scroll = None;
        let fetch_remote = self.remote_history_available(thread) && !self.history_request_pending(thread);
        let fetch_encrypted = self.encrypted_history_available(thread);
        let oldest = self.store.oldest_loaded_message(thread).cloned();
        let added = self.store.load_cached_earlier(thread);
        let cursor = self.older_history_cursors.entry(thread.to_owned())
            .or_insert_with(|| OlderHistoryCursor::from_message(oldest.as_ref()));
        if added > 0 {
            self.ctx.request_repaint();
        }
        if let Some(message) = oldest.as_ref().filter(|_| added > 0 || fetch_remote) {
            self.history_anchor = Some((thread.to_owned(), message.id.clone(), message.id.clone()));
            self.scroll_bottom = false;
            self.stuck_bottom.insert(thread.to_owned(), false);
        }
        if !fetch_remote {
            return;
        }
        let cmd = if fetch_encrypted {
            json!({"cmd": "loadEncryptedHistory", "thread": thread, "before": cursor.encrypted_before, "window": true})
        } else {
            json!({"cmd": "syncOpenHistory", "thread": thread, "older": true, "beforeId": cursor.open_id, "beforeTs": cursor.open_ts})
        };
        if self.backend.as_mut().is_some_and(|backend| backend.send(cmd).is_ok()) {
            self.older_loading.insert(thread.to_owned());
            self.ctx.request_repaint();
        }
    }

    fn do_send(&mut self) {
        if self.reauth_required {
            return;
        }
        let text = self.input.trim().to_string();
        let Some(th) = self.selected.clone() else { return };
        if text.is_empty() {
            return;
        }
        if !self.store.ready || self.store.exited {
            self.show_send_unavailable();
            return;
        }
        if let Some(id) = &self.editing {
            if self.dispatch_cmd(json!({"cmd": "edit", "thread": th, "id": id, "text": text})).is_err() {
                self.show_send_unavailable();
                return;
            }
            self.take_draft();
            return;
        }
        self.tag += 1;
        let tag = format!("t{}-{}", now_ms(), self.tag);
        let mut cmd = json!({"cmd": "send", "thread": th, "text": text, "clientTag": tag});
        if let Some((id, _, sender)) = &self.reply {
            cmd["replyId"] = json!(id);
            cmd["replySender"] = json!(sender);
        }
        if !self.draft_mentions.is_empty() {
            let mut uniq = self.draft_mentions.clone();
            uniq.sort_by(|a, b| b.1.len().cmp(&a.1.len()));
            uniq.dedup_by(|a, b| a.0 == b.0 && a.1 == b.1 && a.2 == b.2);
            let mut byte_spans: Vec<(usize, usize, String, bool)> = Vec::new();
            for (uid, name, is_ev) in uniq {
                if name.is_empty() {
                    continue;
                }
                let token = format!("@{name}");
                let mut search_from = 0;
                while let Some(rel) = text[search_from..].find(&token) {
                    let start = search_from + rel;
                    let end = start + token.len();
                    search_from = start + 1;
                    let boundary_after = text[end..].chars().next().map(|c| !c.is_alphanumeric()).unwrap_or(true);
                    let overlaps = byte_spans.iter().any(|&(s, e, _, _)| start < e && end > s);
                    if boundary_after && !overlaps {
                        byte_spans.push((start, end, uid.clone(), is_ev));
                        search_from = end;
                    }
                }
            }
            byte_spans.sort_by_key(|s| s.0);
            if !byte_spans.is_empty() {
                let mentions_json: Vec<serde_json::Value> = byte_spans
                    .into_iter()
                    .map(|(s, e, uid, is_ev)| {
                        let offset = text[..s].encode_utf16().count();
                        let length = text[s..e].encode_utf16().count();
                        json!({
                            "id": uid,
                            "offset": offset,
                            "length": length,
                            "kind": if is_ev { "t" } else { "p" },
                        })
                    })
                    .collect();
                cmd["mentions"] = json!(mentions_json);
            }
        }
        if self.dispatch_cmd(cmd).is_err() {
            self.show_send_unavailable();
            return;
        }
        let quote = self.reply.as_ref().map(|(id, excerpt, _)| (id.as_str(), excerpt.as_str()));
        self.store.add_local_echo(&th, &tag, &text, quote);
        self.ctx.request_repaint();
        let draft = self.take_draft();
        self.send_drafts.pending.insert(self.tag, PendingSend { thread: th, tag, draft });
        self.scroll_bottom = true;
    }

    fn show_send_unavailable(&mut self) {
        self.store.last_error = Some(tr!(
            "Chưa kết nối. Bản nháp vẫn ở ô soạn tin.",
            "Disconnected. Your draft is still in the composer."
        ).into());
    }

    fn take_draft(&mut self) -> Draft {
        self.mention_dismissed_at = None;
        self.mention_at = None;
        self.composer_menu = None;
        Draft {
            text: std::mem::take(&mut self.input),
            reply: self.reply.take(),
            editing: self.editing.take(),
            mentions: std::mem::take(&mut self.draft_mentions),
        }
    }

    fn set_draft(&mut self, draft: Draft) {
        self.input = draft.text;
        self.reply = draft.reply;
        self.editing = draft.editing;
        self.draft_mentions = draft.mentions;
        self.focus_input = true;
    }

    fn composer_empty(&self) -> bool {
        self.input.is_empty() && self.reply.is_none() && self.editing.is_none()
    }

    fn restore_failed_draft(&mut self) {
        if !self.composer_empty() {
            return;
        }
        let Some(thread) = &self.selected else { return };
        if let Some(index) = self.send_drafts.failed.iter().position(|send| self.store.canonical_thread(&send.thread) == *thread) {
            if let Some(send) = self.send_drafts.failed.remove(index) {
                self.set_draft(send.draft);
            }
        }
    }

    fn finish_send(&mut self, tag: &str, sent: bool) {
        let Some(sequence) = self.send_drafts.pending.iter().find_map(|(sequence, send)| (send.tag == tag).then_some(*sequence)) else { return };
        if let Some(send) = self.send_drafts.pending.remove(&sequence) {
            if !sent {
                self.store.remove_local_echo(&send.thread, tag);
                self.send_drafts.failed.push_back(send);
                self.restore_failed_draft();
            }
        }
    }

    fn recover_interrupted_sends(&mut self) {
        let pending = std::mem::take(&mut self.send_drafts.pending);
        if pending.is_empty() {
            return;
        }
        for (_, send) in pending {
            self.store.remove_local_echo(&send.thread, &send.tag);
            self.send_drafts.failed.push_back(send);
        }
        self.store.last_error = Some(tr!(
            "Mất kết nối trước khi xác nhận gửi. Hãy kiểm tra cuộc trò chuyện trước khi gửi lại.",
            "The connection closed before delivery was confirmed. Check the chat before sending again."
        ).into());
        self.restore_failed_draft();
    }

    fn clear_account_composer_state(&mut self) {
        self.take_draft();
        self.send_drafts = SendDrafts::default();
        self.last_read_msg_id.clear();
        self.read_receipts.clear();
    }

    fn handle(&mut self, a: Action) {
        match a {
            Action::Select(raw_id) => {
                let id = self.store.canonical_thread(&raw_id);
                self.store.ensure_loaded(&id);
                self.seen_len = self.store.messages.get(&id).map(|l| l.len()).unwrap_or(0);
                if self.selected.as_deref() != Some(&id) {
                    self.row_heights.clear();
                    if let Some(previous) = self.selected.clone() {
                        let empty = self.composer_empty();
                        let draft = self.take_draft();
                        if !empty {
                            self.send_drafts.composing.insert(previous, draft);
                        }
                    } else {
                        self.take_draft();
                    }
                    let saved = self.send_drafts.composing.keys()
                        .find(|thread| self.store.canonical_thread(thread) == id)
                        .cloned();
                    if let Some(draft) = saved.and_then(|thread| self.send_drafts.composing.remove(&thread)) {
                        self.set_draft(draft);
                    }
                    self.top_scrolls = 0;
                    self.last_top_scroll = None;
                    self.was_at_chat_top = false;
                    self.history_anchor = None;
                    self.scroll_to_message = None;
                    self.pending_quote = None;
                }
                self.selected = Some(id.clone());
                self.restore_failed_draft();
                self.focus_input = true;
                if let Some(receipt) = self.read_receipts.get_mut(&id) {
                    if receipt.failures >= READ_ATTEMPT_LIMIT {
                        receipt.failures = 0;
                    }
                }
                self.request_refresh(&id);
                self.mark_read(&id);
                self.repair_media(&id);
            }
            Action::Send => self.do_send(),
            Action::RestoreFailedDraft => self.restore_failed_draft(),
            Action::Attach => {
                if let Some(th) = self.selected.clone() {
                    let tx = self.pick_tx.clone();
                    let ctx = self.ctx.clone();
                    std::thread::spawn(move || {
                        if let Some(paths) = rfd::FileDialog::new().set_title(tr!("Chọn tệp để gửi", "Choose files to send")).pick_files() {
                            let _ = tx.send((th, paths));
                            ctx.request_repaint();
                        }
                    });
                }
            }
            Action::React { thread, id, emoji, from_me } => {
                self.send_cmd(json!({"cmd": "react", "thread": thread, "id": id, "emoji": emoji, "fromMe": from_me}));
            }
            Action::Unsend { thread, id } => self.send_cmd(json!({"cmd": "unsend", "thread": thread, "id": id})),
            Action::StartEdit { id, text } => {
                self.editing = Some(id);
                self.reply = None;
                self.input = text;
                self.focus_input = true;
            }
            Action::StartReply { id, text, sender } => {
                self.reply = Some((id, text, sender));
                self.editing = None;
                self.focus_input = true;
            }
            Action::CancelCompose => {
                if self.editing.take().is_some() {
                    self.input.clear();
                    self.draft_mentions.clear();
                }
                self.reply = None;
                self.mention_dismissed_at = None;
            }
            Action::Mute { thread, muted } => {
                self.send_cmd(json!({"cmd": "mute", "thread": thread, "muted": muted}));
                if let Some(t) = self.store.threads.get_mut(&thread) {
                    t.muted = muted;
                    if let Some(db) = &self.store.db {
                        db.save_thread(t);
                    }
                }
            }
            Action::DeleteThread(th) => {
                self.send_cmd(json!({"cmd": "deleteThread", "thread": th}));
                self.store.threads.remove(&th);
                self.store.messages.remove(&th);
                if let Some(db) = &self.store.db {
                    db.delete_thread(&th);
                }
                if self.selected.as_deref() == Some(&th) {
                    self.selected = None;
                }
            }
            Action::ResolveThreadAvatar(thread) => {
                if !self.store.ready || self.backend.is_none() || self.avatar_attempts.get(&thread)
                    .is_some_and(|when| when.elapsed() < Duration::from_secs(300))
                {
                    return;
                }
                if let Some(chat) = self.store.threads.get(&thread) {
                    let contact = chat.contact.as_deref().or_else(|| chat.has_direct_type()
                        .then(|| thread.trim_start_matches("e:")));
                    let request = json!({"cmd":"resolveThreadAvatar", "thread":thread, "picture":chat.picture, "contact":contact.unwrap_or("")});
                    self.avatar_attempts.insert(thread, Instant::now());
                    self.send_cmd(request);
                }
            }
            Action::ResolveReactionActor(actor) => {
                if self.store.ready && self.backend.is_some() && actor.parse::<i64>().is_ok() && self.requested.insert(actor.clone()) {
                    self.send_cmd(json!({"cmd": "fetchContact", "id": actor}));
                }
            }
            Action::SyncOpenHistory(thread) => {
                if self.store.ready && self.backend.is_some() && !thread.starts_with("e:") {
                    self.open_history_sync.insert(thread.clone(), "running".into());
                    let mut request = self.open_history_cursor(&thread).unwrap_or_else(|| json!({}));
                    request["cmd"] = json!("syncOpenHistory");
                    request["thread"] = json!(thread);
                    self.send_cmd(request);
                }
            }
            Action::JumpToQuote { thread, reply } => {
                let Some(message) = self.store.messages.get(&thread)
                    .and_then(|list| list.iter().find(|message| message.id == reply).cloned()) else { return };
                self.pending_quote = None;
                if !self.jump_to_quote(&thread, &message) {
                    if let Some(id) = message.reply_id.as_deref().filter(|_| {
                        !thread.starts_with("e:") && message.reply_ts > 0.0 && self.store.ready && self.backend.is_some()
                    }) {
                        self.send_cmd(json!({"cmd": "fetchQuote", "thread": thread, "id": id, "ts": message.reply_ts as i64}));
                        self.pending_quote = Some((thread, message));
                    } else {
                        self.store.last_error = Some(tr!("Tin nhắn gốc chưa có trong lịch sử đã tải.", "The original message is outside the available history.").into());
                    }
                }
            }
            Action::LoadEarlier => {
                if let Some(thread) = self.selected.clone() {
                    self.load_earlier(&thread);
                }
            }
            Action::SendSticker { thread, id } => {
                let picture = self.store.stickers.iter().find(|(key, _)| key == &id).map(|(_, url)| url.as_str());
                self.send_cmd(json!({"cmd": "sendSticker", "thread": thread, "stickerId": id, "picture": picture}));
                self.scroll_bottom = true;
            }
            Action::MoreThreads => self.ask_more_threads(),
            Action::OpenUrl(t) => notify::open_url(&t),
            Action::SaveFile(src) => {
                // never run a received file: offer to save it instead
                let name = std::path::Path::new(&src).file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| tr!("tệp", "file").into());
                std::thread::spawn(move || {
                    if let Some(dest) = rfd::FileDialog::new().set_title(tr!("Lưu tệp", "Save file")).set_file_name(&name).save_file() {
                        let _ = cache::save_to(&src, &dest);
                    }
                });
            }
            Action::Settings => {
                self.settings_open = true;
                self.cache_used = cache::usage();
                self.cache_checked = Instant::now();
            }
            Action::Play(t) => notify::play(&cache::video_target(&t)),
            Action::Call { thread, video } => {
                let id = thread.trim_start_matches("e:");
                let url = format!("https://www.facebook.com/messages/t/{id}");
                let ok = self.cookies.as_deref().map(|c| notify::call(&url, video, c)).unwrap_or(false);
                if !ok {
                    let message = if cfg!(target_os = "macos") {
                        tr!("Không mở được cửa sổ gọi. Hãy kiểm tra phiên đăng nhập và bản cài Russenger.", "Could not open the call window. Check your sign-in session and Russenger installation.")
                    } else {
                        tr!("Không mở được cửa sổ gọi (chưa đăng nhập hoặc không mở được trình duyệt).", "Could not open the call window. Check your sign-in session and browser.")
                    };
                    self.store.last_error = Some(message.into());
                }
            }
            Action::ViewImage { thread, id } => {
                let items: Vec<(String, String)> = self
                    .store
                    .messages
                    .get(&thread)
                    .map(|l| {
                        l.iter()
                            .filter(|m| matches!(m.media_kind.as_deref(), Some("photo" | "image" | "gif")))
                            .filter_map(|m| m.media_ref.as_ref().map(|r| (m.id.clone(), r.clone())))
                            .collect()
                    })
                    .unwrap_or_default();
                if let Some(index) = items.iter().position(|(mid, _)| *mid == id) {
                    self.viewer = Some(Viewer { items, index, zoom: 1.0, offset: Vec2::ZERO });
                }
            }
            Action::Copy(t) => {
                self.image_copy_rx = None;
                self.image_copy_feedback = None;
                self.ctx.copy_text(t);
            }
            Action::CopyImage(source) => self.copy_image(source),
            Action::Logout => self.logout(),
            Action::Retry => self.start_backend(),
            Action::RestoreHistory => {
                let pin = std::mem::take(&mut self.pin);
                self.store.history_busy = true;
                self.store.history_error = None;
                self.send_cmd(json!({"cmd": "restoreHistory", "pin": pin}));
            }
            Action::ToggleTheme => {
                self.dark = !self.dark;
                theme::apply(&self.ctx, self.dark);
                if let Some(db) = &self.store.db {
                    db.set_setting("theme", if self.dark { "dark" } else { "light" });
                }
            }
            Action::ScrollBottom => {
                self.history_anchor = None;
                self.scroll_bottom = true;
            }
        }
    }

    // ---------- UI ----------

    fn copy_image(&mut self, source: String) {
        let loaded = [media_uri(&source), source.clone()].into_iter().find_map(|uri| {
            match self.ctx.try_load_bytes(&uri) {
                Ok(egui::load::BytesPoll::Ready { bytes, .. }) => Some(bytes),
                _ => None,
            }
        });
        let (tx, rx) = channel();
        self.image_copy_rx = Some(rx);
        self.image_copy_feedback = None;
        let ctx = self.ctx.clone();
        std::thread::spawn(move || {
            let image = loaded.as_ref().and_then(|bytes| cache::decode_image(bytes).ok())
                .map_or_else(|| cache::read_image(&source), Ok);
            let _ = tx.send(image);
            ctx.request_repaint();
        });
    }

    fn pump_image_copy(&mut self) {
        use std::sync::mpsc::TryRecvError;
        let Some(rx) = &self.image_copy_rx else { return };
        let feedback = match rx.try_recv() {
            Ok(Ok(image)) => {
                let (width, height) = image.dimensions();
                let data = arboard::ImageData { width: width as usize, height: height as usize, bytes: image.into_raw().into() };
                if arboard::Clipboard::new().and_then(|mut clipboard| clipboard.set_image(data)).is_ok() {
                    tr!("Đã sao chép ảnh", "Copied image")
                } else {
                    tr!("Không thể ghi ảnh vào clipboard", "Could not copy the image to the clipboard")
                }
            }
            Ok(Err(_)) | Err(TryRecvError::Disconnected) => tr!("Không tải được ảnh để sao chép", "Could not load the image to copy"),
            Err(TryRecvError::Empty) => return,
        };
        self.image_copy_rx = None;
        self.image_copy_feedback = Some((feedback, Instant::now() + Duration::from_secs(3)));
    }

    fn draw_image_copy_status(&self, ctx: &egui::Context) {
        let label = if self.image_copy_rx.is_some() {
            tr!("Đang sao chép ảnh…", "Copying image…")
        } else if let Some((feedback, until)) = self.image_copy_feedback {
            let now = Instant::now();
            if now >= until {
                return;
            }
            ctx.request_repaint_after(until - now);
            feedback
        } else {
            return;
        };
        egui::Area::new(egui::Id::new("image_copy_status"))
            .order(egui::Order::Tooltip)
            .anchor(Align2::CENTER_BOTTOM, Vec2::new(0.0, -62.0))
            .interactable(false)
            .show(ctx, |ui| {
                egui::Frame::popup(ui.style()).show(ui, |ui| { ui.label(label); });
            });
    }

    /// A picture on the clipboard (and no text) becomes a file waiting for "send?".
    fn paste_clipboard_image(&mut self, thread: String) {
        let Ok(mut cb) = arboard::Clipboard::new() else { return };
        if cb.get_text().map(|t| !t.is_empty()).unwrap_or(false) {
            return; // text paste is handled by the text box
        }
        let Ok(img) = cb.get_image() else { return };
        let Some(rgba) = image::RgbaImage::from_raw(img.width as u32, img.height as u32, img.bytes.into_owned()) else { return };
        let path = std::env::temp_dir().join(format!("russenger-paste-{}.png", now_ms()));
        if rgba.save(&path).is_ok() {
            self.outgoing = Some(OutgoingFiles { thread, files: vec![(path, true)] });
        }
    }

    fn draw_outgoing(&mut self, ctx: &egui::Context) {
        let Some(outgoing) = &self.outgoing else { return };
        let p = theme::palette(self.dark);
        let recipient = self.store.threads.get(&outgoing.thread).map(|thread| self.store.display_name(thread));
        let count = outgoing.files.len();
        let mut cancel = false;
        let dialog = theme::dialog(ctx, "send_files", p).show(ctx, |ui| {
            ui.set_width(420.0_f32.min(ctx.screen_rect().width() - 64.0));
            ui.spacing_mut().item_spacing.y = 10.0;
            ui.label(RichText::new(tr!("Gửi tệp đính kèm", "Send attachments")).font(theme::semibold(ui, 20.0)));
            if let Some(name) = &recipient {
                ui.label(RichText::new(tr!("Gửi đến {name}", "Sending to {name}";)).color(p.secondary));
            }
            ui.separator();
            egui::ScrollArea::vertical().auto_shrink([false, true])
                .max_height((ctx.screen_rect().height() - 245.0).max(72.0))
                .show(ui, |ui| {
                    for (path, _) in &outgoing.files {
                        let name = path.file_name().unwrap_or(path.as_os_str()).to_string_lossy();
                        egui::Frame::new().fill(p.input).corner_radius(10).inner_margin(Margin::same(10)).show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.label(RichText::new(name).strong());
                            if let Ok(meta) = path.metadata() {
                                ui.label(RichText::new(fmt_bytes(meta.len())).color(p.secondary));
                            }
                            let ext = path.extension().and_then(|ext| ext.to_str()).unwrap_or_default().to_ascii_lowercase();
                            if matches!(ext.as_str(), "png" | "jpg" | "jpeg" | "gif" | "webp") {
                                ui.add(egui::Image::new(format!("file://{}", path.to_string_lossy().replace('\\', "/")))
                                    .max_size(Vec2::new(ui.available_width(), 220.0))
                                    .corner_radius(CornerRadius::same(8)));
                            }
                        });
                    }
                });
            ui.separator();
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let send_label = if count == 1 {
                    tr!("Gửi 1 tệp", "Send 1 file").to_owned()
                } else {
                    tr!("Gửi {count} tệp", "Send {count} files";)
                };
                let send = egui::Button::new(RichText::new(send_label).strong().color(Color32::WHITE))
                    .fill(p.bubble_out).corner_radius(8).min_size(Vec2::new(118.0, 42.0));
                let send = ui.add_enabled(recipient.is_some(), send).clicked();
                cancel = ui.add_sized([88.0, 42.0], egui::Button::new(tr!("Hủy", "Cancel")).corner_radius(8)).clicked();
                send
            }).inner
        });
        let send = dialog.inner;
        let escape = dialog.is_top_modal && ctx.input_mut(|input| input.consume_key(egui::Modifiers::NONE, egui::Key::Escape));
        if !(send || cancel || escape) {
            return;
        }
        let Some(outgoing) = self.outgoing.take() else { return };
        for (path, temp) in outgoing.files {
            if send {
                self.send_cmd(json!({"cmd": "sendMedia", "thread": outgoing.thread, "path": path.to_string_lossy(), "caption": ""}));
            }
            if temp {
                // The helper reads the file while sending.
                std::thread::spawn(move || {
                    if send {
                        std::thread::sleep(Duration::from_secs(180));
                    }
                    let _ = std::fs::remove_file(path);
                });
            }
        }
    }

    fn language_picker(&mut self, ui: &mut egui::Ui) {
        let previous = i18n::current();
        let mut language = previous;
        ui.horizontal_wrapped(|ui| {
            ui.label(tr!("Ngôn ngữ", "Language"));
            egui::ComboBox::from_id_salt("language").width(132.0)
                .selected_text(language.name())
                .show_ui(ui, |ui| {
                    for option in [Language::Vietnamese, Language::English] {
                        ui.selectable_value(&mut language, option, option.name());
                    }
                });
        });
        if language != previous {
            i18n::set(language);
            self.row_heights.clear();
            if let Some(db) = &self.store.db {
                db.set_setting("language", language.code());
            }
            if let Some(tray) = &self.tray {
                crate::tray::update_language(tray);
            }
            ui.ctx().request_repaint();
        }
    }

    fn draw_settings(&mut self, ctx: &egui::Context) {
        let p = theme::palette(self.dark);
        if self.cache_checked.elapsed() > Duration::from_secs(2) {
            self.cache_used = cache::usage();
            self.cache_checked = Instant::now();
        }
        ctx.request_repaint_after(Duration::from_secs(2));
        let old_scale = self.text_scale;
        let old_limit = self.cache_mb;
        let dialog = theme::dialog(ctx, "settings", p).show(ctx, |ui| {
            ui.set_width(440.0_f32.min(ctx.screen_rect().width() - 64.0));
            ui.spacing_mut().interact_size.y = 38.0;
            ui.spacing_mut().item_spacing.y = 8.0;
            ui.label(RichText::new(tr!("Cài đặt", "Settings")).font(theme::semibold(ui, 20.0)));
            ui.separator();
            egui::ScrollArea::vertical().auto_shrink([false, true])
                .max_height((ctx.screen_rect().height() - 175.0).max(100.0))
                .show(ui, |ui| {
                    ui.label(RichText::new(tr!("Giao diện", "Appearance")).font(theme::semibold(ui, 15.0)));
                    self.language_picker(ui);
                    ui.horizontal_wrapped(|ui| {
                        ui.label(tr!("Cỡ chữ", "Text size"));
                        egui::ComboBox::from_id_salt("text_scale").width(100.0)
                            .selected_text(format!("{}%", self.text_scale))
                            .show_ui(ui, |ui| {
                                for scale in TEXT_SCALES {
                                    ui.selectable_value(&mut self.text_scale, scale, format!("{scale}%"));
                                }
                            });
                        if ui.add_enabled(self.text_scale != 100, egui::Button::new(tr!("Mặc định", "Default"))).clicked() {
                            self.text_scale = 100;
                        }
                    });
                    ui.separator();
                    {
                        ui.label(RichText::new(tr!("Thông báo", "Notifications")).font(theme::semibold(ui, 15.0)));
                        if ui.button(tr!("Gửi thông báo thử", "Send test notification")).clicked() {
                            notify::test_notification(ctx);
                        }
                        #[cfg(target_os = "macos")]
                        let hint = tr!(
                            "Bật thông báo cho Russenger trong Cài đặt hệ thống → Thông báo.",
                            "Allow notifications for Russenger in System Settings → Notifications."
                        );
                        #[cfg(windows)]
                        let hint = tr!(
                            "Nếu không thấy thông báo, bật Russenger trong Cài đặt → Hệ thống → Thông báo.",
                            "If nothing appears, turn on Russenger in Settings → System → Notifications."
                        );
                        ui.label(RichText::new(hint).color(p.secondary));
                        ui.separator();
                    }
                    ui.label(RichText::new(tr!("Bộ nhớ đệm", "Cache")).font(theme::semibold(ui, 15.0)));
                    ui.label(RichText::new(tr!("Ảnh và video đang dùng {}", "Photos and videos use {}"; fmt_bytes(self.cache_used))).color(p.secondary));
                    ui.horizontal_wrapped(|ui| {
                        ui.label(tr!("Giới hạn", "Limit"));
                        egui::ComboBox::from_id_salt("cache_limit").width(100.0)
                            .selected_text(fmt_bytes(self.cache_mb << 20))
                            .show_ui(ui, |ui| {
                                for mb in [256u64, 512, 1024, 2048, 5120, 10240, 20480] {
                                    ui.selectable_value(&mut self.cache_mb, mb, fmt_bytes(mb << 20));
                                }
                            });
                        if ui.button(tr!("Xóa bộ nhớ đệm", "Clear cache")).clicked() {
                            cache::clear();
                            self.cache_used = cache::usage();
                        }
                    });
                    ui.label(RichText::new(tr!("Ảnh và video trong chat mã hóa có thể không tải lại được sau khi xóa bộ nhớ đệm.", "Cached photos and videos in encrypted chats may be unavailable after clearing the cache.")).color(p.secondary));
                    ui.separator();
                    ui.label(RichText::new(tr!("Khởi động và chạy nền", "Startup and background")).font(theme::semibold(ui, 15.0)));
                    if ui.checkbox(&mut self.autostart, if cfg!(windows) { tr!("Khởi động cùng Windows", "Start with Windows") } else { tr!("Mở khi đăng nhập macOS", "Open at macOS login") }).changed() {
                        notify::set_autostart(self.autostart);
                    }
                    let background_label = if cfg!(target_os = "macos") {
                        tr!("Đóng cửa sổ và giữ app chạy trên thanh menu", "Keep Russenger in the menu bar after closing the window")
                    } else {
                        tr!("Tiếp tục chạy nền khi đóng cửa sổ", "Keep running after closing the window")
                    };
                    if ui.checkbox(&mut self.tray_on, background_label).changed() {
                        if let Some(db) = &self.store.db {
                            db.set_setting("tray", if self.tray_on { "on" } else { "off" });
                        }
                    }
                });
            ui.separator();
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.add(egui::Button::new(RichText::new(tr!("Xong", "Done")).strong().color(Color32::WHITE))
                    .fill(p.bubble_out).corner_radius(8).min_size(Vec2::new(96.0, 42.0))).clicked()
            }).inner
        });
        if old_scale != self.text_scale {
            theme::set_text_scale(ctx, f32::from(self.text_scale) / 100.0);
            self.row_heights.clear();
            if let Some(db) = &self.store.db {
                db.set_setting("text_scale", &self.text_scale.to_string());
            }
            ctx.request_repaint();
        }
        if old_limit != self.cache_mb {
            cache::set_limit_mb(self.cache_mb);
            if let Some(db) = &self.store.db {
                db.set_setting("cache_mb", &self.cache_mb.to_string());
            }
            std::thread::spawn(cache::trim);
        }
        if dialog.inner || dialog.should_close() {
            self.settings_open = false;
        }
    }

    fn draw_reauth(&mut self, ctx: &egui::Context) {
        let p = theme::palette(self.dark);
        let busy = self.login_rx.is_some() || self.pending_session.is_some() || (self.backend.is_some() && !self.store.exited);
        let (sign_in, sign_out) = theme::dialog(ctx, "reauth", p).show(ctx, |ui| {
            ui.set_width(360.0_f32.min((ctx.screen_rect().width() - 64.0).max(1.0)));
            ui.spacing_mut().item_spacing.y = 10.0;
            ui.label(RichText::new(tr!("Đăng nhập lại", "Sign in again")).font(theme::semibold(ui, 20.0)).color(p.text));
            ui.label(RichText::new(tr!(
                "Phiên Facebook đã hết hạn. Đăng nhập lại để tiếp tục đồng bộ tin nhắn.",
                "Your Facebook session expired. Sign in again to resume syncing messages."
            )).font(theme::body(ui, 13.0)).color(p.secondary));
            let status = if !self.login_status.is_empty() {
                Some(self.login_status.as_str())
            } else if busy {
                Some(tr!("Đang kết nối lại…", "Reconnecting…"))
            } else if self.store.exited || (self.cookies.is_some() && self.store.last_error.is_some()) {
                Some(tr!("Chưa kết nối được. Hãy thử lại.", "Could not connect. Please try again."))
            } else {
                None
            };
            if let Some(status) = status {
                ui.label(RichText::new(status).font(theme::body(ui, 12.5)).color(p.secondary));
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let sign_in = egui::Button::new(RichText::new(tr!("Đăng nhập bằng Facebook", "Sign in with Facebook")).strong().color(Color32::WHITE))
                    .fill(p.accent).corner_radius(8).min_size(Vec2::new(160.0, 38.0));
                let sign_in = ui.add_enabled(!busy, sign_in).clicked();
                let sign_out = ui.add_enabled(!busy, egui::Button::new(tr!("Đăng xuất", "Sign out")).frame(false)).clicked();
                (sign_in, sign_out)
            }).inner
        }).inner;
        if sign_out {
            self.logout();
        } else if sign_in {
            self.backend = None;
            self.reconnect_at = None;
            self.spawn_login_window();
        }
    }

    fn draw_login(&mut self, ctx: &egui::Context) {
        let p = theme::palette(self.dark);
        egui::CentralPanel::default().frame(egui::Frame::new().fill(p.chat_bg)).show(ctx, |ui| {
            ui.vertical_centered(|ui| {
                ui.add_space((ui.available_height() * 0.16).max(30.0));
                egui::Frame::new().fill(p.sidebar).corner_radius(CornerRadius::same(14)).inner_margin(Margin::same(28)).show(ui, |ui| {
                    ui.set_width(340.0);
                    ui.vertical_centered(|ui| {
                        #[cfg(target_os = "macos")]
                        let logo = include_bytes!("../../assets/icon-macos.png").as_slice();
                        #[cfg(not(target_os = "macos"))]
                        let logo = include_bytes!("../../assets/icon-512.png").as_slice();
                        ui.add(egui::Image::from_bytes("bytes://russenger-icon.png", logo).fit_to_exact_size(Vec2::splat(84.0)));
                        ui.add_space(10.0);
                        ui.label(RichText::new("Russenger").font(theme::semibold(ui, 26.0)).color(p.text));
                        ui.label(RichText::new(if cfg!(windows) { tr!("Messenger gốc, chạy native trên Windows", "Messenger for Windows") } else { tr!("Messenger cho macOS", "Messenger for macOS") }).color(p.secondary).font(theme::body(ui, 13.0)));
                        ui.add_space(18.0);
                        let waiting = self.login_rx.is_some() || self.pending_session.is_some();
                        let btn = egui::Button::new(RichText::new(tr!("Đăng nhập bằng Facebook", "Sign in with Facebook")).font(theme::semibold(ui, 15.0)).color(Color32::WHITE))
                            .fill(p.accent)
                            .corner_radius(CornerRadius::same(10))
                            .min_size(Vec2::new(340.0, 42.0));
                        if ui.add_enabled(!waiting, btn).clicked() {
                            self.spawn_login_window();
                        }
                        if !self.login_status.is_empty() {
                            ui.add_space(8.0);
                            ui.label(RichText::new(&self.login_status).color(p.secondary).font(theme::body(ui, 12.5)));
                        }
                        if self.pending_session.as_ref().is_some_and(|pending| matches!(pending.state, SessionVerification::ConfirmCleanup { .. })) {
                            ui.horizontal(|ui| {
                                if ui.button(tr!("Xóa dữ liệu đã lưu và đăng nhập", "Clear saved data and sign in")).clicked() {
                                    self.confirm_unlinked_login();
                                }
                                if ui.button(tr!("Hủy", "Cancel")).clicked() {
                                    self.pending_session = None;
                                    self.login_status.clear();
                                }
                            });
                        }
                        ui.add_space(8.0);
                        egui::CollapsingHeader::new(RichText::new(tr!("Nâng cao: dán cookie", "Advanced: paste cookies")).color(p.secondary).font(theme::body(ui, 12.5))).show(ui, |ui| {
                            ui.add(egui::TextEdit::multiline(&mut self.paste).desired_rows(3).desired_width(330.0).password(true).hint_text("datr=…; c_user=…; xs=…"));
                            if ui.add_enabled(!waiting && !self.paste.trim().is_empty(), egui::Button::new(tr!("Dùng cookie này", "Use these cookies"))).clicked() {
                                let c = self.paste.trim().to_string();
                                self.finish_login(c);
                            }
                        });
                        ui.add_space(12.0);
                        ui.label(RichText::new(tr!("Client không chính thức (giao thức dịch ngược). Tài khoản có thể bị Meta giới hạn.", "Unofficial Messenger client. Meta may restrict your account.")).font(theme::body(ui, 11.0)).color(p.secondary));
                        self.language_picker(ui);
                    });
                });
            });
        });
    }

    fn status_text(&self) -> String {
        if let Some(e) = &self.store.last_error {
            return format!("⚠ {e}");
        }
        if self.store.ready {
            tr!("● Đã kết nối", "● Connected").into()
        } else if self.backend.is_some() {
            tr!("○ Đang kết nối…", "○ Connecting…").into()
        } else {
            tr!("○ Chưa kết nối", "○ Disconnected").into()
        }
    }

    fn tab_title(&self) -> String {
        match &self.tab {
            Tab::Chats => tr!("Chat", "Chats").into(),
            Tab::Marketplace => "Marketplace".into(),
            Tab::Requests => tr!("Tin nhắn chờ", "Message requests").into(),
            Tab::Archive => tr!("Lưu trữ", "Archived").into(),
            Tab::Community(id) => self.store.communities.get(id).map(|c| c.name.clone()).unwrap_or_else(|| tr!("Cộng đồng", "Community").into()),
        }
    }

    /// The far-left rail: Chats / Marketplace / Requests / Archive, then one entry per community.
    fn draw_rail(&mut self, ctx: &egui::Context, p: &'static Palette) {
        // unread (non-muted) threads per tab
        let mut unread: std::collections::HashMap<Tab, usize> = std::collections::HashMap::new();
        let mut community_activity: std::collections::HashMap<String, f64> = std::collections::HashMap::new();
        for t in self.store.threads.values() {
            if let Some(tab) = tab_of(t) {
                if let Tab::Community(id) = &tab {
                    let e = community_activity.entry(id.clone()).or_insert(0.0);
                    *e = e.max(t.last_activity);
                }
                if t.unread && !t.muted {
                    *unread.entry(tab).or_insert(0) += 1;
                }
            }
        }
        let mut communities: Vec<(&String, &crate::model::Community)> =
            self.store.communities.iter().filter(|(id, _)| community_activity.contains_key(*id)).collect();
        communities.sort_by(|a, b| community_activity[b.0].total_cmp(&community_activity[a.0]));

        let mut picked: Option<Tab> = None;
        egui::SidePanel::left("rail").exact_width(74.0).resizable(false).frame(egui::Frame::new().fill(p.rail)).show(ctx, |ui| {
            ui.add_space(8.0);
            egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 2.0;
                let core = [
                    (Tab::Chats, Icon::Chat, tr!("Chat", "Chats")),
                    (Tab::Marketplace, Icon::Bag, tr!("Chợ", "Marketplace")),
                    (Tab::Requests, Icon::Mail, tr!("Chờ", "Requests")),
                    (Tab::Archive, Icon::Archive, tr!("Lưu trữ", "Archived")),
                ];
                for (tab, icon, label) in core {
                    let (rect, resp) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 58.0), Sense::click());
                    let selected = self.tab == tab;
                    rail_item_bg(ui, rect, &resp, selected, p);
                    let col = if selected { p.accent } else { p.secondary };
                    let icon_rect = egui::Rect::from_center_size(egui::pos2(rect.center().x, rect.top() + 23.0), Vec2::splat(22.0));
                    icons::paint(ui.painter(), icon, icon_rect, col);
                    let font = if selected { theme::semibold(ui, 11.0) } else { theme::body(ui, 11.0) };
                    let short = fit_text(ui, label, &font, rect.width() - 8.0);
                    ui.painter().text(egui::pos2(rect.center().x, rect.top() + 45.0), Align2::CENTER_CENTER, &short, font, col);
                    if short != label {
                        resp.clone().on_hover_text(label);
                    }
                    rail_badge(ui, rect, unread.get(&tab).copied().unwrap_or(0), p);
                    if resp.clicked() {
                        picked = Some(tab);
                    }
                }
                if !communities.is_empty() {
                    ui.add_space(6.0);
                    let r = ui.allocate_space(Vec2::new(ui.available_width(), 1.0)).1;
                    ui.painter().rect_filled(r.shrink2(Vec2::new(14.0, 0.0)), 0.0, p.separator);
                    ui.add_space(4.0);
                    for (id, c) in communities {
                        let tab = Tab::Community(id.clone());
                        let (rect, resp) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 66.0), Sense::click());
                        let selected = self.tab == tab;
                        rail_item_bg(ui, rect, &resp, selected, p);
                        let av = egui::Rect::from_center_size(egui::pos2(rect.center().x, rect.top() + 25.0), Vec2::splat(34.0));
                        let mut child = ui.new_child(egui::UiBuilder::new().max_rect(av));
                        avatar(&mut child, if c.picture.is_empty() { None } else { Some(c.picture.as_str()) }, &c.name, id, 34.0);
                        let short = fit_text(ui, &c.name, &theme::body(ui, 10.5), rect.width() - 8.0);
                        ui.painter().text(egui::pos2(rect.center().x, rect.top() + 51.0), Align2::CENTER_CENTER, short, theme::body(ui, 10.5), if selected { p.accent } else { p.secondary });
                        rail_badge(ui, rect, unread.get(&tab).copied().unwrap_or(0), p);
                        resp.clone().on_hover_text(&c.name);
                        if resp.clicked() {
                            picked = Some(tab);
                        }
                    }
                }
            });
        });
        if let Some(t) = picked {
            self.tab = t;
        }
    }

    fn draw_thread_avatar(&self, ui: &mut egui::Ui, chat: &Thread, name: &str, size: f32, actions: &mut Vec<Action>) {
        let resolved = self.resolved_avatars.get(&chat.id)
            .filter(|(source, image)| source == &chat.picture && crate::cache::exists(image))
            .map(|(_, image)| image.as_str());
        let picture = (chat.picture.starts_with("https://") || chat.picture.starts_with("http://")).then_some(chat.picture.as_str());
        let contact = self.store.thread_contact_avatar(chat);
        if !avatar(ui, [resolved, picture, contact].into_iter().flatten(), name, &chat.id, size)
            && self.store.ready && self.backend.is_some()
            && self.avatar_attempts.get(&chat.id).is_none_or(|when| when.elapsed() >= Duration::from_secs(300))
        {
            actions.push(Action::ResolveThreadAvatar(chat.id.clone()));
        }
    }

    fn draw_thread_list(&mut self, ctx: &egui::Context, p: &'static Palette, actions: &mut Vec<Action>) {
        let panel = egui::SidePanel::left("threads")
            .resizable(false)
            .exact_width(self.sidebar_w)
            .show_separator_line(true)
            .frame(egui::Frame::new().fill(p.sidebar))
            .show(ctx, |ui| {
                // header: menu + search pill (Telegram-style balanced margins)
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    ui.add_space(10.0);
                    ui.menu_button(RichText::new("☰").size(18.0).color(p.secondary), |ui| {
                        ui.spacing_mut().interact_size.y = 34.0;
                        let label = if self.dark { tr!("☀ Giao diện sáng", "☀ Light appearance") } else { tr!("🌙 Giao diện tối", "🌙 Dark appearance") };
                        if ui.button(label).clicked() {
                            actions.push(Action::ToggleTheme);
                            ui.close_menu();
                        }
                        if ui.button(tr!("Cài đặt", "Settings")).clicked() {
                            actions.push(Action::Settings);
                            ui.close_menu();
                        }
                        if ui.button(tr!("Đăng xuất", "Sign out")).clicked() {
                            actions.push(Action::Logout);
                            ui.close_menu();
                        }
                    });
                    let pill_w = (ui.available_width() - 34.0).max(80.0);
                    egui::Frame::new().fill(p.input).corner_radius(CornerRadius::same(18)).inner_margin(Margin::symmetric(12, 6)).show(ui, |ui| {
                        ui.horizontal(|ui| {
                            let (rect, _) = ui.allocate_exact_size(Vec2::splat(15.0), Sense::hover());
                            icons::paint(ui.painter(), Icon::Search, rect, p.secondary);
                            ui.add(egui::TextEdit::singleline(&mut self.search).frame(false)
                                .hint_text(RichText::new(tr!("Tìm kiếm", "Search")).color(p.secondary)).desired_width((pill_w - 21.0).max(40.0)));
                        });
                    });
                });
                ui.add_space(6.0);

                // tab title / unread filter chips (for Chat tab)
                let chats_unread_n = if self.tab == Tab::Chats {
                    self.store.threads.values().filter(|t| tab_of(t) == Some(Tab::Chats) && t.unread).count()
                } else {
                    0
                };
                ui.horizontal(|ui| {
                    ui.add_space(12.0);
                    if self.tab == Tab::Chats {
                        ui.spacing_mut().item_spacing.x = 6.0;
                        let draw_chip = |ui: &mut egui::Ui, label: &str, active: bool| -> bool {
                            let font = if active { theme::semibold(ui, 12.5) } else { theme::body(ui, 12.5) };
                            let fg = if active { Color32::WHITE } else { p.secondary };
                            let g = ui.painter().layout_no_wrap(label.to_string(), font, fg);
                            let (rect, resp) = ui.allocate_exact_size(Vec2::new(g.size().x + 20.0, (g.size().y + 6.0).max(24.0)), Sense::click());
                            if resp.hovered() {
                                ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                            }
                            let fill = if active {
                                p.row_selected
                            } else if resp.hovered() {
                                p.row_hover
                            } else {
                                p.input
                            };
                            ui.painter().rect_filled(rect, CornerRadius::same(12), fill);
                            ui.painter().galley(egui::pos2(rect.center().x - g.size().x * 0.5, rect.center().y - g.size().y * 0.5), g, fg);
                            resp.clicked()
                        };
                        if draw_chip(ui, tr!("Tất cả", "All"), !self.unread_only) {
                            self.unread_only = false;
                        }
                        let unread_lbl = if chats_unread_n > 0 {
                            tr!("Chưa đọc · {chats_unread_n}", "Unread · {chats_unread_n}";)
                        } else {
                            tr!("Chưa đọc", "Unread").into()
                        };
                        if draw_chip(ui, &unread_lbl, self.unread_only) {
                            self.unread_only = !self.unread_only;
                        }
                    } else {
                        // truncated: a long community name must not force the panel wider than the user set
                        ui.add(egui::Label::new(RichText::new(self.tab_title()).font(theme::semibold(ui, 13.5)).color(p.secondary)).truncate());
                    }
                });
                ui.add_space(4.0);

                let q = self.search.to_lowercase();
                let filter_unread = q.is_empty() && self.tab == Tab::Chats && self.unread_only;
                if !filter_unread {
                    self.unread_list_members.clear();
                }
                // searching looks through every tab; otherwise only the selected one
                let mut list: Vec<&Thread> = self
                    .store
                    .threads
                    .values()
                    .filter(|t| if q.is_empty() { tab_of(t).as_ref() == Some(&self.tab) } else { tab_of(t).is_some() })
                    .filter(|t| !filter_unread || t.unread || self.unread_list_members.contains(&t.id))
                    .filter(|t| q.is_empty() || self.store.display_name(t).to_lowercase().contains(&q))
                    .collect();
                if filter_unread {
                    // Keep rows in this list even when another device marks them read.
                    for thread in list.iter().filter(|t| t.unread) {
                        if !self.unread_list_members.contains(&thread.id) {
                            self.unread_list_members.insert(thread.id.clone());
                        }
                    }
                }
                list.sort_by(|a, b| b.last_activity.total_cmp(&a.last_activity));

                let text_spacing = theme::text_scale(ui).max(1.0);
                let row_height = ROW_H * text_spacing;
                let footer_h = 24.0 * text_spacing;
                let area_h = (ui.available_height() - footer_h).max(60.0);
                // message search: needs two letters; results are listed under the chats
                let q_raw = self.search.trim().to_string();
                if q_raw.chars().count() >= 2 {
                    if self.search_for != q_raw {
                        self.search_hits = self.store.db.as_ref().map(|d| d.search_messages(&q_raw, 40)).unwrap_or_default();
                        self.search_for = q_raw.clone();
                    }
                } else if !self.search_for.is_empty() {
                    self.search_hits.clear();
                    self.search_for.clear();
                }
                let hits_h = if self.search_hits.is_empty() { 0.0 } else { (area_h * 0.5).max(140.0) };
                if list.is_empty() && filter_unread {
                    let (rect, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), (area_h - hits_h).max(60.0)), Sense::hover());
                    ui.painter().text(
                        egui::pos2(rect.center().x, rect.top() + 48.0),
                        Align2::CENTER_CENTER,
                        tr!("Không có cuộc trò chuyện chưa đọc", "No unread conversations"),
                        theme::body(ui, 13.0),
                        p.secondary,
                    );
                } else {
                egui::ScrollArea::vertical().auto_shrink([false, false]).drag_to_scroll(false).max_height((area_h - hits_h).max(60.0)).show_rows(ui, row_height, list.len(), |ui, range| {
                    ui.spacing_mut().item_spacing.y = 0.0;
                    for t in &list[range] {
                        ui.push_id(&t.id, |ui| {
                            let selected = self.selected.as_deref() == Some(&t.id);
                            let (rect, resp) = ui.allocate_exact_size(Vec2::new(ui.available_width(), row_height), Sense::click());
                            let hover_t = ui.ctx().animate_bool_with_time(resp.id, resp.hovered(), 0.1);
                            let fill = if selected { p.row_selected } else { p.row_hover.gamma_multiply(hover_t) };
                            // Telegram-style full-bleed row background edge-to-edge up to the divider
                            ui.painter().rect_filled(rect, CornerRadius::ZERO, fill);

                            let name = self.store.display_name(t);
                            let (fg, sub) = if selected { (Color32::WHITE, Color32::from_white_alpha(205)) } else { (p.text, p.secondary) };
                            let av = egui::Rect::from_min_size(egui::pos2(rect.left() + 10.0, rect.center().y - 24.0), Vec2::splat(48.0));
                            let mut child = ui.new_child(egui::UiBuilder::new().max_rect(av));
                            self.draw_thread_avatar(&mut child, t, &name, 48.0, actions);

                            let tx = av.right() + 10.0;
                            let right = rect.right() - 13.0;
                            let time = list_time(t.last_activity);
                            let time_g = ui.painter().layout_no_wrap(time, theme::body(ui, 12.0), if selected { sub } else { p.secondary });
                            let time_w = time_g.size().x;
                            let name_w = (right - tx - time_w - 8.0).max(30.0);
                            let name_fit = fit_text(ui, &name, &theme::semibold(ui, 14.5), name_w);
                            ui.painter().text(egui::pos2(tx, rect.top() + 10.0), Align2::LEFT_TOP, name_fit, theme::semibold(ui, 14.5), fg);
                            ui.painter().galley(egui::pos2(right - time_w, rect.top() + 12.0), time_g, Color32::PLACEHOLDER);

                            let badge_w = if t.unread || t.muted { 22.0 } else { 0.0 };
                            let sn_w = (right - tx - badge_w).max(30.0);
                            paint_chat_preview(ui, egui::pos2(tx, rect.top() + 33.0 * text_spacing), &t.snippet, sn_w, sub);
                            if t.unread {
                                let col = if selected { Color32::WHITE } else if t.muted { p.unread_muted } else { p.unread };
                                ui.painter().circle_filled(egui::pos2(right - 5.0, rect.top() + 42.0 * text_spacing), 5.0, col);
                            } else if t.muted {
                                let mark = egui::Rect::from_center_size(egui::pos2(right - 7.0, rect.top() + 42.0 * text_spacing), Vec2::splat(13.0));
                                icons::paint(ui.painter(), Icon::Muted, mark, sub);
                            }

                            if resp.clicked() {
                                actions.push(Action::Select(t.id.clone()));
                            }
                            resp.context_menu(|ui| {
                                let label = if t.muted { tr!("Bật thông báo", "Unmute notifications") } else { tr!("Tắt thông báo", "Mute notifications") };
                                if ui.button(label).clicked() {
                                    actions.push(Action::Mute { thread: t.id.clone(), muted: !t.muted });
                                    ui.close_menu();
                                }
                                if ui.button(RichText::new(tr!("Xóa cuộc trò chuyện", "Delete conversation")).color(p.danger)).clicked() {
                                    actions.push(Action::DeleteThread(t.id.clone()));
                                    ui.close_menu();
                                }
                            });
                        });
                    }
                });
                }
                if !self.search_hits.is_empty() {
                    ui.horizontal(|ui| {
                        ui.add_space(12.0);
                        ui.label(RichText::new(tr!("Tin nhắn", "Messages")).font(theme::semibold(ui, 13.5)).color(p.secondary));
                    });
                    egui::ScrollArea::vertical().id_salt("search_hits").auto_shrink([false, false]).max_height((hits_h - 26.0).max(40.0)).show(ui, |ui| {
                        ui.spacing_mut().item_spacing.y = 0.0;
                        for (idx, (th, text, ts)) in self.search_hits.iter().enumerate() {
                            ui.push_id((th, *ts as i64, idx), |ui| {
                                let name = self.store.threads.get(th).map(|t| self.store.display_name(t)).unwrap_or_default();
                                let (rect, resp) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 50.0 * text_spacing), Sense::click());
                                if resp.hovered() {
                                    ui.painter().rect_filled(rect, CornerRadius::ZERO, p.row_hover);
                                }
                                let (tx, right) = (rect.left() + 12.0, rect.right() - 13.0);
                                let time_g = ui.painter().layout_no_wrap(list_time(*ts), theme::body(ui, 12.0), p.secondary);
                                let time_w = time_g.size().x;
                                ui.painter().galley(egui::pos2(right - time_w, rect.top() + 10.0), time_g, Color32::PLACEHOLDER);
                                let name_fit = fit_text(ui, &name, &theme::semibold(ui, 14.0), (right - tx - time_w - 8.0).max(30.0));
                                ui.painter().text(egui::pos2(tx, rect.top() + 8.0), Align2::LEFT_TOP, name_fit, theme::semibold(ui, 14.0), p.text);
                                let snip = fit_text(ui, &around(text, &self.search_for), &theme::body(ui, 13.0), (right - tx).max(30.0));
                                ui.painter().text(egui::pos2(tx, rect.top() + 28.0 * text_spacing), Align2::LEFT_TOP, snip, theme::body(ui, 13.0), p.secondary);
                                if resp.clicked() {
                                    actions.push(Action::Select(th.clone()));
                                }
                            });
                        }
                    });
                }
                ui.horizontal(|ui| {
                    ui.add_space(10.0);
                    if !self.store.ready && self.backend.is_some() && self.store.exited && ui.small_button(tr!("Thử lại", "Retry")).clicked() {
                        actions.push(Action::Retry);
                    }
                    let status = self.status_text();
                    let status_label = egui::Label::new(RichText::new(&status).font(theme::body(ui, 11.5)).color(p.secondary)).truncate();
                    ui.add(status_label).on_hover_text(status);
                    if self.store.ready && self.search.trim().is_empty() && ui.small_button(tr!("⟳ Chat cũ hơn", "⟳ Older chats")).on_hover_text(tr!("Tải thêm các cuộc trò chuyện cũ hơn", "Load earlier conversations")).clicked() {
                        actions.push(Action::MoreThreads);
                    }
                });
            });

        // Asymmetric resize handle shifted to the right of the 1px divider ([div_x - 1, div_x + 7])
        // so it NEVER overlaps the sidebar's floating scrollbar ([div_x - 10.5, div_x - 3.5]).
        let pr = panel.response.rect;
        let div_x = pr.right();
        let mut save_w = false;
        egui::Area::new(egui::Id::new("sidebar_splitter"))
            .order(egui::Order::Foreground)
            .fixed_pos(egui::pos2(div_x - 1.0, pr.top()))
            .show(ctx, |ui| {
                let (_, resp) = ui.allocate_exact_size(Vec2::new(8.0, pr.height()), Sense::drag());
                if resp.hovered() || resp.dragged() {
                    ui.ctx().set_cursor_icon(egui::CursorIcon::ResizeHorizontal);
                }
                if resp.dragged() {
                    if let Some(pos) = ui.ctx().pointer_interact_pos() {
                        let max_w = (ui.ctx().screen_rect().width() - pr.left() - 260.0).clamp(260.0, 560.0);
                        self.sidebar_w = (pos.x - pr.left()).clamp(260.0, max_w);
                    }
                }
                if resp.drag_stopped() {
                    save_w = true;
                }
            });
        if save_w {
            if let Some(db) = &self.store.db {
                db.set_setting("sidebar_w", &format!("{:.0}", self.sidebar_w));
            }
        }
    }

    fn draw_pin_card(&mut self, ui: &mut egui::Ui, p: &'static Palette, actions: &mut Vec<Action>) {
        egui::Frame::new().fill(p.sidebar).corner_radius(CornerRadius::same(12)).inner_margin(Margin::same(12)).show(ui, |ui| {
            ui.label(RichText::new(tr!("Khôi phục lịch sử chat mã hóa", "Restore encrypted chat history")).font(theme::semibold(ui, 14.5)).color(p.text));
            ui.label(RichText::new(tr!("Nhập mã PIN 6 số của Messenger (Lưu trữ an toàn). PIN chỉ gửi đi để khôi phục, không được lưu lại.", "Enter your six-digit Messenger secure storage PIN to restore your history. Russenger does not save your PIN.")).font(theme::body(ui, 12.0)).color(p.secondary));
            if let Some(e) = &self.store.history_error {
                let mut t = e.clone();
                if let Some(n) = self.store.history_attempts {
                    t.push_str(&tr!(" · còn {n} lần thử", " · {n} attempts remaining";));
                }
                ui.label(RichText::new(t).font(theme::body(ui, 12.0)).color(p.danger));
            }
            ui.horizontal(|ui| {
                let r = ui.add(egui::TextEdit::singleline(&mut self.pin).password(true).desired_width(110.0).hint_text(tr!("6 chữ số", "6 digits")));
                self.pin.retain(|c| c.is_ascii_digit());
                self.pin.truncate(6);
                let ok = self.pin.len() == 6 && !self.store.history_busy;
                let submit = ui.add_enabled(ok, egui::Button::new(tr!("Khôi phục", "Restore")).fill(p.accent)).clicked() || (ok && r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)));
                if submit {
                    actions.push(Action::RestoreHistory);
                }
                if self.store.history_busy {
                    ui.spinner();
                }
            });
        });
        ui.add_space(6.0);
    }

    fn draw_main(&mut self, ctx: &egui::Context) {
        let p = theme::palette(self.dark);
        let mut actions: Vec<Action> = Vec::new();
        // a community that disappeared (or never had channels) falls back to Chats
        if let Tab::Community(id) = &self.tab {
            if !self.store.threads.values().any(|t| tab_of(t) == Some(Tab::Community(id.clone()))) {
                self.tab = Tab::Chats;
            }
        }
        self.draw_rail(ctx, p);
        self.draw_thread_list(ctx, p, &mut actions);

        egui::CentralPanel::default().frame(egui::Frame::new().fill(p.chat_bg)).show(ctx, |ui| {
            if self.store.history_state == "needPIN" {
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    ui.add_space(10.0);
                    ui.vertical(|ui| self.draw_pin_card(ui, p, &mut actions));
                });
            }
            let Some(th_id) = self.selected.clone() else {
                ui.centered_and_justified(|ui| {
                    egui::Frame::new().fill(p.chip).corner_radius(CornerRadius::same(14)).inner_margin(Margin::symmetric(14, 6)).show(ui, |ui| {
                        ui.label(RichText::new(tr!("Chọn một cuộc trò chuyện để bắt đầu", "Select a conversation")).font(theme::body(ui, 14.0)).color(Color32::WHITE));
                    });
                });
                return;
            };
            let Some(thread) = self.store.threads.get(&th_id).cloned() else { return };
            let name = self.store.display_name(&thread);
            let key = thread.contact.clone().unwrap_or_else(|| th_id.trim_start_matches("e:").to_string());
            let is_e2ee = th_id.starts_with("e:");

            // ----- header -----
            egui::TopBottomPanel::top("chat_header")
                .exact_height(56.0 * theme::text_scale(ui).max(1.0))
                .show_separator_line(true)
                .frame(egui::Frame::new().fill(p.sidebar).inner_margin(Margin::symmetric(14, 0)))
                .show_inside(ui, |ui| {
                    ui.horizontal_centered(|ui| {
                        // calls run in Facebook's web client (see russenger-call)
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            let can = self.cookies.is_some();
                            let video = icons::button(ui, Icon::Video, can, 19.0, p.secondary, tr!("Gọi video", "Video call"));
                            if video.clicked() {
                                actions.push(Action::Call { thread: th_id.clone(), video: true });
                            }
                            let audio = icons::button(ui, Icon::Phone, can, 18.0, p.secondary, tr!("Gọi thoại", "Voice call"));
                            if audio.clicked() {
                                actions.push(Action::Call { thread: th_id.clone(), video: false });
                            }
                            if !is_e2ee {
                                let state = self.open_history_sync.get(&th_id).map(String::as_str);
                                let label = match state {
                                    Some("running") => tr!("Đang đồng bộ…", "Syncing…"),
                                    Some("done" | "exhausted") => tr!("Đã đồng bộ 7 ngày", "Last 7 days synced"),
                                    Some("partial") => tr!("Tải tiếp lịch sử", "Continue syncing history"),
                                    Some("error") => tr!("Đồng bộ lỗi · Thử lại", "Sync failed · Retry"),
                                    Some("unavailable") => tr!("Chưa tải được lịch sử · Thử lại", "History unavailable · Retry"),
                                    _ if self.open_history_cursor(&th_id).is_some() => tr!("Tải tiếp lịch sử", "Continue syncing history"),
                                    _ => tr!("Đồng bộ 7 ngày", "Sync last 7 days"),
                                };
                                let button = egui::Button::new(RichText::new(label).font(theme::body(ui, 12.0)).color(p.secondary)).frame(false);
                                if ui.add_enabled(self.store.ready && state != Some("running") && !self.older_loading.contains(&th_id), button)
                                    .on_hover_text(tr!("Tải lại tin nhắn trong 7 ngày gần nhất", "Reload messages from the last 7 days")).clicked()
                                {
                                    actions.push(Action::SyncOpenHistory(th_id.clone()));
                                }
                            }
                            ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                                self.draw_thread_avatar(ui, &thread, &name, 38.0, &mut actions);
                                ui.vertical(|ui| {
                                    ui.spacing_mut().item_spacing.y = 1.0;
                                    ui.add_space(8.0);
                                    ui.add(egui::Label::new(RichText::new(&name).font(theme::semibold(ui, 15.0)).color(p.text)).truncate());
                                    if let Some(status) = typing_label(&self.store, &thread, ctx) {
                                        let label = egui::Label::new(RichText::new(&status).font(theme::body(ui, 12.5)).color(p.accent));
                                        ui.add(label.truncate()).on_hover_text(status);
                                    } else if self.store.presence.get(&key).copied().unwrap_or(false) {
                                        ui.label(RichText::new(tr!("đang hoạt động", "active now")).font(theme::body(ui, 12.5)).color(p.accent));
                                    } else if is_e2ee {
                                        ui.horizontal(|ui| {
                                            let (rect, _) = ui.allocate_exact_size(Vec2::splat(12.0), Sense::hover());
                                            icons::paint(ui.painter(), Icon::Lock, rect, p.secondary);
                                            ui.label(RichText::new(tr!("mã hóa đầu cuối", "end-to-end encrypted")).font(theme::body(ui, 12.5)).color(p.secondary));
                                        });
                                    } else if thread.is_group() {
                                        ui.label(RichText::new(tr!("nhóm", "group")).font(theme::body(ui, 12.5)).color(p.secondary));
                                    }
                                });
                            });
                        });
                    });
                });

            // ----- composer -----
            egui::TopBottomPanel::bottom("composer")
                .frame(egui::Frame::new().fill(p.sidebar).inner_margin(Margin::symmetric(12, 8)))
                .show_inside(ui, |ui| {
                    let failed_count = self.send_drafts.failed.iter()
                        .filter(|send| self.store.canonical_thread(&send.thread) == th_id)
                        .count();
                    if failed_count > 0 {
                        let label = tr!("Khôi phục bản nháp ({failed_count})", "Restore failed draft ({failed_count})";);
                        if ui.add_enabled(self.composer_empty(), egui::Button::new(label))
                            .on_disabled_hover_text(tr!("Hãy hoàn thành bản nháp hiện tại trước.", "Finish the current draft first."))
                            .clicked()
                        {
                            actions.push(Action::RestoreFailedDraft);
                        }
                    }
                    if let Some((_, text, sender)) = &self.reply {
                        let who = self.store.sender_name(sender);
                        self.compose_bar(ui, p, &tr!("Trả lời {who}", "Reply to {who}";), preview_excerpt(text, 90), &mut actions);
                    } else if self.editing.is_some() {
                        self.compose_bar(ui, p, tr!("Sửa tin nhắn", "Edit message"), preview_excerpt(&self.input, 90), &mut actions);
                    }
                    let height_id = ui.id().with("composer_row_height");
                    let min_row_h = (38.0 * theme::text_scale(ui).max(1.0)).round();
                    let row_height = if self.input.is_empty() {
                        min_row_h
                    } else {
                        ui.data(|data| data.get_temp::<f32>(height_id)).unwrap_or(min_row_h).max(min_row_h)
                    };
                    let row_size = Vec2::new(ui.available_width(), row_height);
                    ui.allocate_ui_with_layout(row_size, Layout::left_to_right(Align::Center), |ui| {
                        let attach = icons::composer_button(ui, Icon::Attachment, false, p, tr!("Đính kèm ảnh hoặc tệp", "Attach a photo or file"));
                        if attach.clicked() {
                            actions.push(Action::Attach);
                        }
                        // emoji picker (colour pictures; clicking one appends it to the message)
                        let eb = icons::composer_button(ui, Icon::Emoji, self.emoji_open, p, tr!("Chọn emoji", "Choose emoji"));
                        if eb.clicked() {
                            self.emoji_open = !self.emoji_open;
                            self.sticker_open = false;
                        }
                        if self.emoji_open {
                            let screen = ui.ctx().screen_rect();
                            let picker_w = 340.0_f32.min((screen.width() - 16.0).max(180.0));
                            let px = eb.rect.left().clamp(screen.left() + 8.0, (screen.right() - picker_w - 24.0).max(screen.left() + 8.0));
                            let area = egui::Area::new(egui::Id::new("emoji_picker"))
                                .order(egui::Order::Foreground)
                                .fixed_pos(egui::pos2(px, eb.rect.top() - 8.0))
                                .pivot(Align2::LEFT_BOTTOM)
                                .show(ui.ctx(), |ui| {
                                    egui::Frame::popup(ui.style()).show(ui, |ui| {
                                        ui.set_width(picker_w);
                                        egui::ScrollArea::vertical().max_height(260.0).show(ui, |ui| {
                                            ui.horizontal_wrapped(|ui| {
                                                ui.spacing_mut().item_spacing = Vec2::splat(2.0);
                                                for e in crate::emoji::PICKER.split_whitespace() {
                                                    let pic = egui::Image::new(crate::emoji::uri(e)).fit_to_exact_size(Vec2::splat(26.0)).alt_text(e.to_string());
                                                    if ui.add(egui::Button::image(pic).frame(false)).clicked() {
                                                        self.input.push_str(e);
                                                        self.focus_input = true;
                                                    }
                                                }
                                            });
                                        });
                                    });
                                });
                            // a click anywhere else closes the picker
                            if ui.ctx().input(|i| i.pointer.primary_clicked()) {
                                if let Some(pt) = ui.ctx().pointer_interact_pos() {
                                    if !area.response.rect.contains(pt) && !eb.rect.contains(pt) {
                                        self.emoji_open = false;
                                    }
                                }
                            }
                        }
                        // stickers seen in chats can be sent again (regular chats only)
                        let sb = icons::composer_button(ui, Icon::Sticker, self.sticker_open, p, tr!("Sticker gần đây", "Recent stickers"));
                        if sb.clicked() {
                            self.sticker_open = !self.sticker_open;
                            self.emoji_open = false;
                            if self.sticker_open && self.store.stickers.is_empty() {
                                // ask for this chat's recent messages again: stickers in them get noted
                                actions.push(Action::Select(th_id.clone()));
                            }
                        }
                        if self.sticker_open {
                            let screen = ui.ctx().screen_rect();
                            let picker_w = 360.0_f32.min((screen.width() - 16.0).max(180.0));
                            let px = sb.rect.left().clamp(screen.left() + 8.0, (screen.right() - picker_w - 24.0).max(screen.left() + 8.0));
                            let area = egui::Area::new(egui::Id::new("sticker_picker"))
                                .order(egui::Order::Foreground)
                                .fixed_pos(egui::pos2(px, sb.rect.top() - 8.0))
                                .pivot(Align2::LEFT_BOTTOM)
                                .show(ui.ctx(), |ui| {
                                    egui::Frame::popup(ui.style()).show(ui, |ui| {
                                        ui.set_width(picker_w);
                                        if is_e2ee {
                                            ui.label(RichText::new(tr!("Chưa gửi được sticker trong chat mã hóa đầu cuối.", "Stickers cannot be sent in end-to-end encrypted chats yet.")).font(theme::body(ui, 12.5)).color(p.secondary));
                                        } else if self.store.stickers.is_empty() {
                                            ui.label(RichText::new(tr!("Chưa có sticker nào. Sticker bạn nhận được trong các cuộc trò chuyện sẽ hiện ở đây để gửi lại.", "Stickers you receive in chats will appear here.")).font(theme::body(ui, 12.5)).color(p.secondary));
                                        } else {
                                            egui::ScrollArea::vertical().max_height(300.0).show(ui, |ui| {
                                                ui.horizontal_wrapped(|ui| {
                                                    ui.spacing_mut().item_spacing = Vec2::splat(4.0);
                                                    for (sid, url) in &self.store.stickers {
                                                        let pic = egui::Image::new(media_uri(url)).fit_to_exact_size(Vec2::splat(76.0));
                                                        if ui.add(egui::Button::image(pic).frame(false)).clicked() {
                                                            actions.push(Action::SendSticker { thread: th_id.clone(), id: sid.clone() });
                                                            self.sticker_open = false;
                                                        }
                                                    }
                                                });
                                            });
                                        }
                                    });
                                });
                            if ui.ctx().input(|i| i.pointer.primary_clicked()) {
                                if let Some(pt) = ui.ctx().pointer_interact_pos() {
                                    if !area.response.rect.contains(pt) && !sb.rect.contains(pt) {
                                        self.sticker_open = false;
                                    }
                                }
                            }
                        }
                        let id = egui::Id::new("composer");
                        let is_group_chat = thread.is_group();

                        // Detect active `@query` at the current text cursor for @mention autocomplete.
                        let cur_chars = egui::text_edit::TextEditState::load(ui.ctx(), id)
                            .and_then(|st| st.cursor.char_range().map(|r| r.primary.index))
                            .unwrap_or_else(|| self.input.chars().count());
                        let raw_mention = active_mention_query(&self.input, cur_chars);
                        if raw_mention.as_ref().map(|m| m.0) != self.mention_dismissed_at {
                            if raw_mention.is_none() {
                                self.mention_dismissed_at = None;
                            }
                        }
                        let active_mention = raw_mention.filter(|(at_c, at_b, _, q)| {
                            if self.mention_dismissed_at == Some(*at_c) {
                                return false;
                            }
                            // Don't reopen popup inside an already-completed mention followed by more text
                            let already_completed = self.draft_mentions.iter().any(|(_, nm, _)| {
                                !nm.is_empty() && q.starts_with(&format!("{nm} "))
                            });
                            let _ = at_b;
                            !already_completed
                        });

                        let mut candidates: Vec<MentionCandidate> = Vec::new();
                        if let Some((at_c, _, _, ref q)) = active_mention {
                            if self.mention_at != Some(at_c) {
                                self.mention_at = Some(at_c);
                                self.mention_idx = 0;
                            }
                            let q_fold = fold_vi(q.trim());
                            if is_group_chat
                                && (q_fold.is_empty()
                                    || "moi nguoi".starts_with(&q_fold)
                                    || "everyone".starts_with(&q_fold)
                                    || "all".starts_with(&q_fold))
                            {
                                candidates.push(MentionCandidate {
                                    id: th_id.trim_start_matches("e:").to_string(),
                                    name: tr!("mọi người", "everyone").into(),
                                    subtitle: tr!("Nhắc tất cả thành viên trong nhóm", "Mention everyone in this group").into(),
                                    is_everyone: true,
                                });
                            }
                            let mut scored: Vec<(u8, usize, MentionCandidate)> = Vec::new();
                            for (order, (cid, mname, mnick)) in self.store.thread_members(&th_id).into_iter().enumerate() {
                                if let Some(tier) = match_mention_tier(&mname, mnick.as_deref(), &q_fold) {
                                    scored.push((
                                        tier,
                                        order,
                                        MentionCandidate {
                                            id: cid,
                                            name: mname,
                                            subtitle: mnick.unwrap_or_default(),
                                            is_everyone: false,
                                        },
                                    ));
                                }
                            }
                            scored.sort_by_key(|(tier, order, _)| (*tier, *order));
                            for (_, _, c) in scored.into_iter().take(30) {
                                candidates.push(c);
                            }
                            if !candidates.is_empty() && self.mention_idx >= candidates.len() {
                                self.mention_idx = 0;
                            }
                        } else {
                            self.mention_at = None;
                        }

                        // Intercept Up/Down/Enter/Tab/Escape when the @mention popup is open so Enter
                        // completes the tag instead of prematurely sending the half-typed message!
                        let mut picked_mention: Option<MentionCandidate> = None;
                        let mut nav_scrolled = false;
                        let composer_focused = !self.reauth_required && !self.settings_open && self.outgoing.is_none() && ui.memory(|m| m.has_focus(id));
                        if composer_focused && !candidates.is_empty() {
                            if ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowDown)) {
                                self.mention_idx = (self.mention_idx + 1) % candidates.len();
                                nav_scrolled = true;
                            }
                            if ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowUp)) {
                                self.mention_idx = (self.mention_idx + candidates.len() - 1) % candidates.len();
                                nav_scrolled = true;
                            }
                            if ui.input_mut(|i| {
                                i.consume_key(egui::Modifiers::NONE, egui::Key::Enter)
                                    || i.consume_key(egui::Modifiers::NONE, egui::Key::Tab)
                            }) {
                                picked_mention = Some(candidates[self.mention_idx].clone());
                            }
                            if ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape)) {
                                if let Some((at_c, _, _, _)) = active_mention {
                                    self.mention_dismissed_at = Some(at_c);
                                }
                                candidates.clear();
                            }
                        }

                        let enter = composer_focused
                            && picked_mention.is_none()
                            && ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Enter));
                        let w = (ui.available_width() - 52.0).max(60.0);
                        let inner_w = (w - 28.0).max(32.0);
                        // Give the composer pill's child UI up to 126px of vertical headroom so the
                        // inner ScrollArea can expand past 1 line instead of being clamped to `row_height`.
                        let pill_bounds = egui::Rect::from_min_size(
                            egui::pos2(ui.cursor().left(), ui.max_rect().top()),
                            Vec2::new(w, 126.0_f32.max(row_height)),
                        );
                        let pill_frame = ui.scope_builder(
                            egui::UiBuilder::new().max_rect(pill_bounds).layout(Layout::top_down(Align::Min)),
                            |ui| {
                            egui::Frame::new().fill(p.input).corner_radius(CornerRadius::same(18)).inner_margin(Margin::symmetric(14, 8)).show(ui, |ui| {
                                ui.set_width(inner_w);
                                egui::ScrollArea::vertical().max_height(110.0).min_scrolled_height(22.0).auto_shrink([false, true]).show(ui, |ui| {
                                    let te_out = egui::TextEdit::multiline(&mut self.input)
                                        .id(id)
                                        .frame(false)
                                        .desired_rows(1)
                                        .desired_width(f32::INFINITY)
                                        .hint_text(RichText::new(tr!("Nhập tin nhắn…", "Type a message…")).color(p.secondary))
                                        .show(ui);
                                    let r = &te_out.response;
                                    if self.focus_input && !ui.ctx().will_discard() {
                                        r.request_focus();
                                        self.focus_input = false;
                                    }
                                    if r.has_focus() && candidates.is_empty() && self.composer_menu.is_none() && ui.input(|i| i.key_pressed(egui::Key::Escape)) {
                                        actions.push(Action::CancelCompose);
                                    }
                                });
                            })
                        }).inner;

                        let next_height = pill_frame.response.rect.height().max(min_row_h);
                        ui.data_mut(|data| data.insert_temp(height_id, next_height));
                        if (next_height - row_height).abs() > 0.5 {
                            ui.ctx().request_repaint();
                        }

                        // Right-click anywhere inside the composer pill opens the text edit context menu.
                        if ui.ctx().input(|i| i.pointer.secondary_clicked()) {
                            if let Some(pt) = ui.ctx().pointer_interact_pos() {
                                if pill_frame.response.rect.contains(pt) {
                                    let total = self.input.chars().count();
                                    let (c_min, c_max) = egui::text_edit::TextEditState::load(ui.ctx(), id)
                                        .and_then(|st| st.cursor.char_range())
                                        .map(|cr| {
                                            let a = cr.primary.index.min(cr.secondary.index).min(total);
                                            let b = cr.primary.index.max(cr.secondary.index).min(total);
                                            (a, b)
                                        })
                                        .unwrap_or((total, total));
                                    let can_paste = arboard::Clipboard::new()
                                        .ok()
                                        .map(|mut cb| cb.get_text().map(|t| !t.is_empty()).unwrap_or(false) || cb.get_image().is_ok())
                                        .unwrap_or(false);
                                    self.composer_menu = Some((pt, c_min, c_max, can_paste));
                                    self.focus_input = true;
                                } else {
                                    self.composer_menu = None;
                                }
                            }
                        }

                        if let Some((anchor, raw_min, raw_max, can_paste)) = self.composer_menu {
                            let total = self.input.chars().count();
                            let c_min = raw_min.min(total);
                            let c_max = raw_max.min(total).max(c_min);
                            let has_sel = c_min < c_max;
                            let has_any = total > 0;

                            // Keep the selected range highlighted while the right-click menu is open.
                            if has_sel {
                                if let Some(mut st) = egui::text_edit::TextEditState::load(ui.ctx(), id) {
                                    st.cursor.set_char_range(Some(egui::text::CCursorRange::two(
                                        egui::text::CCursor::new(c_min),
                                        egui::text::CCursor::new(c_max),
                                    )));
                                    st.store(ui.ctx(), id);
                                }
                            }

                            if ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape)) {
                                self.composer_menu = None;
                            } else {
                                let screen = ui.ctx().screen_rect();
                                let menu_w = 188.0 * theme::text_scale(ui).max(1.0);
                                let pos = egui::pos2(
                                    anchor.x.clamp(screen.left() + 8.0, (screen.right() - menu_w - 8.0).max(8.0)),
                                    (anchor.y - 4.0).max(screen.top() + 170.0),
                                );
                                #[derive(Clone, Copy)]
                                enum EditMenuOp {
                                    Cut,
                                    Copy,
                                    Paste,
                                    SelectAll,
                                    Clear,
                                }
                                let mut chosen_op: Option<EditMenuOp> = None;
                                let menu_area = egui::Area::new(egui::Id::new("composer_ctx_menu"))
                                    .order(egui::Order::Foreground)
                                    .fixed_pos(pos)
                                    .pivot(Align2::LEFT_BOTTOM)
                                    .show(ui.ctx(), |ui| {
                                        egui::Frame::new()
                                            .fill(p.sidebar)
                                            .stroke(egui::Stroke::new(1.0_f32, p.separator))
                                            .corner_radius(CornerRadius::same(10))
                                            .shadow(egui::Shadow {
                                                offset: [0, 4],
                                                blur: 14,
                                                spread: 0,
                                                color: Color32::from_black_alpha(95),
                                            })
                                            .inner_margin(Margin::symmetric(0, 4))
                                            .show(ui, |ui| {
                                                ui.set_width(menu_w);
                                                ui.spacing_mut().item_spacing.y = 0.0;
                                                let mut draw_item = |ui: &mut egui::Ui, label: &str, shortcut: &str, enabled: bool, op: EditMenuOp, danger: bool| {
                                                    let sense = if enabled { Sense::click() } else { Sense::hover() };
                                                    let (r_item, resp_item) = ui.allocate_exact_size(Vec2::new(menu_w, 30.0), sense);
                                                    if enabled && resp_item.hovered() {
                                                        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                                                        ui.painter().rect_filled(r_item, CornerRadius::ZERO, p.row_hover);
                                                    }
                                                    let fg = if !enabled {
                                                        p.secondary.gamma_multiply(0.45)
                                                    } else if danger {
                                                        p.danger
                                                    } else {
                                                        p.text
                                                    };
                                                    let sc_col = if enabled { p.secondary } else { p.secondary.gamma_multiply(0.4) };
                                                    ui.painter().text(
                                                        egui::pos2(r_item.left() + 12.0, r_item.center().y),
                                                        Align2::LEFT_CENTER,
                                                        label,
                                                        theme::body(ui, 13.0),
                                                        fg,
                                                    );
                                                    if !shortcut.is_empty() {
                                                        ui.painter().text(
                                                            egui::pos2(r_item.right() - 12.0, r_item.center().y),
                                                            Align2::RIGHT_CENTER,
                                                            shortcut,
                                                            theme::body(ui, 11.5),
                                                            sc_col,
                                                        );
                                                    }
                                                    if enabled && resp_item.clicked() {
                                                        chosen_op = Some(op);
                                                    }
                                                };

                                                draw_item(ui, tr!("Cắt", "Cut"), if cfg!(target_os = "macos") { "⌘X" } else { "Ctrl+X" }, has_sel, EditMenuOp::Cut, false);
                                                draw_item(ui, tr!("Sao chép", "Copy"), if cfg!(target_os = "macos") { "⌘C" } else { "Ctrl+C" }, has_sel, EditMenuOp::Copy, false);
                                                draw_item(ui, tr!("Dán", "Paste"), if cfg!(target_os = "macos") { "⌘V" } else { "Ctrl+V" }, can_paste, EditMenuOp::Paste, false);
                                                ui.add_space(3.0);
                                                let sep = ui.allocate_space(Vec2::new(menu_w, 1.0)).1;
                                                ui.painter().rect_filled(sep.shrink2(Vec2::new(8.0, 0.0)), CornerRadius::ZERO, p.separator);
                                                ui.add_space(3.0);
                                                draw_item(ui, tr!("Chọn tất cả", "Select all"), if cfg!(target_os = "macos") { "⌘A" } else { "Ctrl+A" }, has_any, EditMenuOp::SelectAll, false);
                                                draw_item(ui, tr!("Xóa tất cả", "Clear all"), "", has_any, EditMenuOp::Clear, true);
                                            });
                                    });

                                if let Some(op) = chosen_op {
                                    let b_min = char_to_byte(&self.input, c_min);
                                    let b_max = char_to_byte(&self.input, c_max);
                                    let mut new_range: Option<egui::text::CCursorRange> = None;
                                    match op {
                                        EditMenuOp::Cut => {
                                            let slice = self.input[b_min..b_max].to_string();
                                            ui.ctx().copy_text(slice.clone());
                                            if let Ok(mut cb) = arboard::Clipboard::new() {
                                                let _ = cb.set_text(slice);
                                            }
                                            self.input.replace_range(b_min..b_max, "");
                                            new_range = Some(egui::text::CCursorRange::one(egui::text::CCursor::new(c_min)));
                                        }
                                        EditMenuOp::Copy => {
                                            let slice = self.input[b_min..b_max].to_string();
                                            ui.ctx().copy_text(slice.clone());
                                            if let Ok(mut cb) = arboard::Clipboard::new() {
                                                let _ = cb.set_text(slice);
                                            }
                                            new_range = Some(egui::text::CCursorRange::two(
                                                egui::text::CCursor::new(c_min),
                                                egui::text::CCursor::new(c_max),
                                            ));
                                        }
                                        EditMenuOp::Paste => {
                                            let pasted_text = arboard::Clipboard::new()
                                                .ok()
                                                .and_then(|mut cb| cb.get_text().ok())
                                                .filter(|s| !s.is_empty());
                                            if let Some(raw) = pasted_text {
                                                let clean = raw.replace("\r\n", "\n").replace('\r', "\n");
                                                let added = clean.chars().count();
                                                self.input.replace_range(b_min..b_max, &clean);
                                                new_range = Some(egui::text::CCursorRange::one(egui::text::CCursor::new(c_min + added)));
                                            } else {
                                                self.paste_clipboard_image(th_id.clone());
                                            }
                                        }
                                        EditMenuOp::SelectAll => {
                                            let end = self.input.chars().count();
                                            new_range = Some(egui::text::CCursorRange::two(
                                                egui::text::CCursor::new(0),
                                                egui::text::CCursor::new(end),
                                            ));
                                        }
                                        EditMenuOp::Clear => {
                                            self.input.clear();
                                            self.draft_mentions.clear();
                                            new_range = Some(egui::text::CCursorRange::one(egui::text::CCursor::new(0)));
                                        }
                                    }
                                    if let Some(rng) = new_range {
                                        let mut st = egui::text_edit::TextEditState::load(ui.ctx(), id).unwrap_or_default();
                                        st.cursor.set_char_range(Some(rng));
                                        st.store(ui.ctx(), id);
                                    }
                                    self.composer_menu = None;
                                    self.focus_input = true;
                                } else if ui.ctx().input(|i| i.pointer.primary_clicked()) {
                                    if let Some(pt) = ui.ctx().pointer_interact_pos() {
                                        if !menu_area.response.rect.contains(pt) {
                                            self.composer_menu = None;
                                        }
                                    }
                                }
                            }
                        }

                        // Floating @mention suggestion popup anchored cleanly above the input pill.
                        if !candidates.is_empty() && picked_mention.is_none() {
                            let screen = ui.ctx().screen_rect();
                            let popup_w = pill_frame.response.rect.width().clamp(240.0, 320.0).min((screen.width() - 16.0).max(160.0));
                            let px = pill_frame.response.rect.left().clamp(screen.left() + 8.0, (screen.right() - popup_w - 8.0).max(screen.left() + 8.0));
                            let popup_pos = egui::pos2(px, pill_frame.response.rect.top() - 8.0);
                            let pointer_moved = ui.ctx().input(|i| i.pointer.delta() != Vec2::ZERO);
                            let area = egui::Area::new(egui::Id::new("mention_popup"))
                                .order(egui::Order::Foreground)
                                .fixed_pos(popup_pos)
                                .pivot(Align2::LEFT_BOTTOM)
                                .show(ui.ctx(), |ui| {
                                    egui::Frame::new()
                                        .fill(p.sidebar)
                                        .stroke(egui::Stroke::new(1.0_f32, p.separator))
                                        .corner_radius(CornerRadius::same(10))
                                        .shadow(egui::Shadow {
                                            offset: [0, 4],
                                            blur: 14,
                                            spread: 0,
                                            color: Color32::from_black_alpha(90),
                                        })
                                        .inner_margin(Margin::symmetric(0, 4))
                                        .show(ui, |ui| {
                                            ui.set_width(popup_w);
                                            egui::ScrollArea::vertical().id_salt("mention_scroll").max_height(228.0).auto_shrink([false, true]).show(ui, |ui| {
                                                ui.spacing_mut().item_spacing.y = 0.0;
                                                let text_spacing = theme::text_scale(ui).max(1.0);
                                                for (idx, cand) in candidates.iter().enumerate() {
                                                    let is_sel = idx == self.mention_idx;
                                                    let (row_r, row_resp) = ui.allocate_exact_size(Vec2::new(popup_w, 38.0 * text_spacing), Sense::click());
                                                    if row_resp.hovered() {
                                                        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                                                        if pointer_moved {
                                                            self.mention_idx = idx;
                                                        }
                                                    }
                                                    if is_sel && nav_scrolled {
                                                        row_resp.scroll_to_me(None);
                                                    }
                                                    if is_sel || row_resp.hovered() {
                                                        ui.painter().rect_filled(
                                                            row_r,
                                                            CornerRadius::ZERO,
                                                            if is_sel { p.row_selected } else { p.row_hover },
                                                        );
                                                    }
                                                    let av_r = egui::Rect::from_min_size(
                                                        egui::pos2(row_r.left() + 10.0, row_r.center().y - 14.0),
                                                        Vec2::splat(28.0),
                                                    );
                                                    if cand.is_everyone {
                                                        ui.painter().circle_filled(av_r.center(), 14.0, p.accent);
                                                        ui.painter().text(av_r.center(), Align2::CENTER_CENTER, "@", egui::FontId::proportional(14.0), Color32::WHITE);
                                                    } else {
                                                        let mut child = ui.new_child(egui::UiBuilder::new().max_rect(av_r));
                                                        avatar(&mut child, self.store.avatars.get(&cand.id).map(String::as_str), &cand.name, &cand.id, 28.0);
                                                    }
                                                    let fg = if is_sel { Color32::WHITE } else { p.text };
                                                    let sub = if is_sel { Color32::from_white_alpha(195) } else { p.secondary };
                                                    let tx = av_r.right() + 9.0;
                                                    let max_tw = (row_r.right() - tx - 10.0).max(40.0);
                                                    if cand.subtitle.is_empty() {
                                                        let fit = fit_text(ui, &format!("@{}", cand.name), &theme::semibold(ui, 13.5), max_tw);
                                                        ui.painter().text(egui::pos2(tx, row_r.center().y), Align2::LEFT_CENTER, fit, theme::semibold(ui, 13.5), fg);
                                                    } else {
                                                        let fit = fit_text(ui, &format!("@{}", cand.name), &theme::semibold(ui, 13.0), max_tw);
                                                        let sfit = fit_text(ui, &cand.subtitle, &theme::body(ui, 11.0), max_tw);
                                                        ui.painter().text(egui::pos2(tx, row_r.top() + 5.0), Align2::LEFT_TOP, fit, theme::semibold(ui, 13.0), fg);
                                                        ui.painter().text(egui::pos2(tx, row_r.top() + 21.0 * text_spacing), Align2::LEFT_TOP, sfit, theme::body(ui, 11.0), sub);
                                                    }
                                                    if row_resp.clicked() {
                                                        picked_mention = Some(cand.clone());
                                                    }
                                                }
                                            });
                                        });
                                });
                            if ui.ctx().input(|i| i.pointer.primary_clicked()) {
                                if let Some(pt) = ui.ctx().pointer_interact_pos() {
                                    if !area.response.rect.contains(pt) && !pill_frame.response.rect.contains(pt) {
                                        if let Some((at_c, _, _, _)) = active_mention {
                                            self.mention_dismissed_at = Some(at_c);
                                        }
                                    }
                                }
                            }
                        }

                        if let (Some(cand), Some((at_c, at_b, cur_b, _))) = (picked_mention, active_mention) {
                            let inserted = format!("@{} ", cand.name);
                            let new_cursor_char = at_c + inserted.chars().count();
                            self.input.replace_range(at_b..cur_b, &inserted);
                            self.draft_mentions.push((cand.id, cand.name, cand.is_everyone));
                            self.mention_dismissed_at = None;
                            self.mention_at = None;
                            self.mention_idx = 0;
                            if let Some(mut st) = egui::text_edit::TextEditState::load(ui.ctx(), id) {
                                st.cursor.set_char_range(Some(egui::text::CCursorRange::one(egui::text::CCursor::new(new_cursor_char))));
                                st.store(ui.ctx(), id);
                            }
                            self.focus_input = true;
                        }
                        let has_text = !self.input.trim().is_empty();
                        let t = ui.ctx().animate_bool_with_time(egui::Id::new("send_t"), has_text, 0.15);
                        let (rect, resp) = ui.allocate_exact_size(Vec2::splat(38.0), Sense::click());
                        let col = p.secondary.lerp_to_gamma(p.accent, t);
                        ui.painter().circle_filled(rect.center(), 19.0, col);
                        icons::paint(ui.painter(), Icon::Send, egui::Rect::from_center_size(rect.center(), Vec2::splat(20.0)), Color32::WHITE);
                        if (enter || resp.clicked()) && has_text {
                            actions.push(Action::Send);
                        }
                    });
                });

            // ----- messages -----
            let empty: Vec<Message> = Vec::new();
            let msgs = self.store.messages.get(&th_id).unwrap_or(&empty);
            let metas = row_metas(msgs);
            let is_group = thread.is_group();
            let chat_width = ui.available_width();
            let max_w = (chat_width * 0.68).clamp(220.0, 560.0).min(chat_width);
            let stuck = *self.stuck_bottom.get(&th_id).unwrap_or(&true);
            let (user_scrolled, wheel_y, pointer) = ctx.input(|i| {
                (i.smooth_scroll_delta.y != 0.0 || i.raw_scroll_delta.y != 0.0, i.raw_scroll_delta.y, i.pointer.hover_pos())
            });
            let saved_jump = self.scroll_to_message.clone();
            let saved_scroll_bottom = self.scroll_bottom;
            let mut jump = self.scroll_to_message.take();
            if let Some((thread, anchor, previous_first)) = &mut self.history_anchor {
                if thread == &th_id && wheel_y >= 0.0 {
                    if let Some(first) = msgs.iter().find(|message| !message.pending) {
                        if first.id != *previous_first {
                            previous_first.clone_from(&first.id);
                            if jump.is_none() {
                                jump = Some((anchor.clone(), Align::Min));
                            }
                        }
                    }
                } else {
                    self.history_anchor = None;
                }
            }
            let want_bottom = (std::mem::take(&mut self.scroll_bottom) || (stuck && !user_scrolled)) && jump.is_none();
            let history_online = self.history_online();
            let remote_available = self.remote_history_available(&th_id);
            let older_busy = self.history_request_pending(&th_id);
            let remote_can_scroll = !is_e2ee || self.encrypted_history_available(&th_id);
            let cached_available = (older_busy || !remote_available || !remote_can_scroll)
                && self.store.has_cached_earlier(&th_id);
            let can_load_earlier = cached_available || (remote_available && !older_busy);
            let older_done = !remote_available && !cached_available;
            let mut heights = std::mem::take(&mut self.row_heights);
            if heights.len() > 20_000 {
                heights.clear();
            }
            // "seen" goes under my newest message that the other person has read (1:1 chats only)
            let seen_ts = if is_group { 0.0 } else { self.store.seen.get(&th_id).copied().unwrap_or(0.0) };
            let seen_id: Option<String> = if seen_ts > 0.0 {
                msgs.iter().rev().find(|m| m.sender == self.store.self_id && !m.pending && m.ts <= seen_ts + 1000.0).map(|m| m.id.clone())
            } else {
                None
            };
            let out = egui::ScrollArea::vertical()
                .id_salt(&th_id)
                .horizontal_scroll_offset(0.0)
                .stick_to_bottom(jump.is_none())
                .animated(false)
                .auto_shrink([false, false])
                .show(ui, |ui| {
                let lane = ui.max_rect().x_range();
                ui.add_space(8.0);
                ui.vertical_centered(|ui| {
                    let label = if older_busy && !can_load_earlier {
                        tr!("Đang tải…", "Loading…")
                    } else if older_done && !history_online {
                        tr!("Không có tin nhắn cũ hơn đã lưu", "No earlier saved messages")
                    } else if older_done {
                        tr!("Đã hết tin nhắn cũ", "No earlier messages")
                    } else {
                        tr!("⟳ Tải tin nhắn cũ hơn", "⟳ Load earlier messages")
                    };
                    let b = egui::Button::new(RichText::new(label).font(theme::body(ui, 12.0)).color(Color32::WHITE)).fill(p.chip).corner_radius(CornerRadius::same(12));
                    if ui.add_enabled(can_load_earlier, b).clicked() {
                        actions.push(Action::LoadEarlier);
                    }
                });
                ui.add_space(4.0);
                let clip = ui.clip_rect();
                let mut above_delta = 0.0_f32;
                for (m, meta) in msgs.iter().zip(metas.iter()) {
                    let is_seen = seen_id.as_deref() == Some(m.id.as_str());
                    let sig = {
                        use std::hash::{Hash, Hasher};
                        let mut h = std::collections::hash_map::DefaultHasher::new();
                        max_w.to_bits().hash(&mut h);
                        self.text_scale.hash(&mut h);
                        m.text.hash(&mut h);
                        m.sender.hash(&mut h);
                        m.media_kind.hash(&mut h);
                        m.media_ref.hash(&mut h);
                        m.reply_text.hash(&mut h);
                        m.reply_id.hash(&mut h);
                        m.reactions.len().hash(&mut h);
                        if let Some(l) = &m.link {
                            l.title.hash(&mut h);
                            l.description.hash(&mut h);
                            l.subtitle.hash(&mut h);
                            l.source.hash(&mut h);
                            l.url.hash(&mut h);
                            l.image.hash(&mut h);
                        }
                        (meta.first, meta.last, meta.new_day, is_seen, m.pending, is_group).hash(&mut h);
                        h.finish()
                    };
                    let top = ui.cursor().top();
                    let jump_align = jump.as_ref().filter(|(target, _)| target == &m.id).map(|(_, align)| *align);
                    let prev_entry = heights.get(&m.id).copied();
                    if let Some((old_sig, h, ready)) = prev_entry {
                        // far above or below the visible part: keep the exact measured space, skip drawing
                        if jump_align.is_none() && old_sig == sig && ready && (top + h < clip.top() - 400.0 || top > clip.bottom() + 400.0) {
                            ui.add_space(h.max(0.0));
                            continue;
                        }
                    }
                    // A wide widget may expand egui's content rectangle. Each row uses
                    // the viewport's horizontal bounds with generous finite vertical headroom,
                    // salted by message id so widget state never shifts across rows.
                    let row_rect = egui::Rect::from_x_y_ranges(lane, top..=(top + 10_000.0).max(ui.max_rect().bottom()));
                    let mut pending_media = false;
                    let row = ui.scope_builder(egui::UiBuilder::new().id_salt(&m.id).max_rect(row_rect), |ui| {
                        if meta.new_day {
                            ui.add_space(6.0);
                            chip(ui, &day_label(m.ts), p.chip);
                            ui.add_space(6.0);
                        }
                        pending_media = self.draw_message(ui, p, &th_id, m, meta, max_w, is_group, &mut actions);
                        if is_seen {
                            ui.with_layout(egui::Layout::right_to_left(Align::Min), |ui| {
                                ui.add_space(8.0);
                                let label = ui.label(RichText::new(tr!("Đã xem", "Seen")).font(theme::body(ui, 11.0)).color(p.secondary));
                                let mark = egui::Rect::from_center_size(label.rect.left_center() - Vec2::new(8.0, 0.0), Vec2::splat(13.0));
                                icons::paint(ui.painter(), Icon::Checks, mark, p.secondary);
                            });
                        }
                    });
                    if let Some(align) = jump_align {
                        let rect = row.response.rect;
                        let align = if rect.height() > clip.height() { Align::Min } else { align };
                        ui.scroll_to_rect(rect, Some(align));
                    }
                    ui.add_space(if meta.last { 8.0 } else { 2.0 });
                    let measured_h = ui.cursor().top() - top;
                    if let Some((_, old_h, _)) = prev_entry {
                        if !want_bottom && jump.is_none() && top + old_h <= clip.top() && (measured_h - old_h).abs() > 0.5 {
                            above_delta += measured_h - old_h;
                        }
                    }
                    heights.insert(m.id.clone(), (sig, measured_h, !pending_media));
                }
                if above_delta.abs() > 0.5 {
                    ui.scroll_with_delta(Vec2::new(0.0, -above_delta));
                }
                ui.add_space(6.0);
                // Pictures and link cards change height after they were laid out. While the view is
                // at the bottom, re-align it to the end of the content in this same frame.
                if want_bottom {
                    ui.scroll_to_cursor(Some(Align::BOTTOM));
                }
            });

            if ctx.will_discard() {
                if self.scroll_to_message.is_none() {
                    self.scroll_to_message = saved_jump;
                }
                self.scroll_bottom |= saved_scroll_bottom;
            }
            self.row_heights = heights;

            let at_top = out.state.offset.y <= 4.0;
            if !at_top || wheel_y < 0.0 {
                self.top_scrolls = 0;
                self.last_top_scroll = None;
            } else if wheel_y > 0.0 && pointer.is_some_and(|pos| out.inner_rect.contains(pos)) {
                let now = Instant::now();
                let pause = self.last_top_scroll.replace(now).map(|last| now.duration_since(last));
                if self.was_at_chat_top && pause.is_none_or(|elapsed| elapsed >= Duration::from_millis(150))
                    && (cached_available || (can_load_earlier && remote_can_scroll))
                {
                    if pause.is_some_and(|elapsed| elapsed > Duration::from_secs(3)) {
                        self.top_scrolls = 0;
                    }
                    self.top_scrolls += 1;
                    if self.top_scrolls >= 3 {
                        self.top_scrolls = 0;
                        actions.push(Action::LoadEarlier);
                    }
                }
            }
            self.was_at_chat_top = at_top;
            if !older_busy && self.history_anchor.is_some() {
                self.history_anchor = None;
            }

            // scroll-to-bottom floating button
            let max_off = (out.content_size.y - out.inner_rect.height()).max(0.0);
            let away = max_off - out.state.offset.y;
            let st = self.stuck_bottom.entry(th_id.clone()).or_insert(true);
            *st = if user_scrolled { away < 40.0 } else { *st || away < 40.0 };
            if away < 40.0 {
                self.seen_len = msgs.len();
            } else if away > 220.0 {
                let pos = out.inner_rect.right_bottom() - Vec2::new(60.0, 60.0);
                let unread_new = msgs.len().saturating_sub(self.seen_len);
                egui::Area::new(egui::Id::new("to_bottom")).order(egui::Order::Foreground).fixed_pos(pos).show(ui.ctx(), |ui| {
                    let (rect, resp) = ui.allocate_exact_size(Vec2::splat(42.0), Sense::click());
                    ui.painter().circle_filled(rect.center(), 21.0, p.sidebar);
                    let resp = resp.on_hover_cursor(egui::CursorIcon::PointingHand).on_hover_text(tr!("Xuống tin nhắn mới nhất", "Jump to latest message"));
                    let center = rect.center();
                    ui.painter().circle_stroke(center, 21.0, egui::Stroke::new(1.0_f32, p.separator));
                    let color = if resp.hovered() { p.text } else { p.secondary };
                    ui.painter().add(egui::Shape::line(
                        vec![center + Vec2::new(-7.0, -3.0), center + Vec2::new(0.0, 4.0), center + Vec2::new(7.0, -3.0)],
                        egui::Stroke::new(2.4_f32, color),
                    ));
                    if unread_new > 0 {
                        let c = rect.right_top() + Vec2::new(-4.0, 4.0);
                        ui.painter().circle_filled(c, 9.0, p.accent);
                        ui.painter().text(c, Align2::CENTER_CENTER, unread_new.min(99).to_string(), theme::semibold(ui, 10.0), Color32::WHITE);
                    }
                    if resp.clicked() {
                        actions.push(Action::ScrollBottom);
                    }
                });
            }
        });

        if !self.reauth_required {
            for a in actions {
                self.handle(a);
            }
        }
    }

    /// Full-window picture viewer: wheel/pinch zoom about the cursor, drag to pan,
    /// double-click to toggle zoom, arrows for previous/next, Esc or click outside to close.
    fn draw_viewer(&mut self, ctx: &egui::Context) {
        let Some(v) = self.viewer.as_mut() else { return };
        let screen = ctx.screen_rect();
        let mut close = false;
        let mut copy_image = None;
        let n = v.items.len();

        ctx.input_mut(|i| {
            if i.consume_key(egui::Modifiers::NONE, egui::Key::Escape) {
                close = true;
            }
            if i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowRight) && v.index + 1 < n {
                v.index += 1;
                v.zoom = 1.0;
                v.offset = Vec2::ZERO;
            }
            if i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowLeft) && v.index > 0 {
                v.index -= 1;
                v.zoom = 1.0;
                v.offset = Vec2::ZERO;
            }
            if i.consume_key(egui::Modifiers::NONE, egui::Key::Plus) || i.consume_key(egui::Modifiers::NONE, egui::Key::Equals) {
                v.zoom = (v.zoom * 1.25).min(24.0);
            }
            if i.consume_key(egui::Modifiers::NONE, egui::Key::Minus) {
                v.zoom = (v.zoom / 1.25).max(0.2);
            }
            if i.consume_key(egui::Modifiers::NONE, egui::Key::Num0) {
                v.zoom = 1.0;
                v.offset = Vec2::ZERO;
            }
        });

        egui::Area::new(egui::Id::new("viewer")).order(egui::Order::Foreground).fixed_pos(screen.min).show(ctx, |ui| {
            let bg = ui.allocate_rect(screen, Sense::click_and_drag());
            ui.painter().rect_filled(screen, 0.0, Color32::from_black_alpha(238));

            let uri = media_uri(&v.items[v.index].1);
            let mut img_rect = egui::Rect::NOTHING;
            match ctx.try_load_texture(&uri, egui::TextureOptions::default(), egui::SizeHint::default()) {
                Ok(egui::load::TexturePoll::Ready { texture }) => {
                    // "fit" size: whole picture inside the window (small pictures up to 2x)
                    let avail = (screen.size() - Vec2::new(60.0, 130.0)).max(Vec2::splat(50.0));
                    let fit = (avail.x / texture.size.x).min(avail.y / texture.size.y).min(2.0);
                    let base = texture.size * fit;

                    let (scroll, pinch) = ctx.input(|i| (i.smooth_scroll_delta.y, i.zoom_delta()));
                    let factor = (scroll * 0.0025).exp() * pinch;
                    if (factor - 1.0).abs() > 1e-4 {
                        if let Some(p) = ctx.pointer_hover_pos() {
                            // keep the point under the cursor fixed while zooming
                            let center = screen.center() + v.offset;
                            let nz = (v.zoom * factor).clamp(0.2, 24.0);
                            let new_center = p + (center - p) * (nz / v.zoom);
                            v.offset = new_center - screen.center();
                            v.zoom = nz;
                        }
                    }
                    if bg.dragged() {
                        v.offset += bg.drag_delta();
                    }
                    if bg.double_clicked() {
                        if v.zoom > 1.05 {
                            v.zoom = 1.0;
                            v.offset = Vec2::ZERO;
                        } else if let Some(p) = ctx.pointer_hover_pos() {
                            let center = screen.center() + v.offset;
                            v.zoom = 2.5;
                            v.offset = (p + (center - p) * 2.5) - screen.center();
                        }
                    }
                    img_rect = egui::Rect::from_center_size(screen.center() + v.offset, base * v.zoom);
                    ui.painter().image(texture.id, img_rect, egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)), Color32::WHITE);
                }
                Ok(egui::load::TexturePoll::Pending { .. }) => {
                    ui.painter().text(screen.center(), Align2::CENTER_CENTER, tr!("Đang tải ảnh…", "Loading image…"), theme::body(ui, 15.0), Color32::from_white_alpha(200));
                    ctx.request_repaint_after(Duration::from_millis(100));
                }
                Err(_) => {
                    ui.painter().text(screen.center(), Align2::CENTER_CENTER, tr!("Không tải được ảnh (link có thể đã hết hạn)", "Could not load this image. Its link may have expired."), theme::body(ui, 15.0), Color32::from_white_alpha(200));
                }
            }
            if bg.clicked() && !img_rect.is_negative() && !ctx.pointer_interact_pos().map(|p| img_rect.contains(p)).unwrap_or(false) {
                close = true;
            }

            bg.context_menu(|ui| {
                if ui.button(tr!("Sao chép ảnh", "Copy image")).clicked() {
                    copy_image = Some(v.items[v.index].1.clone());
                    ui.close_menu();
                }
            });

            // top bar: counter on the left, zoom controls and close on the right
            ui.painter().text(egui::pos2(screen.left() + 20.0, screen.top() + 30.0), Align2::LEFT_CENTER, format!("{} / {}", v.index + 1, n), theme::semibold(ui, 14.0), Color32::from_white_alpha(210));
            let bar = egui::Rect::from_min_size(egui::pos2(screen.right() - 345.0, screen.top() + 12.0), Vec2::new(333.0, 36.0));
            let mut child = ui.new_child(egui::UiBuilder::new().max_rect(bar).layout(Layout::right_to_left(Align::Center)));
            if child.add(egui::Button::new(RichText::new("×").size(16.0).color(Color32::WHITE)).fill(Color32::from_white_alpha(28)).min_size(Vec2::new(36.0, 34.0))).on_hover_text(tr!("Đóng (Esc)", "Close (Esc)")).clicked() {
                close = true;
            }
            if child.add(egui::Button::new(RichText::new(format!("{:.0}%", v.zoom * 100.0)).color(Color32::WHITE)).fill(Color32::from_white_alpha(28)).min_size(Vec2::new(64.0, 34.0))).on_hover_text(tr!("Về kích thước vừa khung (0)", "Fit to window (0)")).clicked() {
                v.zoom = 1.0;
                v.offset = Vec2::ZERO;
            }
            if child.add(egui::Button::new(RichText::new("+").size(18.0).color(Color32::WHITE)).fill(Color32::from_white_alpha(28)).min_size(Vec2::new(36.0, 34.0))).on_hover_text(tr!("Phóng to (+)", "Zoom in (+)")).clicked() {
                v.zoom = (v.zoom * 1.25).min(24.0);
            }
            if child.add(egui::Button::new(RichText::new("−").size(18.0).color(Color32::WHITE)).fill(Color32::from_white_alpha(28)).min_size(Vec2::new(36.0, 34.0))).on_hover_text(tr!("Thu nhỏ (-)", "Zoom out (-)")).clicked() {
                v.zoom = (v.zoom / 1.25).max(0.2);
            }
            if child.add(egui::Button::new(RichText::new(tr!("Lưu", "Save")).color(Color32::WHITE)).fill(Color32::from_white_alpha(28)).min_size(Vec2::new(56.0, 34.0))).on_hover_text(tr!("Lưu ảnh về máy", "Save image to device")).clicked() {
                // local file or remote url; saved from a worker thread so the window never blocks
                let source = v.items[v.index].1.clone();
                let ext = crate::cache::cached_path(&source)
                    .and_then(|p| p.extension().and_then(|e| e.to_str()).map(str::to_owned))
                    .or_else(|| {
                        std::path::Path::new(source.split(['?', '#']).next().unwrap_or(""))
                            .extension()
                            .and_then(|e| e.to_str())
                            .map(str::to_owned)
                    })
                    .unwrap_or_else(|| "jpg".to_string());
                std::thread::spawn(move || {
                    if let Some(dest) = rfd::FileDialog::new().set_title(tr!("Lưu ảnh", "Save image")).set_file_name(format!("russenger.{ext}")).save_file() {
                        let _ = crate::cache::save_to(&source, &dest);
                    }
                });
            }

            // previous / next
            if n > 1 {
                for (dir, glyph, x) in [(-1i32, "‹", screen.left() + 16.0), (1, "›", screen.right() - 60.0)] {
                    let enabled = if dir < 0 { v.index > 0 } else { v.index + 1 < n };
                    if !enabled {
                        continue;
                    }
                    let r = egui::Rect::from_min_size(egui::pos2(x, screen.center().y - 22.0), Vec2::new(44.0, 44.0));
                    let resp = ui.allocate_rect(r, Sense::click());
                    let a = if resp.hovered() { 70 } else { 38 };
                    ui.painter().circle_filled(r.center(), 22.0, Color32::from_white_alpha(a));
                    ui.painter().text(r.center() - Vec2::new(0.0, 2.0), Align2::CENTER_CENTER, glyph, egui::FontId::proportional(26.0), Color32::WHITE);
                    if resp.clicked() {
                        v.index = (v.index as i32 + dir) as usize;
                        v.zoom = 1.0;
                        v.offset = Vec2::ZERO;
                    }
                }
            }
            ui.painter().text(egui::pos2(screen.center().x, screen.bottom() - 22.0), Align2::CENTER_CENTER, tr!("Cuộn để phóng to · kéo để di chuyển · nhấp đúp để phóng to nhanh · ← → chuyển ảnh", "Scroll to zoom · drag to pan · double-click to zoom · ← → switch images"), theme::body(ui, 12.0), Color32::from_white_alpha(120));
        });

        if close {
            self.viewer = None;
        }
        if let Some(source) = copy_image {
            self.handle(Action::CopyImage(source));
        }
    }

    fn compose_bar(&self, ui: &mut egui::Ui, p: &'static Palette, title: &str, preview: &str, actions: &mut Vec<Action>) {
        let title_font = theme::semibold(ui, 12.5);
        let preview_font = theme::body(ui, 12.5);
        let title_h = ui.fonts(|fonts| fonts.row_height(&title_font));
        let preview_h = ui.fonts(|fonts| fonts.row_height(&preview_font)).max(14.0 * theme::text_scale(ui) + 1.0);
        let height = (title_h + preview_h).max(34.0);
        ui.allocate_ui_with_layout(Vec2::new(ui.available_width(), height), Layout::right_to_left(Align::Center), |ui| {
            if ui.add(egui::Button::new(RichText::new("×").color(p.secondary)).frame(false)).clicked() {
                actions.push(Action::CancelCompose);
            }
            let (rect, _) = ui.allocate_exact_size(Vec2::new(ui.available_width().max(0.0), height), Sense::hover());
            let bar = egui::Rect::from_min_size(rect.min, Vec2::new(3.0, height));
            ui.painter().rect_filled(bar, CornerRadius::same(2), p.accent);
            let origin = rect.min + Vec2::new(11.0, (height - title_h - preview_h) * 0.5);
            let width = rect.right() - origin.x;
            if width > 0.0 {
                ui.painter().text(origin, Align2::LEFT_TOP, fit_text(ui, title, &title_font, width), title_font, p.accent);
                paint_preview_line(ui, origin + Vec2::new(0.0, title_h), preview.lines().next().unwrap_or(""), width, preview_font, p.secondary);
            }
        });
        ui.add_space(6.0);
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_message(&self, ui: &mut egui::Ui, p: &'static Palette, th: &str, m: &Message, meta: &RowMeta, max_w: f32, is_group: bool, actions: &mut Vec<Action>) -> bool {
        if m.system {
            chip(ui, &m.text, p.chip);
            return false;
        }
        let mine = m.sender == self.store.self_id;
        let is_sticker = m.media_kind.as_deref() == Some("sticker") && m.media_ref.is_some();
        // up to three emoji and nothing else are shown big, without a bubble
        let emoji_big = m.media_ref.is_none() && m.link.is_none() && crate::emoji::only_emoji(&m.text).map(|n| n <= 3).unwrap_or(false);
        let bare = is_sticker || emoji_big;
        let fill = if bare { Color32::TRANSPARENT } else if mine { p.bubble_out } else { p.bubble_in };
        let layout = if mine { Layout::right_to_left(Align::Min) } else { Layout::left_to_right(Align::Min) };
        let side_pad = 14.0;
        let avatar_col = if !mine && is_group { 38.0 } else { 0.0 };
        let mut pending_media = false;

        ui.with_layout(layout, |ui| {
            ui.add_space(side_pad);
            if avatar_col > 0.0 {
                ui.add_space(avatar_col);
            }
            let scope = ui.scope(|ui| {
                ui.set_max_width(max_w.min(ui.available_width() - side_pad).max(1.0));
                // own messages hug the right edge of the scope, others the left
                ui.with_layout(Layout::top_down(if mine { Align::Max } else { Align::Min }), |ui| {
                    ui.spacing_mut().item_spacing.y = 3.0;
                    // per-corner radii: tight corners where neighbours stack
                    let big = 16u8;
                    let small = 5u8;
                    let tail = 3u8;
                    let top_adj = if meta.first { big } else { small };
                    let bot_adj = if meta.last { tail } else { small };
                    let cr = if mine {
                        CornerRadius { nw: big, ne: top_adj, sw: big, se: bot_adj }
                    } else {
                        CornerRadius { nw: top_adj, ne: big, sw: bot_adj, se: big }
                    };

                    let imageish = matches!(m.media_kind.as_deref(), Some("photo" | "image" | "sticker" | "gif")) && m.media_ref.is_some();
                    // the "📷 Photo" / "🔗 Link" style label is only a stand-in until the picture or card is available
                    let has_text = !m.text.is_empty() && !((m.media_ref.is_some() || m.link.is_some()) && is_placeholder(&m.text));
                    let time = if m.pending { tr!("Đang gửi…", "Sending…").to_owned() } else { hhmm(m.ts) };
                    let status = mine.then_some(if m.pending { Icon::Pending } else { Icon::Check });
                    let time_col = if mine && !bare { p.time_out } else { p.secondary };

                    // clickable areas inside the bubble (link card, picture); the bubble itself also
                    // senses clicks, so these are resolved from its click position afterwards
                    let mut hits: Vec<(egui::Rect, Hit)> = Vec::new();
                    let mut quote_rect = None;
                    let mut overlay_time_drawn = false;
                    let frame_resp = egui::Frame::new().fill(fill).corner_radius(cr).inner_margin(Margin::symmetric(10, 6)).show(ui, |ui| {
                        if !mine && is_group && meta.first {
                            ui.label(RichText::new(self.store.sender_name(&m.sender)).font(theme::semibold(ui, 13.0)).color(theme::avatar_color(&m.sender)));
                        }
                        if m.reply_text.is_some() || m.reply_id.is_some() {
                            let quote = m.reply_text.as_deref().unwrap_or(tr!("Tin nhắn được trích dẫn", "Quoted message"));
                            let r = egui::Frame::new().fill(p.accent.gamma_multiply(0.18)).corner_radius(CornerRadius::same(4)).inner_margin(Margin { left: 9, right: 6, top: 3, bottom: 3 }).show(ui, |ui| {
                                draw_emoji_text(ui, preview_excerpt(quote, 120), theme::body(ui, 12.5),
                                    if mine { p.text_out } else { p.text }, 14.0 * theme::text_scale(ui), false);
                            });
                            let rr = r.response.rect;
                            let bar = if mine { p.text_out } else { p.accent };
                            ui.painter().rect_filled(egui::Rect::from_min_size(rr.left_top(), Vec2::new(3.0, rr.height())), CornerRadius::same(2), bar);
                            quote_rect = Some(rr);
                        }
                        // shared link / reel / post: a card with picture, source, title and the link itself
                        if let Some(l) = &m.link {
                            let fg = if mine { p.text_out } else { p.text };
                            let sub = if mine { p.time_out } else { p.secondary };
                            let card = egui::Frame::new().fill(Color32::from_black_alpha(55)).corner_radius(CornerRadius::same(10)).show(ui, |ui| {
                                let width = ui.available_width().min(280.0);
                                ui.set_max_width(width);
                                if !l.image.is_empty() {
                                    let link_max = Vec2::new(width.max(1.0), 170.0);
                                    let link_img = egui::Image::new(media_uri(&l.image)).fit_to_original_size(1.0).max_size(link_max).corner_radius(CornerRadius { nw: 10, ne: 10, sw: 0, se: 0 });
                                    if matches!(link_img.load_for_size(ui.ctx(), link_max), Ok(egui::load::TexturePoll::Pending { .. })) {
                                        pending_media = true;
                                    }
                                    ui.add(link_img);
                                }
                                egui::Frame::new().inner_margin(Margin::symmetric(9, 6)).show(ui, |ui| {
                                    ui.spacing_mut().item_spacing.y = 2.0;
                                    let domain = l.domain();
                                    let src = if !l.source.is_empty() { l.source.clone() } else { domain.clone() };
                                    if !src.is_empty() {
                                        ui.label(RichText::new(src.to_uppercase()).font(theme::body(ui, 10.5)).color(sub));
                                    }
                                    if !l.title.is_empty() {
                                        draw_emoji_text(ui, &l.title, theme::semibold(ui, 13.5), fg, 15.0 * theme::text_scale(ui), false);
                                    }
                                    let desc = if !l.description.is_empty() { &l.description } else { &l.subtitle };
                                    if !desc.is_empty() {
                                        draw_emoji_text(ui, preview_excerpt(desc, 160), theme::body(ui, 12.5), sub, 14.0 * theme::text_scale(ui), false);
                                    }
                                    if !l.url.is_empty() {
                                        ui.add(egui::Label::new(RichText::new(&l.url).font(theme::body(ui, 11.5)).color(if mine { p.text_out } else { p.link }).underline()).truncate());
                                    }
                                });
                            });
                            if !l.url.is_empty() {
                                hits.push((card.response.rect, Hit::Url(l.url.clone())));
                            }
                        }
                        if let (Some(_), Some(r)) = (&m.media_kind, &m.media_ref) {
                            if imageish && !crate::cache::exists(r) {
                                ui.label(RichText::new(tr!("Ảnh đã bị xóa khỏi bộ nhớ đệm", "This photo is no longer cached")).font(theme::body(ui, 12.5)).color(time_col));
                            } else if imageish {
                                let limit = if is_sticker { Vec2::splat(120.0) } else { Vec2::new(280.0, 320.0) };
                                let max_size = Vec2::new(limit.x.min(ui.available_width()).max(1.0), limit.y);
                                let corner = CornerRadius::same(if is_sticker { 0 } else { 10 });
                                let image = egui::Image::new(media_uri(r)).fit_to_original_size(1.0).max_size(max_size).corner_radius(corner);
                                match image.load_for_size(ui.ctx(), max_size) {
                                    Ok(egui::load::TexturePoll::Ready { texture }) => {
                                        let size = fit_within(texture.size, max_size);
                                        let (img_rect, resp) = ui.allocate_exact_size(size, Sense::click());
                                        egui::Image::from_texture(texture).maintain_aspect_ratio(false).corner_radius(corner).paint_at(ui, img_rect);
                                        if !has_text && !is_sticker {
                                            let galley = ui.painter().layout_no_wrap(time.clone(), theme::body(ui, 11.0), Color32::WHITE);
                                            let width = galley.size().x + if status.is_some() { 15.0 } else { 0.0 };
                                            if img_rect.width() >= width + 18.0 && img_rect.height() >= galley.size().y + 12.0 {
                                                let pill = egui::Rect::from_min_size(
                                                    img_rect.right_bottom() - Vec2::new(width + 14.0, galley.size().y + 8.0),
                                                    Vec2::new(width + 10.0, galley.size().y + 4.0),
                                                );
                                                ui.painter().rect_filled(pill, CornerRadius::same(9), Color32::from_black_alpha(120));
                                                paint_message_time(ui, pill.min + Vec2::new(5.0, 2.0), galley, Color32::WHITE, status);
                                                overlay_time_drawn = true;
                                            }
                                        }
                                        if !is_sticker {
                                            hits.push((resp.rect, Hit::Image(m.id.clone())));
                                        }
                                    }
                                    Ok(egui::load::TexturePoll::Pending { size }) => {
                                        pending_media = true;
                                        let placeholder = size
                                            .map(|s| fit_within(s, max_size))
                                            .unwrap_or_else(|| if is_sticker { Vec2::splat(120.0_f32.min(max_size.x)) } else { Vec2::new(200.0_f32.min(max_size.x), 150.0) });
                                        let (img_rect, _) = ui.allocate_exact_size(placeholder, Sense::hover());
                                        if !is_sticker {
                                            ui.painter().rect_filled(img_rect, corner, Color32::from_black_alpha(38));
                                        }
                                        ui.put(egui::Rect::from_center_size(img_rect.center(), Vec2::splat(20.0)), egui::Spinner::new().size(18.0));
                                        if !has_text && !is_sticker {
                                            let galley = ui.painter().layout_no_wrap(time.clone(), theme::body(ui, 11.0), Color32::WHITE);
                                            let width = galley.size().x + if status.is_some() { 15.0 } else { 0.0 };
                                            if img_rect.width() >= width + 18.0 && img_rect.height() >= galley.size().y + 12.0 {
                                                let pill = egui::Rect::from_min_size(
                                                    img_rect.right_bottom() - Vec2::new(width + 14.0, galley.size().y + 8.0),
                                                    Vec2::new(width + 10.0, galley.size().y + 4.0),
                                                );
                                                ui.painter().rect_filled(pill, CornerRadius::same(9), Color32::from_black_alpha(120));
                                                paint_message_time(ui, pill.min + Vec2::new(5.0, 2.0), galley, Color32::WHITE, status);
                                                overlay_time_drawn = true;
                                            }
                                        }
                                    }
                                    Err(_) => {
                                        ui.label(RichText::new(tr!("Không tải được ảnh", "Could not load image")).font(theme::body(ui, 12.5)).color(time_col));
                                    }
                                }
                            } else if let Some(thumb) = self.store.media.get(&format!("{}~t", m.id)).map(|(_, t)| t).filter(|t| m.media_kind.as_deref() == Some("video") && crate::cache::exists(t) && crate::cache::exists(r)) {
                                let max_size = Vec2::new(280.0_f32.min(ui.available_width()), 320.0);
                                let resp = ui.add(egui::Image::new(media_uri(thumb)).fit_to_original_size(4.0).max_size(max_size).corner_radius(CornerRadius::same(10)).sense(Sense::click()));
                                let c = resp.rect.center();
                                ui.painter().circle_filled(c, 22.0, Color32::from_black_alpha(150));
                                let tri = vec![c + Vec2::new(-7.0, -10.0), c + Vec2::new(11.0, 0.0), c + Vec2::new(-7.0, 10.0)];
                                ui.painter().add(egui::Shape::convex_polygon(tri, Color32::WHITE, egui::Stroke::NONE));
                                hits.push((resp.rect, Hit::Play(r.clone())));
                            } else if let Some(kind) = &m.media_kind {
                                let label = match kind.as_str() {
                                    "video" => tr!("▶ Phát video", "▶ Play video"),
                                    "audio" => tr!("▶ Phát âm thanh", "▶ Play audio"),
                                    _ => tr!("Lưu tệp…", "Save file…"),
                                };
                                if !crate::cache::exists(r) {
                                    ui.label(RichText::new(tr!("Tệp đã bị xóa khỏi bộ nhớ đệm", "This file is no longer cached")).font(theme::body(ui, 12.5)).color(time_col));
                                } else {
                                    let b = ui.button(label);
                                    hits.push((b.rect, if matches!(kind.as_str(), "video" | "audio") { Hit::Play(r.clone()) } else { Hit::File(r.clone()) }));
                                }
                            }
                        }
                        if has_text {
                            let text = if m.text == "💟 Sticker" { "Sticker" } else { &m.text };
                            let fg = if mine && !bare { p.text_out } else { p.text };
                            let size = if emoji_big { 40.0 } else { 19.0 };
                            draw_emoji_text(ui, text, theme::body(ui, 14.5), fg, size, ui.style().interaction.selectable_labels);
                        }
                        if !overlay_time_drawn {
                            let galley = ui.painter().layout_no_wrap(time.clone(), theme::body(ui, 11.0), time_col);
                            let width = galley.size().x + if status.is_some() { 15.0 } else { 0.0 };
                            let (rect, _) = ui.allocate_exact_size(Vec2::new(width, galley.size().y.max(12.0)), Sense::hover());
                            paint_message_time(ui, rect.min, galley, time_col, status);
                        }
                    });
                    let rect = frame_resp.response.rect;
                    if self.quote_highlight.as_ref().is_some_and(|(id, until)| id == &m.id && Instant::now() < *until) {
                        ui.painter().rect_stroke(rect, cr, egui::Stroke::new(2.0_f32, p.accent), egui::StrokeKind::Inside);
                    }

                    // A reaction pill toggles that emoji and lists its actors on hover.
                    if !m.reactions.is_empty() {
                        let mut groups: Vec<(&str, Vec<&str>)> = Vec::new();
                        for (actor, emoji) in &m.reactions {
                            if let Some((_, actors)) = groups.iter_mut().find(|(key, _)| *key == emoji) {
                                actors.push(actor);
                            } else {
                                groups.push((emoji, vec![actor]));
                            }
                        }
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing.x = 4.0;
                            for (emoji, actors) in groups {
                                let mine_here = actors.contains(&self.store.self_id.as_str());
                                let color = if mine_here { p.accent } else { p.input };
                                let count = actors.len();
                                let icon = egui::Image::new(crate::emoji::uri(emoji)).fit_to_exact_size(Vec2::splat(16.0)).alt_text(emoji);
                                let button = if count > 1 {
                                    let text = RichText::new(count.to_string()).font(theme::body(ui, 12.5)).color(if mine_here { Color32::WHITE } else { p.text });
                                    egui::Button::image_and_text(icon, text)
                                } else {
                                    egui::Button::image(icon)
                                }
                                .fill(color)
                                .corner_radius(CornerRadius::same(12))
                                .small();
                                let response = ui.add(button).on_hover_ui(|ui| {
                                    let mut names: Vec<&str> = actors.iter().map(|&actor| {
                                        if actor == self.store.self_id {
                                            tr!("Bạn", "You")
                                        } else if let Some(name) = self.store.contacts.get(actor) {
                                            name.as_str()
                                        } else {
                                            if !self.requested.contains(actor) {
                                                actions.push(Action::ResolveReactionActor(actor.to_owned()));
                                            }
                                            tr!("Thành viên chưa rõ tên", "Unknown member")
                                        }
                                    }).collect();
                                    names.sort_unstable();
                                    ui.set_max_width(240.0);
                                    egui::ScrollArea::vertical().max_height(180.0).show(ui, |ui| {
                                        for name in names {
                                            ui.label(name);
                                        }
                                    });
                                });
                                if response.clicked() {
                                    let emoji = if mine_here { String::new() } else { emoji.to_owned() };
                                    actions.push(Action::React { thread: th.to_string(), id: m.id.clone(), emoji, from_me: mine });
                                }
                            }
                        });
                    }

                    let resp = frame_resp.response.interact(Sense::click());
                    if let Some(rect) = quote_rect {
                        let quote_id = ui.make_persistent_id((th, &m.id, "quote"));
                        let quote = ui.interact(rect, quote_id, Sense::click())
                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                            .on_hover_text(tr!("Đến tin nhắn gốc", "Jump to original message"));
                        if quote.clicked() {
                            actions.push(Action::JumpToQuote { thread: th.to_owned(), reply: m.id.clone() });
                        }
                    }
                    if let Some(pos) = resp.interact_pointer_pos() {
                        if resp.hovered() && hits.iter().any(|(r, _)| r.contains(pos)) {
                            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                        }
                        if resp.clicked() {
                            if let Some((_, hit)) = hits.iter().find(|(r, _)| r.contains(pos)) {
                                actions.push(match hit {
                                    Hit::Url(u) => Action::OpenUrl(u.clone()),
                                    Hit::File(u) => Action::SaveFile(u.clone()),
                                    Hit::Image(id) => Action::ViewImage { thread: th.to_string(), id: id.clone() },
                                    Hit::Play(r) => Action::Play(r.clone()),
                                });
                            }
                        }
                    } else if resp.hovered() {
                        if let Some(pos) = ui.ctx().pointer_hover_pos() {
                            if hits.iter().any(|(r, _)| r.contains(pos)) {
                                ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                            }
                        }
                    }
                    if !m.pending && resp.double_clicked() {
                        actions.push(Action::StartReply { id: m.id.clone(), text: m.text.clone(), sender: m.sender.clone() });
                    }
                    resp.context_menu(|ui| {
                        if m.pending {
                            ui.label(tr!("Đang gửi…", "Sending…"));
                            if ui.button(tr!("Sao chép", "Copy")).clicked() {
                                ui.ctx().copy_text(m.text.clone());
                                ui.close_menu();
                            }
                            return;
                        }
                        ui.horizontal(|ui| {
                            for e in REACTIONS {
                                let pic = egui::Image::new(crate::emoji::uri(e)).fit_to_exact_size(Vec2::splat(24.0)).alt_text(e.to_string());
                                if ui.add(egui::Button::image(pic).frame(false)).clicked() {
                                    actions.push(Action::React { thread: th.to_string(), id: m.id.clone(), emoji: e.to_string(), from_me: mine });
                                    ui.close_menu();
                                }
                            }
                        });
                        if ui.button(tr!("↩ Trả lời", "↩ Reply")).clicked() {
                            actions.push(Action::StartReply { id: m.id.clone(), text: m.text.clone(), sender: m.sender.clone() });
                            ui.close_menu();
                        }
                        if imageish {
                            if let Some(source) = &m.media_ref {
                                if ui.button(tr!("Sao chép ảnh", "Copy image")).clicked() {
                                    actions.push(Action::CopyImage(source.clone()));
                                    ui.close_menu();
                                }
                            }
                        }
                        if !m.text.is_empty() && !is_placeholder(&m.text) && ui.button(if imageish { tr!("Sao chép chú thích", "Copy caption") } else { tr!("Sao chép", "Copy") }).clicked() {
                            actions.push(Action::Copy(m.text.clone()));
                            ui.close_menu();
                        }
                        if mine && !m.pending {
                            if !m.text.is_empty() && ui.button(tr!("Sửa", "Edit")).clicked() {
                                actions.push(Action::StartEdit { id: m.id.clone(), text: m.text.clone() });
                                ui.close_menu();
                            }
                            if ui.button(RichText::new(tr!("Thu hồi", "Unsend")).color(p.danger)).clicked() {
                                actions.push(Action::Unsend { thread: th.to_string(), id: m.id.clone() });
                                ui.close_menu();
                            }
                        }
                    });
                });
            });

            // group avatar next to the last bubble of an incoming run
            if avatar_col > 0.0 && meta.last {
                let r = scope.response.rect;
                let av_rect = egui::Rect::from_min_size(egui::pos2(r.left() - 34.0, r.bottom() - 30.0), Vec2::splat(30.0));
                let mut child = ui.new_child(egui::UiBuilder::new().max_rect(av_rect));
                let name = self.store.sender_name(&m.sender);
                avatar(&mut child, self.store.avatars.get(&m.sender).map(|s| s.as_str()), &name, &m.sender, 30.0);
            }
        });
        pending_media
    }
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        // a click on a toast: bring the window forward and open that chat
        if let Some(th) = notify::take_open_request() {
            #[cfg(windows)]
            match self.hwnd {
                Some(h) if crate::tray::PARKED.load(std::sync::atomic::Ordering::Relaxed) => crate::tray::show(h),
                _ => {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
                    ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
                }
            }
            #[cfg(target_os = "macos")]
            crate::tray::show(ctx);
            if !th.is_empty() && th != "summary" && self.screen == Screen::Main && !self.reauth_required {
                let thread = self.store.canonical_thread(&th);
                if self.store.threads.contains_key(&thread) {
                    self.handle(Action::Select(thread));
                }
            }
        }
        self.pump_session_verification();
        self.pump_events();
        if self.memory_checked.elapsed() >= Duration::from_secs(5) {
            cache::trim_image_memory(ctx);
            self.store.release_inactive_history(self.selected.as_deref());
            self.memory_checked = Instant::now();
        }
        ctx.request_repaint_after(Duration::from_secs(5));
        self.store.expire_typing(Instant::now());
        self.pump_login();
        self.pump_image_copy();
        self.check_encrypted_inbox_history();

        // resolve names/avatars for people we only know by id
        if self.store.ready && self.backend.is_some() {
            let unknown: Vec<String> = self
                .store
                .threads
                .values()
                .filter(|t| t.name.is_empty())
                .map(|t| t.contact.clone().unwrap_or_else(|| t.id.trim_start_matches("e:").to_string()))
                .filter(|k| !self.store.contacts.contains_key(k) && !self.requested.contains(k))
                .take(5)
                .collect();
            for k in unknown {
                self.requested.insert(k.clone());
                if let Ok(n) = k.parse::<i64>() {
                    self.send_cmd(json!({"cmd": "fetchContact", "id": n}));
                }
            }
            if let Some(th) = &self.selected {
                let typing = self.store.typing.get(th);
                let typing_senders = typing.into_iter().flat_map(|senders| senders.keys());
                let members = self.store.participants.get(th).into_iter().flatten()
                    .map(|(cid, _)| cid)
                    .filter(|cid| !typing.is_some_and(|senders| senders.contains_key(*cid)));
                let unknown_members: Vec<String> = typing_senders.chain(members)
                    .filter(|cid| *cid != &self.store.self_id && !self.store.contacts.contains_key(*cid) && !self.requested.contains(*cid))
                    .take(5)
                    .cloned()
                    .collect();
                for cid in unknown_members {
                    self.requested.insert(cid.clone());
                    if let Ok(n) = cid.parse::<i64>() {
                        self.send_cmd(json!({"cmd": "fetchContact", "id": n}));
                    }
                }
            }
        }

        // the first sync only has the newest chats: ask for older pages once, after the list is in
        if self.store.ready && !self.more_threads_asked && self.backend.is_some() && self.backend_started.elapsed() > Duration::from_secs(6) {
            self.more_threads_asked = true;
            self.ask_more_threads();
        }

        // ask whether encrypted history can be restored, once the encrypted channel had time to connect
        if self.store.ready && !self.history_asked && self.backend.is_some() && self.backend_started.elapsed() > Duration::from_secs(8) {
            self.history_asked = true;
            self.send_cmd(json!({"cmd": "historyStatus"}));
        }

        // encrypted threads can only be repaired once the history state is known
        if let Some(th) = self.selected.clone() {
            if th.starts_with("e:") && !self.repaired.contains(&th) {
                self.repair_media(&th);
            }
        }

        #[cfg(target_os = "macos")]
        if crate::notify::QUIT_REQUESTED.load(std::sync::atomic::Ordering::Relaxed) {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            return;
        }
        // the close button hides the window into the tray instead of quitting
        if self.tray_on && self.tray.is_some() && ctx.input(|i| i.viewport().close_requested()) {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            #[cfg(windows)]
            if let Some(h) = self.hwnd {
                crate::tray::hide(h);
            }
            #[cfg(target_os = "macos")]
            crate::tray::hide(ctx);
        }

        #[cfg(target_os = "macos")]
        let paste_image = self.paste_monitor.as_ref().is_some_and(|monitor| monitor.take())
            && ctx.memory(|memory| memory.focused().is_none_or(|id| id == egui::Id::new("composer")));

        if let Some(viewer) = &self.viewer {
            let copy = ctx.input_mut(|input| {
                let previous = input.events.len();
                input.events.retain(|event| !matches!(event, egui::Event::Copy));
                input.events.len() != previous
            });
            if copy {
                if let Some((_, source)) = viewer.items.get(viewer.index) {
                    self.copy_image(source.clone());
                }
            }
        }

        // Files dragged onto the window or pasted from the clipboard.
        if let Some(thread) = self.selected.clone().filter(|_| {
            self.screen == Screen::Main && !self.reauth_required && self.outgoing.is_none()
                && !self.settings_open && self.viewer.is_none()
        }) {
            let files: Vec<_> = if self.backend.is_some() {
                ctx.input(|input| input.raw.dropped_files.iter()
                    .filter_map(|file| file.path.clone().map(|path| (path, false))).collect())
            } else {
                Vec::new()
            };
            if !files.is_empty() {
                self.outgoing = Some(OutgoingFiles { thread, files });
            } else {
                #[cfg(windows)]
                {
                    // like macOS: only a paste into the composer (or with nothing focused) sends an
                    // image, so Ctrl+V in the search box never opens the attachment dialog
                    let down = ctx.input(|i| i.focused)
                        && ctx.memory(|memory| memory.focused().is_none_or(|id| id == egui::Id::new("composer")))
                        && unsafe {
                            use windows_sys::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState;
                            GetAsyncKeyState(0x11) < 0 && GetAsyncKeyState(0x56) < 0
                        };
                    if down && !self.paste_down {
                        self.paste_clipboard_image(thread);
                    }
                    self.paste_down = down;
                }
                #[cfg(target_os = "macos")]
                if paste_image {
                    self.paste_clipboard_image(thread);
                }
            }
        }

        // keep the open thread read while the window is focused (incl. after refreshThread brings in new messages)
        let focused = ctx.input(|i| i.focused)
            && !crate::tray::PARKED.load(std::sync::atomic::Ordering::Relaxed);
        if focused && !self.reauth_required {
            if let Some(th) = self.selected.clone() {
                let latest_in = self.latest_incoming_id(&th);
                let new_in_msg = th.starts_with("e:") && !latest_in.is_empty() && self.last_read_msg_id.get(&th) != Some(&latest_in);
                let needs_read = self
                    .store
                    .threads
                    .get(&th)
                    .map(|t| {
                        t.unread
                            || (self.store.ready && (t.read_up_to > t.synced_read_up_to || t.last_activity > t.synced_read_up_to || new_in_msg))
                    })
                    .unwrap_or(false);
                if needs_read {
                    self.mark_read(&th);
                }
            }
        }

        // Sync any threads that were already read locally while offline/connecting (or before closing the app)
        // so Facebook's server watermark catches up and never resurrects them as unread on next start.
        if self.store.ready && self.backend.is_some() && !self.reauth_required {
            let now = Instant::now();
            let retries: Vec<String> = self.read_receipts.iter()
                .filter(|(_, receipt)| receipt.request_id.is_none()
                    && receipt.failures < READ_ATTEMPT_LIMIT
                    && receipt.retry_at.is_none_or(|at| at <= now))
                .map(|(thread, _)| self.store.canonical_thread(thread))
                .collect();
            for thread in retries {
                self.sync_read_receipt(&thread);
            }
        }
        if self.store.ready && self.backend.is_some() && !self.reauth_required && self.backend_started.elapsed() > Duration::from_secs(5) {
            let unsynced: Vec<String> = self
                .store
                .threads
                .values()
                .filter(|t| !t.unread && t.read_up_to > t.synced_read_up_to)
                .filter(|t| !self.read_receipts.keys().any(|key| self.store.canonical_thread(key) == t.id))
                .map(|t| t.id.clone())
                .take(5)
                .collect();
            for th in unsynced {
                self.sync_read_receipt(&th);
            }
        }

        // Only suppress the visible conversation. Batch nearby arrivals into one toast.
        if focused {
            let selected = self.selected.as_deref();
            self.store.notifications.retain(|(thread, _, _)| Some(thread.as_str()) != selected);
        }
        if self.store.notifications.is_empty() {
            self.pending_since = None;
        } else {
            let since = *self.pending_since.get_or_insert_with(Instant::now);
            let ready_at = (since + Duration::from_millis(1500)).max(self.last_toast + Duration::from_secs(4));
            if Instant::now() >= ready_at {
                let batch = std::mem::take(&mut self.store.notifications);
                self.pending_since = None;
                let (t, b, tag) = summarize_notifications(&batch);
                notify::toast_for(&t, &b, &tag, &tag);
                self.last_toast = Instant::now();
            } else {
                ctx.request_repaint_after(ready_at - Instant::now());
            }
        }

        let unread = self.store.threads.values().filter(|t| t.unread && !t.muted).count();
        let title = if unread > 0 { format!("Russenger ({unread})") } else { "Russenger".to_string() };
        if title != self.last_title {
            // sending a viewport command repaints the window, so only do it when the title changes
            ctx.send_viewport_cmd(egui::ViewportCommand::Title(title.clone()));
            self.last_title = title;
        }

        match self.screen {
            Screen::Login => {
                self.unread_list_members.clear();
                self.draw_login(ctx);
            }
            Screen::Main => {
                if self.reauth_required {
                    self.draw_main(ctx);
                    self.draw_reauth(ctx);
                    return;
                }
                self.draw_main(ctx);
                if self.settings_open {
                    self.draw_settings(ctx);
                }
                if self.outgoing.is_some() {
                    self.draw_outgoing(ctx);
                }
                if self.viewer.is_some() {
                    self.draw_viewer(ctx);
                }
                self.draw_image_copy_status(ctx);
            }
        }
    }
}

#[cfg(test)]
mod mention_tests {
    use super::*;

    #[test]
    fn chat_previews_use_plain_attachment_labels_and_keep_emoji_messages() {
        assert_eq!(chat_preview_text("Long: 📷 Photo"), "Ảnh");
        assert_eq!(chat_preview_text("🎬 Video"), "Video");
        assert_eq!(chat_preview_text("Long: 🤣"), "Long: 🤣");
        assert_eq!(chat_preview_text("Long: gửi video nhé"), "Long: gửi video nhé");
    }

    #[test]
    fn vietnamese_folding_and_query_detection() {
        assert_eq!(fold_vi("Nguyễn Văn Nhật Hiền"), "nguyen van nhat hien");
        assert_eq!(fold_vi("Đặng Quốc"), "dang quoc");
        assert_eq!(match_mention_tier("Nguyễn Văn Nhật Hiền", None, "hien"), Some(1));
        assert_eq!(match_mention_tier("Nguyễn Văn Nhật Hiền", None, "nguyen van"), Some(2));

        // Plain '@' at start or after space opens query
        let q1 = active_mention_query("@", 1).unwrap();
        assert_eq!((q1.0, q1.3.as_str()), (0, ""));

        let s = "ê @nhật hi";
        let q2 = active_mention_query(s, s.chars().count()).unwrap();
        assert_eq!((q2.0, q2.3.as_str()), (2, "nhật hi"));

        // Email address must NOT trigger @mention popup
        let email = "mail abc@gmail.com";
        assert!(active_mention_query(email, email.chars().count()).is_none());
    }

    #[test]
    fn center_square_uv_crops_rectangular_avatars_without_stretching() {
        let wide = center_square_uv(Vec2::new(200.0, 100.0));
        assert!((wide.min.x - 0.25).abs() < 1e-5 && (wide.max.x - 0.75).abs() < 1e-5);
        assert_eq!((wide.min.y, wide.max.y), (0.0, 1.0));

        let tall = center_square_uv(Vec2::new(100.0, 400.0));
        assert_eq!((tall.min.x, tall.max.x), (0.0, 1.0));
        assert!((tall.min.y - 0.375).abs() < 1e-5 && (tall.max.y - 0.625).abs() < 1e-5);
    }

    #[test]
    fn reply_preview_leaves_room_for_the_input_and_chat() {
        for (width, height, scale) in [(680.0, 720.0, 1.0), (320.0, 480.0, 1.4)] {
            let ctx = egui::Context::default();
            crate::install_fonts(&ctx);
            theme::set_text_scale(&ctx, scale);
            let app = test_app(ctx.clone(), Store::default());
            let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(width, height));
            let mut row_height = 0.0;
            for _ in 0..3 {
                let _ = ctx.run(egui::RawInput { screen_rect: Some(screen), ..Default::default() }, |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        egui::TopBottomPanel::bottom("reply_test").show_inside(ui, |ui| {
                            let top = ui.next_widget_position().y;
                            app.compose_bar(ui, theme::palette(true), "Trả lời Long", "Nội dung được trích dẫn 👍\n".repeat(8).as_str(), &mut Vec::new());
                            row_height = ui.next_widget_position().y - top;
                            ui.text_edit_singleline(&mut String::new());
                        });
                    });
                });
            }
            assert!(row_height < 60.0 * scale, "reply preview took {row_height} points");
        }
    }

    #[test]
    fn outgoing_emoji_bubbles_stay_compact_and_left_to_right() {
        let ctx = egui::Context::default();
        egui_extras::install_image_loaders(&ctx);
        let mut frame_rect = egui::Rect::NOTHING;
        let _ = ctx.run(egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(800.0, 600.0))),
            ..Default::default()
        }, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                ui.set_max_width(500.0);
                ui.with_layout(Layout::top_down(Align::Max), |ui| {
                    let resp = egui::Frame::new().inner_margin(Margin::symmetric(10, 6)).show(ui, |ui| {
                        draw_emoji_text(ui, "Ok nhé 👍", FontId::proportional(14.5), Color32::WHITE, 19.0, true);
                    });
                    frame_rect = resp.response.rect;
                });
            });
        });
        // Must hug the right edge tightly rather than blowing up to the full 500px max width.
        assert!(frame_rect.width() < 200.0, "expected compact outgoing bubble width, got {}", frame_rect.width());
        assert!(frame_rect.right() > 480.0, "expected outgoing bubble aligned to right edge, got {:?}", frame_rect);
    }

    fn test_app(ctx: egui::Context, store: Store) -> App {
        let (pick_tx, pick_rx) = channel();
        App {
            ctx: ctx.clone(),
            store,
            backend: None,
            screen: Screen::Main,
            cookies: None,
            paste: String::new(),
            login_status: String::new(),
            login_rx: None,
            pending_session: None,
            reauth_required: false,
            selected: Some("t_test".into()),
            input: String::new(),
            reply: None,
            editing: None,
            search: String::new(),
            tag: 0,
            last_toast: Instant::now(),
            reconnect_at: None,
            pick_tx,
            pick_rx,
            image_copy_rx: None,
            image_copy_feedback: None,
            requested: HashSet::new(),
            resolved_avatars: Default::default(),
            avatar_attempts: Default::default(),
            focus_input: false,
            pin: String::new(),
            history_asked: false,
            open_history_sync: Default::default(),
            older_loading: Default::default(),
            older_history_cursors: Default::default(),
            top_scrolls: 0,
            last_top_scroll: None,
            was_at_chat_top: false,
            next_inbox_history_check: Instant::now(),
            inbox_history_attempts: Default::default(),
            history_anchor: None,
            scroll_to_message: None,
            quote_highlight: None,
            pending_quote: None,
            more_threads_asked: false,
            backend_started: Instant::now(),
            dark: true,
            scroll_bottom: false,
            seen_len: 0,
            repaired: HashSet::new(),
            viewer: None,
            tab: Tab::Chats,
            emoji_open: false,
            sticker_open: false,
            retry: 0,
            last_title: String::new(),
            settings_open: false,
            text_scale: 100,
            cache_mb: 128,
            cache_used: 0,
            cache_checked: Instant::now(),
            memory_checked: Instant::now(),
            autostart: false,
            send_drafts: Default::default(),
            pending_since: None,
            row_heights: Default::default(),
            last_read_msg_id: Default::default(),
            read_receipts: Default::default(),
            read_request_id: 0,
            stuck_bottom: Default::default(),
            search_hits: Vec::new(),
            search_for: String::new(),
            outgoing: None,
            #[cfg(windows)]
            paste_down: false,
            #[cfg(target_os = "macos")]
            paste_monitor: None,
            tray: None,
            #[cfg(windows)]
            hwnd: None,
            tray_on: false,
            sidebar_w: 330.0,
            unread_only: false,
            unread_list_members: HashSet::new(),
            mention_idx: 0,
            mention_at: None,
            mention_dismissed_at: None,
            draft_mentions: Vec::new(),
            composer_menu: None,
        }
    }

    #[test]
    fn rejected_account_switch_preserves_the_saved_account_and_history() {
        let db = Db::open_memory().unwrap();
        db.set_account("123").unwrap();
        let mut app = test_app(egui::Context::default(), Store::with_db(Some(db)));
        app.screen = Screen::Login;
        app.store.apply(&json!({
            "type": "message",
            "thread": "456",
            "id": "saved-message",
            "text": "Saved under the prior account",
            "sender": "789",
            "ts": 1700000000000_i64
        }));
        app.paste = "c_user=456; xs=invalid".into();

        app.report_verification_failure(true, true);
        let db = app.store.db.as_ref().unwrap();
        assert_eq!(db.account().unwrap().as_deref(), Some("123"));
        assert!(db.has_account_data().unwrap());
        assert_eq!(db.search_messages("Saved under", 1)[0].0, "456");
        assert!(app.cookies.is_none());
        assert!(app.backend.is_none());
        assert!(app.screen == Screen::Login);
    }

    #[test]
    fn account_switch_preserves_history_when_credential_storage_fails() {
        let db = Db::open_memory().unwrap();
        db.set_account("123").unwrap();
        db.save_thread(&Thread { id: "old-chat".into(), ..Default::default() });
        let mut app = test_app(egui::Context::default(), Store::with_db(Some(db)));

        assert!(!app.prepare_verified_storage(Some("c_user=456; xs=verified"), "456", true, |_| false));
        let db = app.store.db.as_ref().unwrap();
        assert_eq!(db.account().unwrap().as_deref(), Some("123"));
        assert!(db.has_account_data().unwrap());
        assert!(app.store.threads.contains_key("old-chat"));
    }

    #[test]
    fn account_cleanup_removes_the_roaming_history_device_and_encryption_state() {
        let temp = std::env::temp_dir().join(format!("russenger-account-test-{}-{}", std::process::id(), now_ms()));
        let roaming = temp.join("AppData").join("Roaming").join("Relay");
        std::fs::create_dir_all(roaming.join("media")).unwrap();
        for name in HELPER_ACCOUNT_FILES {
            std::fs::write(roaming.join(name), b"prior account keys").unwrap();
        }
        std::fs::write(roaming.join("media").join("saved-image"), b"old image").unwrap();
        std::fs::write(roaming.join("unrelated.txt"), b"keep").unwrap();

        clear_helper_account_data(&roaming).unwrap();
        clear_helper_account_data(&roaming).unwrap();
        assert!(!roaming.join("history-device.json").exists());
        assert!(!roaming.join("wadevice.db").exists());
        assert!(!roaming.join("wadevice.db-wal").exists());
        assert!(!roaming.join("wadevice.db-shm").exists());
        assert!(!roaming.join("wadevice.db-journal").exists());
        assert!(!roaming.join("media").exists());
        assert!(roaming.join("unrelated.txt").exists());
        std::fs::remove_dir_all(temp).unwrap();
    }

    #[test]
    fn failed_drafts_wait_for_the_original_chat_and_preserve_the_active_draft() {
        let mut app = test_app(egui::Context::default(), demo_store());
        app.selected = Some("100".into());
        app.input = "Unrelated draft".into();
        for (seq, text) in [(1, "First @Joe"), (2, "Second")] {
            app.send_drafts.pending.insert(seq, PendingSend {
                thread: "123".into(),
                tag: format!("send-{seq}"),
                draft: Draft {
                    text: text.into(),
                    reply: Some(("quoted".into(), "Quote".into(), "joe".into())),
                    mentions: vec![("joe".into(), "Joe".into(), false)],
                    ..Default::default()
                },
            });
        }
        app.store.merge_thread("123", "e:123");
        app.finish_send("send-1", false);
        app.recover_interrupted_sends();
        assert_eq!(app.input, "Unrelated draft");
        assert_eq!(app.send_drafts.failed.len(), 2);

        app.handle(Action::Select("e:123".into()));
        assert_eq!(app.input, "First @Joe");
        assert_eq!(app.reply.as_ref().unwrap().0, "quoted");
        assert_eq!(app.draft_mentions.len(), 1);
        app.restore_failed_draft();
        assert_eq!(app.input, "First @Joe");

        app.take_draft();
        app.handle(Action::RestoreFailedDraft);
        assert_eq!(app.input, "Second");
        assert!(app.send_drafts.failed.is_empty());
        app.handle(Action::Select("100".into()));
        assert_eq!(app.input, "Unrelated draft");
    }

    #[test]
    fn sending_when_helper_is_unavailable_preserves_the_composer() {
        let mut app = test_app(egui::Context::default(), demo_store());
        app.store.ready = true;
        app.input = "  Keep my draft @Joe ".into();
        app.reply = Some(("quoted".into(), "Quote".into(), "joe".into()));
        app.draft_mentions = vec![("joe".into(), "Joe".into(), false)];

        app.do_send();
        assert_eq!(app.input, "  Keep my draft @Joe ");
        assert_eq!(app.reply.as_ref().unwrap().0, "quoted");
        assert_eq!(app.draft_mentions.len(), 1);
        assert!(app.send_drafts.pending.is_empty());
        assert!(app.store.last_error.is_some());
    }

    #[test]
    fn cached_page_preserves_remote_cursor_after_backend_exit() {
        let mut store = Store::with_db(Some(crate::db::Db::open_memory().unwrap()));
        let recent = now_ms() as f64;
        store.apply(&json!({"type": "message", "id": "recent#1", "thread": "t_test", "ts": recent}));
        store.apply(&json!({"type": "message", "id": "older", "thread": "t_test", "ts": recent - 30.0 * DAY_MS}));
        store.ensure_loaded("t_test");
        store.ready = true;
        store.exited = true;
        let mut app = test_app(egui::Context::default(), store);
        app.older_loading.insert("t_test".into());

        app.handle(Action::LoadEarlier);

        assert_eq!(app.store.oldest_loaded_message("t_test").unwrap().id, "older");
        assert!(!app.store.has_cached_earlier("t_test"));
        let cursor = &app.older_history_cursors["t_test"];
        assert_eq!(cursor.open_id, "recent");
        assert_eq!(cursor.open_ts, recent as i64);
        assert_eq!(cursor.encrypted_before, recent as i64 + 999);
        assert_eq!(app.history_anchor.unwrap().1, "recent#1");
    }

    #[test]
    fn read_sync_advances_only_for_the_active_successful_acknowledgment() {
        let mut app = test_app(egui::Context::default(), Store::with_db(None));
        app.store.threads.insert("e:123".into(), Thread {
            id: "e:123".into(),
            unread: true,
            last_activity: 11000.0,
            ..Default::default()
        });
        app.mark_read("e:123");
        assert!(!app.store.threads["e:123"].unread);
        assert_eq!(app.store.threads["e:123"].read_up_to, 11000.0);
        assert_eq!(app.store.threads["e:123"].synced_read_up_to, 0.0);

        app.read_receipts.insert("e:123".into(), ReadReceipt {
            request_id: Some(1), target_ts: 10000.0, last_id: "seen".into(),
            messages: vec![("seen".into(), "sender".into())],
            retry_at: None, failures: 0,
        });
        app.finish_read_receipt(&json!({"requestId":1,"ok":false}));
        assert!(app.read_receipts["e:123"].retry_at.unwrap() > Instant::now());
        assert_eq!(app.read_receipts["e:123"].messages, [("seen".into(), "sender".into())]);
        app.finish_read_receipt(&json!({"requestId":1,"ok":true}));
        assert_eq!(app.store.threads["e:123"].synced_read_up_to, 0.0);
        assert!(app.last_read_msg_id.is_empty());
        for _ in 1..READ_ATTEMPT_LIMIT {
            app.schedule_read_retry("e:123");
        }
        assert_eq!(app.read_receipts["e:123"].failures, READ_ATTEMPT_LIMIT);
        assert!(app.read_receipts["e:123"].retry_at.is_none());
        app.reset_read_backoff(true);
        assert_eq!(app.read_receipts["e:123"].failures, 0);

        app.read_receipts.get_mut("e:123").unwrap().request_id = Some(2);
        app.finish_read_receipt(&json!({"requestId":2,"ok":true}));
        assert_eq!(app.last_read_msg_id["e:123"], "seen");
        assert_eq!(app.store.threads["e:123"].synced_read_up_to, 10000.0);
        assert_eq!(app.store.threads["e:123"].read_up_to, 11000.0);
        assert!(app.read_receipts.is_empty());
    }

    #[test]
    fn outgoing_reply_and_unloaded_photo_bubbles_do_not_glitch_bounds() {
        let ctx = egui::Context::default();
        egui_extras::install_image_loaders(&ctx);
        crate::cache::init(&ctx, 128);
        theme::apply(&ctx, true);

        let mut store = demo_store();
        // Add an outgoing reply with emoji quote and an outgoing photo whose texture is still pending.
        let mut reply_msg = Message {
            id: "rep1".into(),
            sender: "me".into(),
            text: "Cảm ơn 👍".into(),
            ts: 1_700_000_000_000.0,
            reply_id: Some("a5".into()),
            reply_text: Some("Đẹp ghê 😄".into()),
            ..Default::default()
        };
        let photo_msg = Message {
            id: "ph1".into(),
            sender: "me".into(),
            text: String::new(),
            ts: 1_700_000_005_000.0,
            media_kind: Some("image".into()),
            media_ref: Some("https://example.invalid/pending-photo.jpg".into()),
            ..Default::default()
        };
        store.messages.insert("t_test".into(), vec![reply_msg.clone(), photo_msg.clone()]);

        let app = test_app(ctx.clone(), store);

        let mut reply_height = 0.0;
        let mut photo_height = 0.0;
        let mut photo_pending = false;
        let _ = ctx.run(egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(900.0, 700.0))),
            ..Default::default()
        }, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let p = theme::palette(true);
                let mut actions = Vec::new();
                let meta = RowMeta { first: true, last: true, new_day: false };
                let top1 = ui.cursor().top();
                let _ = app.draw_message(ui, p, "t_test", &mut reply_msg, &meta, 520.0, false, &mut actions);
                reply_height = ui.cursor().top() - top1;
                let top2 = ui.cursor().top();
                photo_pending = app.draw_message(ui, p, "t_test", &photo_msg, &meta, 520.0, false, &mut actions);
                photo_height = ui.cursor().top() - top2;
            });
        });

        assert!(reply_height > 36.0 && reply_height < 140.0, "unexpected reply height {reply_height}");
        assert!(photo_pending, "pending remote image must report pending_media = true");
        assert!(photo_height >= 150.0, "pending photo must reserve placeholder height instead of collapsing, got {photo_height}");
    }
}
