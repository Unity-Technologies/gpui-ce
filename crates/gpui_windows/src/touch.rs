//! Finger input through `WM_POINTER`, fed to GPUI as raw touches.

use gpui_util::ResultExt as _;
use windows::Win32::{
    Foundation::*,
    Graphics::Gdi::ScreenToClient,
    UI::{Input::Pointer::*, WindowsAndMessaging::*},
};

use crate::*;
use gpui::*;

/// The fingers down in one window, keyed by Windows' pointer id.
pub(crate) type WindowsTouches = TouchTracker<(), u32>;

impl WindowsWindowInner {
    /// Handles one `WM_POINTER*` message.
    ///
    /// Only fingers are claimed. Returning `None` leaves mouse, pen and
    /// touchpad pointers to the default handling, and claiming a finger's
    /// messages keeps Windows from promoting it to mouse messages as well.
    pub(crate) fn handle_pointer_msg(
        &self,
        handle: HWND,
        wparam: WPARAM,
        phase: TouchPhase,
    ) -> Option<isize> {
        let pointer_id = wparam.loword() as u32;
        let mut info = POINTER_INFO::default();
        unsafe { GetPointerInfo(pointer_id, &mut info) }.log_err()?;
        if info.pointerType != PT_TOUCH {
            return None;
        }
        let position = self.pointer_position(handle, info.ptPixelLocationRaw)?;
        let cancelled = info.pointerFlags.contains(POINTER_FLAG_CANCELED);
        let mut touches = self.state.touches.borrow_mut();
        let events = match phase {
            TouchPhase::Started => touches.down(pointer_id, (), position).into_vec(),
            TouchPhase::Moved => touches.motion(pointer_id, position).into_iter().collect(),
            TouchPhase::Ended if cancelled => touches.cancel_one(pointer_id).into_iter().collect(),
            TouchPhase::Ended => touches.up(pointer_id).into_iter().collect(),
            TouchPhase::Cancelled => touches.cancel_one(pointer_id).into_iter().collect(),
        };
        drop(touches);
        if events.is_empty() {
            return None;
        }
        for ((), event) in events {
            self.dispatch_touch(event);
        }
        Some(0)
    }

    fn pointer_position(&self, handle: HWND, mut position: POINT) -> Option<Point<Pixels>> {
        unsafe { ScreenToClient(handle, &mut position).ok() }.log_err()?;
        Some(logical_point(
            position.x as f32,
            position.y as f32,
            self.state.scale_factor.get(),
        ))
    }

    fn dispatch_touch(&self, event: TouchEvent) {
        if let Some(mut callback) = self.state.callbacks.input.take() {
            callback(PlatformInput::Touch(event));
            self.state.callbacks.input.set(Some(callback));
        }
    }
}
