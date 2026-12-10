//! Small media player window: plays a video/audio URL or local file in WebView2's
//! built-in player. Started by the app with the target as the only argument.
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

#[path = "../paths.rs"]
mod paths;

use tao::{
    dpi::LogicalSize,
    event::{Event, WindowEvent},
    event_loop::{ControlFlow, EventLoop},
    window::WindowBuilder,
};
use wry::WebViewBuilder;

fn icon() -> Option<tao::window::Icon> {
    let rgba = image::load_from_memory(include_bytes!("../../../assets/icon.png")).ok()?.to_rgba8();
    let (w, h) = (rgba.width(), rgba.height());
    tao::window::Icon::from_rgba(rgba.into_raw(), w, h).ok()
}

fn data_dir() -> std::path::PathBuf {
    paths::data_dir().join("webview-player")
}

fn main() {
    let Some(arg) = std::env::args().nth(1) else { return };
    let url = if arg.starts_with("http://") || arg.starts_with("https://") || arg.starts_with("file://") {
        arg.clone()
    } else {
        format!("file:///{}", arg.replace('\\', "/"))
    };

    let event_loop = EventLoop::new();
    let window = WindowBuilder::new()
        .with_title(if std::env::var("RUSSENGER_LANGUAGE").as_deref() == Ok("en") { "Russenger - Media player" } else { "Russenger - Trình phát" })
        .with_inner_size(LogicalSize::new(960.0, 600.0))
        .with_window_icon(icon())
        .build(&event_loop)
        .expect("window");

    let _ = std::fs::create_dir_all(data_dir());
    let mut ctx = wry::WebContext::new(Some(data_dir()));
    let builder = WebViewBuilder::with_web_context(&mut ctx);
    // Meta serves its media as attachments: navigating to the link would download the file,
    // so a remote link plays inside a page of ours instead
    let builder = if url.starts_with("http") {
        let src = url.replace('&', "&amp;").replace('"', "&quot;").replace('<', "&lt;");
        builder.with_html(format!(
            "<!doctype html><body style=\"margin:0;overflow:hidden;background:#000\"><video src=\"{src}\" controls autoplay style=\"width:100vw;height:100vh\"></video>"
        ))
    } else {
        builder.with_url(&url)
    };
    let _webview = builder
        // direct media URLs open in WebView2's built-in player; start it right away
        .with_initialization_script("document.addEventListener('DOMContentLoaded',function(){var v=document.querySelector('video,audio');if(v){v.play().catch(function(){});}});")
        .build(&window)
        .expect("media player webview");

    event_loop.run(move |event, _, flow| {
        *flow = ControlFlow::Wait;
        if let Event::WindowEvent { event: WindowEvent::CloseRequested, .. } = event {
            *flow = ControlFlow::Exit;
        }
    });
}
