//! Menu bar controls for the main window.
use eframe::egui::{Context, ViewportCommand};
use objc2::encode::Encode;
use objc2::runtime::{AnyClass, AnyObject, Bool, Imp, Sel};
use objc2::{msg_send, sel, MainThreadMarker};
use objc2_app_kit::NSApplication;
use std::ffi::CString;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;
use tray_icon::menu::{Menu, MenuEvent, MenuItem};
use tray_icon::{TrayIcon, TrayIconBuilder};

pub static PARKED: AtomicBool = AtomicBool::new(false);
static DOCK_CONTEXT: OnceLock<Context> = OnceLock::new();

pub fn hide(ctx: &Context) {
    PARKED.store(true, Ordering::Relaxed);
    ctx.send_viewport_cmd(ViewportCommand::Visible(false));
}

pub fn show(ctx: &Context) {
    PARKED.store(false, Ordering::Relaxed);
    ctx.send_viewport_cmd(ViewportCommand::Visible(true));
    ctx.send_viewport_cmd(ViewportCommand::Minimized(false));
    ctx.send_viewport_cmd(ViewportCommand::Focus);
}

fn watch_dock_reopen(ctx: &Context) {
    let Some(marker) = MainThreadMarker::new() else { return };
    let app = NSApplication::sharedApplication(marker);
    let Some(delegate) = app.delegate() else { return };
    let selector = sel!(applicationShouldHandleReopen:hasVisibleWindows:);
    // SAFETY: AppKit's application delegate is an NSObject and responds to class.
    let class: &AnyClass = unsafe { msg_send![&*delegate, class] };
    if class.instance_method(selector).is_some() {
        return;
    }
    let encoding = CString::new(format!("{0}@:@{0}", Bool::ENCODING)).unwrap();
    // SAFETY: The selector is absent from winit's delegate. The callback and
    // encoding match AppKit's signature, including the platform's BOOL ABI.
    let installed = unsafe {
        let callback: unsafe extern "C-unwind" fn(&AnyObject, Sel, &NSApplication, Bool) -> Bool = reopen;
        let implementation = std::mem::transmute::<_, Imp>(callback);
        objc2::ffi::class_addMethod(
            std::ptr::from_ref(class).cast_mut(),
            selector,
            implementation,
            encoding.as_ptr(),
        )
    };
    if installed.as_bool() {
        let _ = DOCK_CONTEXT.set(ctx.clone());
        // AppKit caches which optional selectors the delegate implements.
        app.setDelegate(None);
        app.setDelegate(Some(&delegate));
    }
}

unsafe extern "C-unwind" fn reopen(_: &AnyObject, _: Sel, _: &NSApplication, _: Bool) -> Bool {
    if PARKED.load(Ordering::Relaxed) {
        if let Some(ctx) = DOCK_CONTEXT.get() {
            show(ctx);
            return Bool::NO;
        }
    }
    Bool::YES
}

fn localized_menu() -> Option<Menu> {
    let menu = Menu::new();
    let open = MenuItem::with_id("open", crate::i18n::tr!("Mở Russenger", "Open Russenger"), true, None);
    let quit = MenuItem::with_id("quit", crate::i18n::tr!("Thoát Russenger", "Quit Russenger"), true, None);
    menu.append_items(&[&open, &quit]).ok()?;
    Some(menu)
}

pub fn update_language(tray: &TrayIcon) {
    if let Some(menu) = localized_menu() {
        tray.set_menu(Some(Box::new(menu)));
    }
}

pub fn create(ctx: Context) -> Option<TrayIcon> {
    let menu = localized_menu()?;
    let img = image::load_from_memory(include_bytes!("../../../assets/icon-macos-menubar.png")).ok()?.to_rgba8();
    let (width, height) = img.dimensions();
    let icon = tray_icon::Icon::from_rgba(img.into_raw(), width, height).ok()?;
    let tray = TrayIconBuilder::new()
        .with_menu(Box::new(menu))
        .with_tooltip("Russenger")
        .with_icon(icon)
        .with_icon_as_template(true)
        .build()
        .ok()?;
    watch_dock_reopen(&ctx);
    std::thread::spawn(move || {
        for event in MenuEvent::receiver() {
            match event.id.0.as_str() {
                "open" => show(&ctx),
                "quit" => {
                    PARKED.store(false, Ordering::Relaxed);
                    crate::notify::QUIT_REQUESTED.store(true, Ordering::Relaxed);
                    ctx.send_viewport_cmd(ViewportCommand::Close);
                    ctx.request_repaint();
                }
                _ => {}
            }
        }
    });
    Some(tray)
}

pub fn show_existing() {
    let _ = std::fs::write(crate::notify::open_request_file(), "");
}
