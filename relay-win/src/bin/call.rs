//! Call window. Meta's call signalling (Rsys) is proprietary and nobody has reimplemented it, so
//! calls run in Facebook's own web client inside WebView2 (WebRTC works there). This process:
//!   1. reads the session cookies from stdin (never from argv),
//!   2. seeds them into its own persistent WebView2 profile,
//!   3. opens the conversation on facebook.com/messages in a HIDDEN window and presses the call
//!      button; only the call popup Facebook opens is shown, and the process exits when it closes.
//!
//!   russenger-call <thread-url> <audio|video>      (cookies on stdin)
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

#[cfg(windows)]
#[path = "call/webview2.rs"]
mod webview2;

#[cfg(windows)]
fn main() {
    webview2::run();
}

#[cfg(not(windows))]
fn main() {
    eprintln!("This call launcher requires Windows.");
    std::process::exit(1);
}
