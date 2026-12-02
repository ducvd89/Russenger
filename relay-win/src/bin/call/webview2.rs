use std::collections::HashSet;
use std::io::Read;
use std::time::{Duration, Instant};
use tao::platform::windows::WindowExtWindows;
use tao::{
    dpi::LogicalSize,
    event::{Event, WindowEvent},
    event_loop::{ControlFlow, EventLoopBuilder},
    window::WindowBuilder,
};
use webview2_com::Microsoft::Web::WebView2::Win32::{
    ICoreWebView2_2, COREWEBVIEW2_PERMISSION_KIND, COREWEBVIEW2_PERMISSION_KIND_CAMERA, COREWEBVIEW2_PERMISSION_KIND_MICROPHONE, COREWEBVIEW2_PERMISSION_STATE_ALLOW,
};
use webview2_com::PermissionRequestedEventHandler;
use windows::core::{Interface, PCWSTR};
use windows_sys::Win32::Foundation::{HWND, LPARAM, RECT};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS};
use windows_sys::Win32::System::Threading::GetCurrentProcessId;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetClassNameW, GetWindow, GetWindowLongW, GetWindowRect, GetWindowTextLengthW, GetWindowThreadProcessId, IsWindowVisible, GWL_EXSTYLE, GW_OWNER,
};
use wry::{WebViewBuilder, WebViewExtWindows};

const UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/126.0.0.0 Safari/537.36 Edg/126.0.0.0";

#[derive(Debug, Clone)]
enum Tick {
    Poll,
    DebugRead,
    /// What `probe_script` saw on the page (JSON-encoded).
    Probe(String),
}

fn icon() -> Option<tao::window::Icon> {
    let rgba = image::load_from_memory(include_bytes!("../../../../assets/icon.png")).ok()?.to_rgba8();
    let (w, h) = (rgba.width(), rgba.height());
    tao::window::Icon::from_rgba(rgba.into_raw(), w, h).ok()
}

fn data_dir() -> std::path::PathBuf {
    let base = std::env::var_os("LOCALAPPDATA").map(std::path::PathBuf::from).unwrap_or_else(std::env::temp_dir);
    base.join("Relay").join("webview-call")
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Put the account's cookies into this WebView2 profile through its cookie manager
/// (wry has no setter, and document.cookie cannot create HttpOnly cookies).
fn seed_cookies(webview: &wry::WebView, cookies: &str) -> usize {
    let Ok(core) = (unsafe { webview.controller().CoreWebView2() }) else { return 0 };
    let Ok(core2) = core.cast::<ICoreWebView2_2>() else { return 0 };
    let Ok(mgr) = (unsafe { core2.CookieManager() }) else { return 0 };
    let expires = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0) + 31_536_000.0;
    let mut n = 0;
    for part in cookies.split(';') {
        let Some((name, value)) = part.trim().split_once('=') else { continue };
        if name.is_empty() || value.is_empty() {
            continue;
        }
        let (wn, wv, wd, wp) = (wide(name), wide(value), wide(".facebook.com"), wide("/"));
        unsafe {
            if let Ok(c) = mgr.CreateCookie(PCWSTR(wn.as_ptr()), PCWSTR(wv.as_ptr()), PCWSTR(wd.as_ptr()), PCWSTR(wp.as_ptr())) {
                let http_only = matches!(name, "xs" | "fr" | "sb" | "datr");
                let _ = c.SetIsSecure(true);
                let _ = c.SetIsHttpOnly(http_only);
                let _ = c.SetExpires(expires);
                if mgr.AddOrUpdateCookie(&c).is_ok() {
                    n += 1;
                }
            }
        }
    }
    n
}

