//! Preserve Command-V intent before egui-winit discards image-only paste events.
use block2::RcBlock;
use eframe::egui;
use objc2::{rc::Retained, runtime::AnyObject};
use objc2_app_kit::{NSEvent, NSEventMask, NSEventModifierFlags as Flags};
use std::ptr::NonNull;
use std::sync::{Arc, atomic::{AtomicBool, Ordering}};

pub struct PasteMonitor {
    token: Retained<AnyObject>,
    pending: Arc<AtomicBool>,
}

impl PasteMonitor {
    pub fn install(ctx: egui::Context) -> Option<Self> {
        let pending = Arc::new(AtomicBool::new(false));
        let request = Arc::clone(&pending);
        let handler = RcBlock::new(move |event: NonNull<NSEvent>| {
            // SAFETY: AppKit supplies a live key-down event for this callback.
            let key = unsafe { event.as_ref() };
            let modifiers = key.modifierFlags() & (Flags::Command | Flags::Control | Flags::Option | Flags::Shift);
            if modifiers == Flags::Command && !key.isARepeat()
                && key.charactersIgnoringModifiers().is_some_and(|text| text.to_string().eq_ignore_ascii_case("v"))
            {
                request.store(true, Ordering::Relaxed);
                ctx.request_repaint();
            }
            // Keep the normal egui path for text paste and every other key.
            event.as_ptr()
        });
        // SAFETY: install on the main thread with a key-down handler returning the original event.
        let token = unsafe { NSEvent::addLocalMonitorForEventsMatchingMask_handler(NSEventMask::KeyDown, &handler) }?;
        Some(Self { token, pending })
    }

    pub fn take(&self) -> bool {
        self.pending.swap(false, Ordering::Relaxed)
    }
}

impl Drop for PasteMonitor {
    fn drop(&mut self) {
        // SAFETY: token was returned by AppKit when this monitor was registered.
        unsafe { NSEvent::removeMonitor(&self.token) };
    }
}
