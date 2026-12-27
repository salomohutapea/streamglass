//! Gives focus back to the app the user was in when the Breakpoints (paused traffic) window closes.
//!
//! A held request brings Streamglass forward over whatever app is in use. When that window closes,
//! macOS focuses the next Streamglass window, which would leave the user in the main window
//! instead of the app they were working in. This applies to the paused window only; closing any
//! other window keeps the normal macOS behaviour.

use std::time::Duration;

use gpui_kit::{App, Global};

use crate::app;
use crate::state::WindowKey;

/// Activation changes arrive in bursts while macOS switches apps; only the settled state counts.
const SETTLE: Duration = Duration::from_millis(300);

/// Process ID of an app.
type Pid = i32;

/// App to return to when the paused window closes.
#[derive(Default)]
struct ReturnTarget(Option<Pid>);

impl Global for ReturnTarget {}

/// Where the user is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Place {
    OtherApp(Pid),
    PausedWindow,
    /// Any other Streamglass window.
    Streamglass,
    /// Streamglass is in front without a focused window, for example while one of its menus is
    /// open. Says nothing about where the user wants to be.
    Unknown,
}

/// The app to return to after the user has settled at `place`. The paused window itself keeps the
/// previous answer; picking another Streamglass window means the user wants to be in Streamglass.
fn next_target(current: Option<Pid>, place: Place) -> Option<Pid> {
    match place {
        Place::OtherApp(pid) => Some(pid),
        Place::PausedWindow | Place::Unknown => current,
        Place::Streamglass => None,
    }
}

fn current_place(cx: &App) -> Place {
    if let Some(pid) = platform::frontmost_other_app() {
        return Place::OtherApp(pid);
    }
    let paused = app::store(cx).read(cx).windows.handle(&WindowKey::Paused);
    match cx.active_window() {
        Some(active) if Some(active) == paused => Place::PausedWindow,
        Some(_) => Place::Streamglass,
        None => Place::Unknown,
    }
}

/// Record where the user is right now. Call before a held request brings Streamglass forward.
pub fn remember(cx: &mut App) {
    let place = current_place(cx);
    let target = cx.default_global::<ReturnTarget>();
    target.0 = next_target(target.0, place);
}

/// Record where the user ends up after a window gained or lost focus. Does nothing unless the
/// paused window is open.
pub fn note_activation_change(cx: &mut App) {
    if !paused_window_open(cx) {
        return;
    }
    cx.spawn(async move |cx| {
        cx.background_executor().timer(SETTLE).await;
        cx.update(|cx| {
            if paused_window_open(cx) {
                remember(cx);
            }
        });
    })
    .detach();
}

/// The paused window is closing. If it had focus, hand focus to the remembered app; if the user
/// is already elsewhere, leave focus alone. Runs after the window is gone, because macOS focuses
/// the next Streamglass window while removing it.
pub fn paused_window_closing(had_focus: bool, cx: &mut App) {
    let target = cx.default_global::<ReturnTarget>().0.take();
    if had_focus && let Some(pid) = target {
        cx.defer(move |_| {
            if platform::frontmost_other_app().is_none() {
                platform::activate(pid);
            }
        });
    }
}

fn paused_window_open(cx: &App) -> bool {
    app::store(cx)
        .read(cx)
        .windows
        .handle(&WindowKey::Paused)
        .is_some()
}

#[cfg(target_os = "macos")]
mod platform {
    use objc2::runtime::{AnyClass, AnyObject, Bool};
    use objc2::{msg_send, sel};

    use super::Pid;

    /// The frontmost app, unless it is Streamglass.
    pub(super) fn frontmost_other_app() -> Option<Pid> {
        let workspace_class = AnyClass::get(c"NSWorkspace")?;
        // SAFETY: called on GPUI's main thread; `sharedWorkspace`, `frontmostApplication` and
        // `processIdentifier` are standard AppKit methods with these signatures.
        let pid: Pid = unsafe {
            let workspace: *mut AnyObject = msg_send![workspace_class, sharedWorkspace];
            let front: *mut AnyObject = msg_send![workspace.as_ref()?, frontmostApplication];
            msg_send![front.as_ref()?, processIdentifier]
        };
        (pid > 0 && u32::try_from(pid).ok() != Some(std::process::id())).then_some(pid)
    }

    /// Bring the app with `pid` to the front; does nothing if it has quit.
    pub(super) fn activate(pid: Pid) {
        let (Some(running_class), Some(app_class)) = (
            AnyClass::get(c"NSRunningApplication"),
            AnyClass::get(c"NSApplication"),
        ) else {
            return;
        };
        // SAFETY: called on GPUI's main thread. The selectors are standard AppKit methods; the
        // macOS 14 cooperative-activation pair is used only when the running system has it.
        unsafe {
            let target: *mut AnyObject =
                msg_send![running_class, runningApplicationWithProcessIdentifier: pid];
            let Some(target) = target.as_ref() else {
                return;
            };
            // `NSApplicationActivateIgnoringOtherApps`: needed before macOS 14, ignored since.
            const IGNORING_OTHER_APPS: usize = 1 << 1;
            let options: usize = 0;
            let cooperative: Bool = msg_send![
                target,
                respondsToSelector: sel!(activateFromApplication:options:)
            ];
            let _: Bool = if cooperative.as_bool() {
                let app: *mut AnyObject = msg_send![app_class, sharedApplication];
                if let Some(app) = app.as_ref() {
                    let _: () = msg_send![app, yieldActivationToApplication: target];
                }
                let current: *mut AnyObject = msg_send![running_class, currentApplication];
                msg_send![target, activateFromApplication: current, options: options]
            } else {
                msg_send![target, activateWithOptions: IGNORING_OTHER_APPS]
            };
        }
    }
}

#[cfg(not(target_os = "macos"))]
mod platform {
    use super::Pid;

    pub(super) fn frontmost_other_app() -> Option<Pid> {
        None
    }

    pub(super) fn activate(_pid: Pid) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn focus_returns_to_the_last_app_unless_the_user_moved_into_streamglass() {
        // A request is held while another app is in front, then the paused window takes focus.
        let target = next_target(None, Place::OtherApp(42));
        assert_eq!(next_target(target, Place::PausedWindow), Some(42));
        // Switching to a different app and back makes that one the target.
        assert_eq!(next_target(target, Place::OtherApp(7)), Some(7));
        // Choosing the main window (or any other Streamglass window) keeps the user there.
        assert_eq!(next_target(target, Place::Streamglass), None);
        assert_eq!(next_target(None, Place::PausedWindow), None);
        // Opening a menu leaves no focused window for a moment; the target survives it.
        assert_eq!(next_target(target, Place::Unknown), Some(42));
    }
}
