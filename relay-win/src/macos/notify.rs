//! macOS notifications and Finder/browser integration.
use block2::{DynBlock, RcBlock};
use eframe::egui::Context;
use objc2::runtime::{Bool, NSObjectProtocol, ProtocolObject};
use objc2::{define_class, msg_send, AnyThread, DefinedClass};
use objc2_foundation::{NSBundle, NSError, NSObject, NSString};
use objc2_user_notifications::{
    UNAuthorizationOptions, UNMutableNotificationContent, UNNotification,
    UNNotificationDefaultActionIdentifier, UNNotificationPresentationOptions, UNNotificationRequest,
    UNNotificationResponse, UNNotificationSound, UNUserNotificationCenter,
    UNUserNotificationCenterDelegate,
};
use std::cell::OnceCell;
use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::AtomicBool;
use std::sync::Mutex;

pub static QUIT_REQUESTED: AtomicBool = AtomicBool::new(false);
static OPEN_REQUEST: Mutex<Option<String>> = Mutex::new(None);

thread_local! {
    // UNUserNotificationCenter holds a weak reference to its delegate.
    static DELEGATE: OnceCell<objc2::rc::Retained<NotificationDelegate>> = const { OnceCell::new() };
}

define_class!(
    #[unsafe(super(NSObject))]
    #[name = "RussengerNotificationDelegate"]
    #[ivars = Context]
    struct NotificationDelegate;

    unsafe impl NSObjectProtocol for NotificationDelegate {}

    unsafe impl UNUserNotificationCenterDelegate for NotificationDelegate {
        #[unsafe(method(userNotificationCenter:willPresentNotification:withCompletionHandler:))]
        fn present(
            &self,
            _center: &UNUserNotificationCenter,
            _notification: &UNNotification,
            completion: &DynBlock<dyn Fn(UNNotificationPresentationOptions)>,
        ) {
            completion.call((UNNotificationPresentationOptions::Banner
                | UNNotificationPresentationOptions::List
                | UNNotificationPresentationOptions::Sound,));
        }

        #[unsafe(method(userNotificationCenter:didReceiveNotificationResponse:withCompletionHandler:))]
        fn respond(
            &self,
            _center: &UNUserNotificationCenter,
            response: &UNNotificationResponse,
            completion: &DynBlock<dyn Fn()>,
        ) {
            // SAFETY: Apple's framework exports this immutable NSString constant.
            if &*response.actionIdentifier() == unsafe { UNNotificationDefaultActionIdentifier } {
                let thread = response.notification().request().content().threadIdentifier();
                *OPEN_REQUEST.lock().unwrap() = Some(thread.to_string());
                self.ivars().request_repaint();
            }
            completion.call(());
        }
    }
);

fn notification_center() -> Option<objc2::rc::Retained<UNUserNotificationCenter>> {
    // The framework requires a bundle identifier. Cargo-run builds have none.
    NSBundle::mainBundle().bundleIdentifier()?;
    Some(UNUserNotificationCenter::currentNotificationCenter())
}

pub fn initialize(ctx: &Context) {
    let Some(center) = notification_center() else { return };
    DELEGATE.with(|slot| {
        slot.get_or_init(|| {
            let delegate = NotificationDelegate::alloc().set_ivars(ctx.clone());
            // SAFETY: NSObject's initializer preserves this subclass and its Rust ivars.
            let delegate: objc2::rc::Retained<NotificationDelegate> = unsafe { msg_send![super(delegate), init] };
            center.setDelegate(Some(ProtocolObject::from_ref(&*delegate)));
            delegate
        });
    });
}

fn request_authorization(center: &UNUserNotificationCenter, on_granted: impl Fn() + Send + Sync + 'static) {
    let completion = RcBlock::new(move |granted: Bool, _error: *mut NSError| {
        if granted.as_bool() {
            on_granted();
        }
    });
    center.requestAuthorizationWithOptions_completionHandler(
        UNAuthorizationOptions::Alert | UNAuthorizationOptions::Sound,
        &completion,
    );
}

pub fn enable_notifications() {
    if let Some(center) = notification_center() {
        request_authorization(&center, || {});
    }
}

pub fn clear_notifications() {
    if let Some(center) = notification_center() {
        center.removeAllPendingNotificationRequests();
        center.removeAllDeliveredNotifications();
    }
}

pub fn test_notification(ctx: &Context) {
    initialize(ctx);
    if let Some(center) = notification_center() {
        let body = crate::i18n::tr!("Đây là thông báo thử từ Russenger.", "This is a test notification from Russenger.");
        request_authorization(&center, move || toast("Russenger", body, "test-notification"));
    }
}

fn run(mut command: Command) {
    // Reap commands off the UI thread.
    if let Ok(mut child) = command.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn() {
        std::thread::spawn(move || {
            let _ = child.wait();
        });
    }
}

pub fn toast(title: &str, body: &str, tag: &str) {
    toast_for(title, body, tag, "");
}

