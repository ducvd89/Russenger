//! Separate login process: opens the protected Messenger inbox in the system webview
//! and hands off the session after Facebook has loaded the inbox.
//! Runs out-of-process so it never fights eframe's event loop.
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

#[path = "../paths.rs"]
mod paths;

use std::{cell::Cell, io::Write, rc::Rc};
use tao::{
    dpi::LogicalSize,
    event::{Event, WindowEvent},
    event_loop::{ControlFlow, EventLoopBuilder},
    window::WindowBuilder,
};
use wry::{cookie::Cookie, http::Uri, PageLoadEvent, WebView, WebViewBuilder};

const INBOX_URL: &str = "https://www.facebook.com/messages/";
#[cfg(windows)]
const UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/126.0.0.0 Safari/537.36 Edg/126.0.0.0";

#[derive(Debug, Clone, Copy)]
enum Tick {
    Poll,
}

fn data_dir() -> std::path::PathBuf {
    paths::data_dir().join("webview")
}

fn icon() -> Option<tao::window::Icon> {
    let rgba = image::load_from_memory(include_bytes!("../../../assets/icon.png")).ok()?.to_rgba8();
    let (w, h) = (rgba.width(), rgba.height());
    tao::window::Icon::from_rgba(rgba.into_raw(), w, h).ok()
}

#[cfg(target_os = "macos")]
fn facebook_root_cookie(cookie: &Cookie<'_>) -> bool {
    matches!(cookie.domain(), Some("facebook.com" | "www.facebook.com" | "web.facebook.com"))
        && matches!(cookie.path(), None | Some("/"))
}

fn read_session(webview: &WebView, current_url: &str) -> Option<String> {
    #[cfg(windows)]
    let cookies = webview.cookies_for_url(current_url).ok()?;
    // Wry's WKWebView URL lookup compares domains for equality. Facebook sets
    // session cookies on the parent domain, so select those from WKHTTPCookieStore.
    #[cfg(target_os = "macos")]
    let cookies = {
        let _ = current_url;
        webview.cookies().ok()?.into_iter().filter(facebook_root_cookie).collect()
    };
    session_header(cookies)
}

fn facebook_page(url: &str) -> Option<Uri> {
    let uri: Uri = url.parse().ok()?;
    (uri.scheme_str() == Some("https") && matches!(
        uri.authority().map(|authority| authority.as_str()),
        Some("www.facebook.com" | "web.facebook.com" | "facebook.com")
    )).then_some(uri)
}

fn is_messenger_page(url: &str) -> bool {
    facebook_page(url).is_some_and(|uri| {
        let path = uri.path();
        path == "/messages" || path.starts_with("/messages/")
    })
}

fn inbox_url_for(url: &str) -> String {
    match facebook_page(url).and_then(|uri| uri.authority().map(|a| a.as_str().to_owned())) {
        Some(host) => format!("https://{host}/messages/"),
        None => INBOX_URL.to_owned(),
    }
}

fn session_header(cookies: Vec<Cookie<'_>>) -> Option<String> {
    let mut deduped: Vec<(String, String)> = Vec::with_capacity(cookies.len());
    for cookie in cookies {
        let name = cookie.name();
        let value = cookie.value();
        if let Some(existing) = deduped.iter_mut().find(|(k, _)| k == name) {
            if !value.is_empty() {
                existing.1 = value.to_owned();
            }
        } else {
            deduped.push((name.to_owned(), value.to_owned()));
        }
    }
    let has = |name| deduped.iter().any(|(k, v)| k == name && !v.is_empty());
    if !has("c_user") || !has("xs") {
        return None;
    }
    Some(deduped.into_iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join("; "))
}