/// WebView2 asks the host before a page may use the camera or microphone; without an answer the
/// web client reports "no access to camera and microphone". Calls need both, so allow them.
fn allow_media_permissions(webview: &wry::WebView) {
    let Ok(core) = (unsafe { webview.controller().CoreWebView2() }) else { return };
    let handler = PermissionRequestedEventHandler::create(Box::new(|_, args| {
        let Some(args) = args else { return Ok(()) };
        let mut kind = COREWEBVIEW2_PERMISSION_KIND::default();
        unsafe { args.PermissionKind(&mut kind)? };
        // only Facebook's own pages may use the camera and microphone
        let mut uri = windows::core::PWSTR::null();
        unsafe { args.Uri(&mut uri)? };
        let uri = webview2_com::take_pwstr(uri);
        let ours = ["https://www.facebook.com/", "https://facebook.com/", "https://www.messenger.com/", "https://web.facebook.com/"].iter().any(|h| uri.starts_with(h));
        if ours && (kind == COREWEBVIEW2_PERMISSION_KIND_MICROPHONE || kind == COREWEBVIEW2_PERMISSION_KIND_CAMERA) {
            unsafe { args.SetState(COREWEBVIEW2_PERMISSION_STATE_ALLOW)? };
        }
        Ok(())
    }));
    let mut token = Default::default();
    unsafe {
        let _ = core.add_PermissionRequested(&handler, &mut token);
    }
}

/// Look at the page and press the header's call button only when that is safe (English and
/// Vietnamese labels). Returns "loading", "login", "pin", "blocked", "found" (dry run) or
/// "clicked". The button must be the only match, unobstructed and stable for 750 ms, so a PIN
/// prompt or a half-rendered header never receives the click. With `dry` (self-test) it only
/// records that the button exists and never places a call.
fn probe_script(video: bool, thread: &str, dry: bool) -> String {
    let labels = if video { "video call|gọi video" } else { "voice call|audio call|gọi thoại|gọi âm thanh" };
    let act = if dry { "window.__found = true; return \"found\";" } else { "buttons[0].click(); return \"clicked\";" };
    format!(
        r#"(() => {{
    if (!/(^|\.)(facebook|messenger)\.com$/.test(location.hostname)) return "loading";
    const path = location.pathname.replace(/\/$/, "");
    if (path.startsWith("/login") || path.startsWith("/checkpoint")) return "login";
    if (!["/messages/t/{thread}", "/messages/e2ee/t/{thread}", "/t/{thread}"].includes(path)) return "loading";
    const pin = [...document.querySelectorAll('[role="dialog"], [aria-modal="true"]')].some(dialog =>
        dialog.getClientRects().length > 0 && getComputedStyle(dialog).visibility === "visible" &&
        /enter your pin|restore your chats|nhập.*mã pin|khôi phục.*(tin nhắn|đoạn chat)/i.test(dialog.textContent));
    if (pin) {{
        window.russengerCallReadyAt = null;
        return "pin";
    }}
    const labels = /{labels}/i;
    const buttons = [...document.querySelectorAll('button, [role="button"], a[aria-label]')].filter(button => {{
        const name = button.getAttribute("aria-label") || button.title || button.getAttribute("data-tooltip-content") || "";
        const rect = button.getBoundingClientRect();
        return labels.test(name) && rect.width > 0 && rect.height > 0 && rect.top >= 0 && rect.top < 180 &&
            !button.disabled && getComputedStyle(button).visibility === "visible" &&
            !button.closest('[aria-disabled="true"], [aria-hidden="true"], [inert]');
    }});
    if (buttons.length !== 1) {{
        window.russengerCallReadyAt = null;
        return "loading";
    }}
    const rect = buttons[0].getBoundingClientRect();
    const hit = document.elementFromPoint(rect.x + rect.width / 2, rect.y + rect.height / 2);
    if (!hit || !buttons[0].contains(hit)) {{
        window.russengerCallReadyAt = null;
        return "blocked";
    }}
    window.russengerCallReadyAt ??= performance.now();
    if (performance.now() - window.russengerCallReadyAt < 750) return "loading";
    {act}
}})()"#
    )
}

/// Pull the thread id out of `https://www.facebook.com/messages/t/<digits>`.
fn thread_id(url: &str) -> Option<&str> {
    let id = url.strip_prefix("https://www.facebook.com/messages/t/")?.trim_end_matches('/');
    (!id.is_empty() && id.bytes().all(|b| b.is_ascii_digit())).then_some(id)
}

/// The account the cookies belong to (`c_user`), digits only so it is safe as a folder name.
fn cookie_account(cookies: &str) -> Option<&str> {
    cookies.split(';').find_map(|part| {
        let (name, value) = part.trim().split_once('=')?;
        (name == "c_user" && !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit())).then_some(value)
    })
}

fn has_session_cookie(cookies: &str) -> bool {
    cookies.split(';').any(|part| part.trim().split_once('=').is_some_and(|(name, value)| name == "xs" && !value.is_empty()))
}