pub fn toast_for(title: &str, body: &str, tag: &str, thread: &str) {
    let Some(center) = notification_center() else { return };
    let content = UNMutableNotificationContent::new();
    content.setTitle(&NSString::from_str(title));
    content.setBody(&NSString::from_str(body));
    content.setSound(Some(&UNNotificationSound::defaultSound()));
    content.setThreadIdentifier(&NSString::from_str(thread));
    let request = UNNotificationRequest::requestWithIdentifier_content_trigger(
        &NSString::from_str(tag), &content, None,
    );
    let completion = RcBlock::new(|error: *mut NSError| {
        // SAFETY: A non-null error is live for the duration of the completion block.
        if let Some(error) = unsafe { error.as_ref() } {
            eprintln!("Could not schedule a macOS notification (error {}).", error.code());
        }
    });
    center.addNotificationRequest_withCompletionHandler(&request, Some(&completion));
}

fn web_url(target: &str) -> Option<&str> {
    let url = target.trim();
    ((url.starts_with("https://") || url.starts_with("http://")) && !url.chars().any(char::is_control)).then_some(url)
}

fn open_web(target: &str) -> bool {
    let Some(url) = web_url(target) else { return false };
    let Ok(mut child) = Command::new("/usr/bin/open").args(["--", url]).spawn() else {
        return false;
    };
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    true
}

pub fn open_url(target: &str) {
    open_web(target);
}

pub fn reveal(path: &str) {
    let mut command = Command::new("/usr/bin/open");
    command.args(["-R", "--", path]);
    run(command);
}

/// Start Facebook's WebRTC client in the bundled WebKit call window.
pub fn call(thread_url: &str, video: bool, cookies: &str) -> bool {
    let Some(contents) = std::env::current_exe().ok()
        .and_then(|exe| exe.parent()?.parent().map(PathBuf::from)) else { return false };
    let helper = contents.join("Helpers/Russenger Call.app/Contents/MacOS/russenger-call");
    let Ok(mut child) = Command::new(helper)
        .env(crate::i18n::ENV, crate::i18n::current().code()).args([thread_url, if video { "video" } else { "audio" }])
        .stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null()).spawn() else { return false };
    let sent = child.stdin.take().is_some_and(|mut stdin| stdin.write_all(cookies.as_bytes()).is_ok());
    std::thread::spawn(move || {
        let status = child.wait();
        if sent && status.is_ok_and(|status| !status.success()) {
            toast("Russenger", crate::i18n::tr!("Không mở được cửa sổ gọi. Hãy kiểm tra phiên đăng nhập.", "Could not open the call window. Check your sign-in session."), "call");
        }
    });
    sent
}

pub fn play(target: &str) {
    if let Some(url) = web_url(target) {
        if let Some(exe) = crate::paths::sibling_executable("russenger-player") {
            let mut command = Command::new(exe);
            command.env(crate::i18n::ENV, crate::i18n::current().code()).arg(url);
            run(command);
        }
        return;
    }
    let path = target.strip_prefix("file://").unwrap_or(target);
    let (Ok(path), Ok(data)) = (std::fs::canonicalize(path), std::fs::canonicalize(crate::vault::data_dir())) else {
        return;
    };
    if !(path.starts_with(data.join("media")) || path.starts_with(data.join("media-cache"))) {
        return;
    }
    let extension = path.extension().and_then(|ext| ext.to_str());
    if matches!(extension, Some("mp4" | "m4a" | "mov" | "aac" | "mp3" | "ogg" | "webm" | "wav")) {
        let mut command = Command::new("/usr/bin/open");
        command.arg("--").arg(path);
        run(command);
    }
}

fn launch_agent() -> Option<PathBuf> {
    Some(std::env::home_dir()?.join("Library/LaunchAgents/io.github.ducvd89.Russenger.plist"))
}

pub fn autostart_enabled() -> bool {
    launch_agent().is_some_and(|p| p.is_file())
}

pub fn set_autostart(on: bool) {
    let Some(path) = launch_agent() else { return };
    if !on {
        let _ = std::fs::remove_file(path);
        return;
    }
    let Ok(exe) = std::env::current_exe() else { return };
    let Some(bundle) = exe.ancestors().find(|path| path.extension().is_some_and(|ext| ext == "app")) else {
        return;
    };
    let bundle = bundle.to_string_lossy().replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;");
    let plist = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>Label</key><string>io.github.ducvd89.Russenger</string>
<key>ProgramArguments</key><array><string>/usr/bin/open</string><string>{bundle}</string></array>
<key>RunAtLoad</key><true/>
</dict></plist>"#
    );
    if std::fs::create_dir_all(path.parent().unwrap()).is_ok() {
        let _ = std::fs::write(path, plist);
    }
}

pub fn open_request_file() -> PathBuf {
    crate::vault::data_dir().join("open-thread.txt")
}

pub fn watch_open_requests(ctx: eframe::egui::Context) {
    std::thread::spawn(move || {
        let request = open_request_file();
        loop {
            std::thread::sleep(std::time::Duration::from_millis(250));
            if let Ok(thread) = std::fs::read_to_string(&request) {
                let _ = std::fs::remove_file(&request);
                *OPEN_REQUEST.lock().unwrap() = Some(thread);
                ctx.request_repaint();
            }
        }
    });
}

pub fn take_open_request() -> Option<String> {
    OPEN_REQUEST.lock().unwrap().take()
}