fn main() {
    let event_loop = EventLoopBuilder::<Tick>::with_user_event().build();
    let window = WindowBuilder::new()
        .with_title(if std::env::var("RUSSENGER_LANGUAGE").as_deref() == Ok("en") { "Russenger - Sign in to Facebook" } else { "Russenger - Đăng nhập Facebook" })
        .with_window_icon(icon())
        .with_inner_size(LogicalSize::new(520.0, 760.0))
        .build(&event_loop)
        .expect("window");

    let _ = std::fs::create_dir_all(data_dir());
    let mut ctx = wry::WebContext::new(Some(data_dir()));
    let page_loaded = Rc::new(Cell::new(false));
    let load_state = Rc::clone(&page_loaded);
    let builder = WebViewBuilder::with_web_context(&mut ctx)
        .with_url(INBOX_URL)
        .with_on_page_load_handler(move |event, _url| {
            load_state.set(matches!(event, PageLoadEvent::Finished));
        });
    #[cfg(windows)]
    let builder = builder.with_user_agent(UA);
    #[cfg(target_os = "macos")]
    let builder = builder.with_incognito(true);
    let webview = builder.build(&window).expect("Facebook login webview");

    let proxy = event_loop.create_proxy();
    std::thread::spawn(move || loop {
        std::thread::sleep(std::time::Duration::from_millis(1500));
        if proxy.send_event(Tick::Poll).is_err() {
            break;
        }
    });

    // Some successful Facebook logins land on the feed even when opened from Messenger.
    let mut opened_inbox_from_feed = false;
    event_loop.run(move |event, _, flow| {
        *flow = ControlFlow::Wait;
        match event {
            Event::UserEvent(Tick::Poll) => {
                if !page_loaded.get() {
                    return;
                }
                let Ok(url) = webview.url() else { return };
                if is_messenger_page(&url) {
                    let Some(session) = read_session(&webview, &url) else { return };
                    let mut out = std::io::stdout().lock();
                    let _ = out.write_all(session.as_bytes()).and_then(|_| out.flush());
                    *flow = ControlFlow::Exit;
                } else if !opened_inbox_from_feed
                    && facebook_page(&url).is_some_and(|uri| matches!(uri.path(), "/" | "/home.php"))
                    && read_session(&webview, &url).is_some()
                {
                    let target = inbox_url_for(&url);
                    if webview.load_url(&target).is_ok() {
                        page_loaded.set(false);
                        opened_inbox_from_feed = true;
                    }
                }
            }
            Event::WindowEvent {
                event: WindowEvent::CloseRequested,
                ..
            } => {
                *flow = ControlFlow::Exit;
            }
            _ => {}
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "macos")]
    #[test]
    fn hands_off_facebook_parent_domain_session() {
        let cookies = vec![
            Cookie::build(("c_user", "test-user")).domain(".facebook.com").path("/").build(),
            Cookie::build(("xs", "test-session")).domain(".facebook.com").path("/").http_only(true).build(),
            Cookie::build(("locale", "vi_VN")).domain("www.facebook.com").path("/").build(),
            Cookie::build(("wd", "520x760")).domain("web.facebook.com").path("/").build(),
            Cookie::build(("locale", "vi_VN")).domain("web.facebook.com").path("/").build(),
            Cookie::build(("sibling", "ignored")).domain("m.facebook.com").path("/").build(),
            Cookie::build(("other", "ignored")).domain("facebook.com.example").path("/").build(),
            Cookie::build(("checkpoint", "ignored")).domain(".facebook.com").path("/checkpoint").build(),
        ];
        assert_eq!(
            session_header(cookies.into_iter().filter(facebook_root_cookie).collect()).as_deref(),
            Some("c_user=test-user; xs=test-session; locale=vi_VN; wd=520x760"),
        );
    }

    #[test]
    fn waits_for_both_session_cookies() {
        let cookies = vec![Cookie::new("c_user", "test-user"), Cookie::new("xs", "")];
        assert_eq!(session_header(cookies), None);
    }

    #[test]
    fn hands_off_only_from_a_facebook_messenger_page() {
        assert!(is_messenger_page(INBOX_URL));
        assert!(is_messenger_page("https://web.facebook.com/messages/e2ee/t/123"));
        assert!(is_messenger_page("https://web.facebook.com/messages/requests/"));
        assert!(!is_messenger_page("https://web.facebook.com/login.php?next=/messages/"));
        assert!(!is_messenger_page("https://www.facebook.com/checkpoint/"));
        assert!(!is_messenger_page("https://www.facebook.com/"));
        assert!(!is_messenger_page("https://www.facebook.com.example/messages/"));
    }

    #[test]
    fn preserves_facebook_host_when_navigating_to_inbox() {
        assert_eq!(inbox_url_for("https://web.facebook.com/home.php"), "https://web.facebook.com/messages/");
        assert_eq!(inbox_url_for("https://www.facebook.com/"), "https://www.facebook.com/messages/");
    }
}