fn message_box(title: &str, text: &str) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{MessageBoxW, MB_ICONWARNING, MB_OK, MB_SETFOREGROUND};
    let (title, text) = (wide(title), wide(text));
    unsafe {
        MessageBoxW(std::ptr::null_mut(), text.as_ptr(), title.as_ptr(), MB_OK | MB_ICONWARNING | MB_SETFOREGROUND);
    }
}

/// This process plus every process it started (WebView2's browser process, call popups...).
fn process_tree() -> HashSet<u32> {
    let me = unsafe { GetCurrentProcessId() };
    let mut pairs: Vec<(u32, u32)> = Vec::new(); // (pid, parent)
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snap as isize != -1 {
            let mut e: PROCESSENTRY32W = std::mem::zeroed();
            e.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
            let mut ok = Process32FirstW(snap, &mut e) != 0;
            while ok {
                pairs.push((e.th32ProcessID, e.th32ParentProcessID));
                ok = Process32NextW(snap, &mut e) != 0;
            }
            windows_sys::Win32::Foundation::CloseHandle(snap);
        }
    }
    let mut set: HashSet<u32> = HashSet::from([me]);
    loop {
        let before = set.len();
        for (pid, parent) in &pairs {
            if set.contains(parent) {
                set.insert(*pid);
            }
        }
        if set.len() == before {
            return set;
        }
    }
}

struct Scan {
    pids: HashSet<u32>,
    main: isize,
    count: u32,
    /// class + size of every counted window (for the self-test report)
    details: Vec<String>,
}

unsafe extern "system" fn scan_window(hwnd: HWND, lparam: LPARAM) -> i32 {
    let scan = &mut *(lparam as *mut Scan);
    if IsWindowVisible(hwnd) != 0 && hwnd as isize != scan.main {
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, &mut pid);
        if scan.pids.contains(&pid) {
            // A real call window is a sizeable titled window; WebView2 also keeps tiny or
            // message-only helper windows that are flagged visible, which must not count.
            let mut rect: RECT = std::mem::zeroed();
            GetWindowRect(hwnd, &mut rect);
            let (w, h) = (rect.right - rect.left, rect.bottom - rect.top);
            let mut class = [0u16; 64];
            let n = GetClassNameW(hwnd, class.as_mut_ptr(), 64) as usize;
            let class = String::from_utf16_lossy(&class[..n]);
            // the real popup has a title; WebView2 also leaves an untitled twin behind
            let titled = GetWindowTextLengthW(hwnd) > 0;
            let owner = GetWindow(hwnd, GW_OWNER) as isize;
            let ex = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
            scan.details.push(format!("{class}:{w}x{h}:titled={titled}:pid={pid}:owner={owner}:ex={ex:#x}:hwnd={}", hwnd as isize));
            if w >= 200 && h >= 150 && titled {
                scan.count += 1;
            }
        }
    }
    1
}

fn scan_popups(main: isize) -> Scan {
    let mut scan = Scan { pids: process_tree(), main, count: 0, details: Vec::new() };
    unsafe {
        EnumWindows(Some(scan_window), &mut scan as *mut Scan as LPARAM);
    }
    scan
}

/// Visible, sizeable top-level windows of ours (and WebView2's) other than the hidden launcher
/// window: that is the call window Facebook opens as a popup.
fn visible_popups(main: isize) -> u32 {
    scan_popups(main).count
}

/// Bring the hidden page forward (once) with what the user needs to do in its title.
fn show_main(window: &tao::window::Window, shown: &mut bool, title: &str, status: &str) {
    window.set_title(&format!("{title} - {status}"));
    if !*shown {
        window.set_visible(true);
        window.set_focus();
        *shown = true;
    }
}

