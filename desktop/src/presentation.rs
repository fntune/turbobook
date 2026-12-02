use std::{cell::Cell, rc::Rc};

use dispatch2::{DispatchQueue, MainThreadBound};
use gpui_kit::Window;
use objc2::{MainThreadMarker, Message};
use objc2_app_kit::NSView;
use objc2_quartz_core::CATransaction;
use raw_window_handle::{HasWindowHandle, RawWindowHandle};

#[derive(Default)]
pub(crate) struct InputPresentation {
    pending: Rc<Cell<bool>>,
}

impl InputPresentation {
    pub(crate) fn request(&self, window: &Window) {
        let Ok(handle) = HasWindowHandle::window_handle(window) else {
            return;
        };
        let RawWindowHandle::AppKit(native) = handle.as_raw() else {
            return;
        };
        if self.pending.replace(true) {
            return;
        }
        let thread = MainThreadMarker::new().expect("AppKit window on the main thread");
        // SAFETY: GPUI lends a live NSView through the window handle. Retain it
        // before returning to the event loop, then access it only on the main queue.
        let view = unsafe { native.ns_view.cast::<NSView>().as_ref() }.retain();
        let request = MainThreadBound::new((view, self.pending.clone()), thread);
        DispatchQueue::main().exec_async(move || {
            let thread = MainThreadMarker::new().expect("AppKit main queue");
            let (view, pending) = request.into_inner(thread);
            pending.set(false);
            if view.window().is_some_and(|window| window.isKeyWindow())
                && let Some(layer) = view.layer()
            {
                // The native display callback asks GPUI for its current scene. It
                // must run after GPUI has released the application borrow for input.
                layer.setNeedsDisplay();
                layer.displayIfNeeded();
                CATransaction::flush();
            }
        });
    }
}