pub(super) fn run() {
    let mut args = std::env::args().skip(1);
    let url = args.next().unwrap_or_default();
    let video = match args.next().as_deref() {
        Some("video") => true,
        Some("audio") => false,
        _ => std::process::exit(2),
    };
    let Some(thread) = thread_id(&url).map(str::to_owned) else { std::process::exit(2) };
    let english = std::env::var("RUSSENGER_LANGUAGE").as_deref() == Ok("en");
    let tr = move |vi: &'static str, en: &'static str| if english { en } else { vi };
    let title = match (video, english) {
        (true, true) => "Russenger - Video call",
        (false, true) => "Russenger - Voice call",
        (true, false) => "Russenger - Gọi video",
        (false, false) => "Russenger - Gọi thoại",
    };

    let mut cookies = String::new();
    let _ = std::io::stdin().read_to_string(&mut cookies);
    let cookies = cookies.trim().to_owned();
    let Some(account) = cookie_account(&cookies).map(str::to_owned) else { std::process::exit(2) };
    if !has_session_cookie(&cookies) {
        std::process::exit(2);
    }

    let debug_path = std::env::var_os("RUSSENGER_CALL_DEBUG");
    let dry = debug_path.is_some();

    let event_loop = EventLoopBuilder::<Tick>::with_user_event().build();
    // The page that places the call stays hidden: only the call window Facebook opens is shown,
    // unless Facebook first needs the user (sign-in, verification or the chat PIN).
    let window = WindowBuilder::new()
        .with_title(title)
        .with_inner_size(LogicalSize::new(1000.0, 720.0))
        .with_window_icon(icon())
        .with_visible(false)
        .build(&event_loop)
        .expect("window");
    let main_hwnd = window.hwnd() as isize;

    // Each account gets its own browser profile, so a call never runs with another account's
    // leftover Facebook session or device data.
    let profile = data_dir().join(&account);
    let _ = std::fs::create_dir_all(&profile);
    let mut ctx = wry::WebContext::new(Some(profile));
    let webview = WebViewBuilder::with_web_context(&mut ctx)
        .with_url("about:blank")
        .with_user_agent(UA)
        .with_new_window_req_handler(|_| true) // let Facebook open its call popup
        .build(&window)
        .expect("webview (is the WebView2 runtime installed?)");

    // keep the page "visible" to WebView2 although its host window is hidden, so it renders
    // and the call button exists in the DOM
    unsafe {
        let _ = webview.controller().SetIsVisible(true);
    }
    allow_media_permissions(&webview);
    let seeded = seed_cookies(&webview, &cookies);
    let _ = webview.load_url(&url);

    let proxy = event_loop.create_proxy();
    std::thread::spawn(move || loop {
        std::thread::sleep(Duration::from_millis(500));
        if proxy.send_event(Tick::Poll).is_err() {
            break;
        }
    });

    // self-test hook: report whether the hidden page rendered and the button exists (dry run)
    if dry {
        let proxy = event_loop.create_proxy();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_secs(16));
            let _ = proxy.send_event(Tick::DebugRead);
        });
    }

    let probe = probe_script(video, &thread, dry);
    let probe_proxy = event_loop.create_proxy();
    let mut deadline = Instant::now() + Duration::from_secs(30);
    let mut attempted = false;
    let mut probing = false;
    let mut failed = false;
    let mut main_shown = false;
    let mut popup_seen = false;
    let mut popup_since: Option<Instant> = None;
    let mut baseline = 0u32;
    let mut low_polls = 0u32;

    event_loop.run(move |event, _, flow| {
        *flow = ControlFlow::Wait;
        match event {
            Event::UserEvent(Tick::Poll) => {
                if dry {
                    if !probing {
                        let proxy = probe_proxy.clone();
                        probing = webview.evaluate_script_with_callback(&probe, move |r| {
                            let _ = proxy.send_event(Tick::Probe(r));
                        }).is_ok();
                    }
                    return;
                }
                let n = visible_popups(main_hwnd);
                if n > 0 {
                    let first = *popup_since.get_or_insert_with(Instant::now);
                    if !popup_seen {
                        popup_seen = true;
                        // the call window is up: the page that placed it goes back to hiding
                        window.set_visible(false);
                        main_shown = false;
                    }
                    // WebView2 shows a popup as a pair of top-level windows. Take the count in the
                    // first seconds as the baseline: if it drops below that and stays there, the
                    // call window was closed even though a leftover twin remains.
                    if first.elapsed() < Duration::from_secs(3) {
                        baseline = baseline.max(n);
                    }
                    if n < baseline {
                        low_polls += 1;
                        if low_polls >= 3 {
                            *flow = ControlFlow::Exit;
                        }
                    } else {
                        low_polls = 0;
                    }
                    return;
                }
                if popup_seen {
                    // the call window was closed: nothing left to keep alive
                    *flow = ControlFlow::Exit;
                    return;
                }
                if failed {
                    return; // the page stays open with the reason in its title until it is closed
                }
                if Instant::now() >= deadline {
                    let reason = if attempted {
                        tr("Messenger chưa mở cửa sổ cuộc gọi. Hãy kiểm tra thông báo của Facebook trước khi thử lại.", "Messenger did not open the call window. Check Facebook before trying again.")
                    } else {
                        tr("Messenger chưa hiện nút gọi cho cuộc trò chuyện này.", "Messenger did not show a call button for this conversation.")
                    };
                    if main_shown {
                        show_main(&window, &mut main_shown, title, reason);
                        failed = true;
                    } else {
                        message_box(tr("Không mở được cuộc gọi", "Could not open the call"), reason);
                        *flow = ControlFlow::Exit;
                    }
                    return;
                }
                if !attempted && !probing {
                    let proxy = probe_proxy.clone();
                    probing = webview.evaluate_script_with_callback(&probe, move |r| {
                        let _ = proxy.send_event(Tick::Probe(r));
                    }).is_ok();
                }
            }
            Event::UserEvent(Tick::Probe(result)) => {
                probing = false;
                if dry || attempted || failed || popup_seen {
                    return;
                }
                // the callback gets the script's value as JSON, so a string arrives quoted
                match result.trim().trim_matches('"') {
                    "login" => {
                        deadline = Instant::now() + Duration::from_secs(30);
                        show_main(&window, &mut main_shown, title, tr("Đăng nhập hoặc xác thực với Facebook để tiếp tục cuộc gọi", "Sign in or verify your Facebook account to continue"));
                    }
                    "pin" => {
                        deadline = Instant::now() + Duration::from_secs(30);
                        show_main(&window, &mut main_shown, title, tr("Nhập PIN trong Messenger. Russenger sẽ gọi sau khi khôi phục xong", "Enter your PIN in Messenger. Russenger will start the call after restoration"));
                    }
                    "blocked" => {
                        deadline = Instant::now() + Duration::from_secs(30);
                        if main_shown {
                            show_main(&window, &mut main_shown, title, tr("Hoàn tất thông báo của Messenger để tiếp tục cuộc gọi", "Complete the Messenger prompt to continue"));
                        }
                    }
                    "clicked" => {
                        attempted = true;
                        deadline = Instant::now() + Duration::from_secs(15);
                        if main_shown {
                            show_main(&window, &mut main_shown, title, tr("Đang chờ Messenger mở cửa sổ cuộc gọi…", "Waiting for Messenger to open the call window…"));
                        }
                    }
                    _ => {}
                }
            }
            Event::UserEvent(Tick::DebugRead) => {
                if let Some(path) = &debug_path {
                    let path = path.clone();
                    let scan = scan_popups(main_hwnd);
                    let popups = format!("{} {:?}", scan.count, scan.details);
                    let main_visible = unsafe { IsWindowVisible(main_hwnd as HWND) != 0 };
                    let popups = format!("{popups} main_visible={main_visible}");
                    let _ = webview.evaluate_script_with_callback(
                        "location.pathname + '|rows=' + document.querySelectorAll('[role=row],[role=gridcell]').length + '|aria=' + document.querySelectorAll('[aria-label]').length + '|vis=' + document.visibilityState + '|found=' + (window.__found===true)",
                        move |r| {
                            let _ = std::fs::write(&path, format!("seeded={seeded} popups={popups} page={r}"));
                        },
                    );
                }
            }
            Event::WindowEvent { event: WindowEvent::CloseRequested, .. } => *flow = ControlFlow::Exit,
            _ => {}
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_only_numeric_thread_urls() {
        assert_eq!(thread_id("https://www.facebook.com/messages/t/123/"), Some("123"));
        assert_eq!(thread_id("https://www.facebook.com/messages/t/12a"), None);
        assert_eq!(thread_id("https://evil.example/messages/t/123"), None);
    }

    #[test]
    fn reads_the_account_from_cookies() {
        assert_eq!(cookie_account("datr=x; c_user=42; xs=y"), Some("42"));
        assert_eq!(cookie_account("c_user=../x; xs=y"), None);
        assert!(has_session_cookie("c_user=42; xs=y"));
        assert!(!has_session_cookie("c_user=42; xs="));
    }
}
