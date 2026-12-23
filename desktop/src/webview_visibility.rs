//! Tells WebView2 when a window is off screen.
//!
//! WebView2 does not notice that its host window was minimized or hidden: the
//! page stays `visible` and keeps its compositor tiles, caches and timers, so
//! its memory barely drops. Once a window has been shown, minimizing or hiding
//! it hides its WebView and lowers the WebView's memory target; bringing the
//! window back restores both. The page then receives `visibilitychange`, and
//! its existing hidden-page rules (paused animations, released mail body
//! documents) apply on Windows too.
//!
//! A window that has stayed hidden since it was created is left alone: its page
//! keeps rendering while hidden so that the first show does not flash an empty
//! WebView. Failures leave the WebView as it was.

use std::collections::HashMap;
use std::sync::{Mutex, PoisonError};

#[cfg(target_os = "windows")]
use tauri::{AppHandle, Manager, WebviewWindow};

/// What each window's WebView was last told: `true` visible, `false` hidden.
/// A window is listed once it has been shown, and forgotten when it is
/// destroyed, so a recreated main window starts over.
#[derive(Default)]
pub(crate) struct WebviewVisibility(Mutex<HashMap<String, bool>>);

impl WebviewVisibility {
    /// Records the window's current state and returns what its WebView has to
    /// be told, if anything.
    fn observe(&self, label: &str, visible: bool, minimized: bool) -> Option<bool> {
        let mut told = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let (next, send) = transition(told.get(label).copied(), visible, minimized);
        if let Some(next) = next {
            told.insert(label.to_owned(), next);
        }
        next.filter(|_| send)
    }

    fn forget(&self, label: &str) {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(label);
    }
}

/// The next state of a WebView last told `told`, and whether it has to be sent.
/// `visible` is the window's own visibility, which minimizing does not clear.
/// A new WebView starts visible, so a window that is shown (minimized or not)
/// counts as told visible; one hidden since its creation is not tracked yet.
fn transition(told: Option<bool>, visible: bool, minimized: bool) -> (Option<bool>, bool) {
    match told.or(visible.then_some(true)) {
        None => (None, false),
        Some(told) => {
            let on_screen = visible && !minimized;
            (Some(on_screen), told != on_screen)
        }
    }
}

/// Brings a window's WebView in line with the window. Reading the window and
/// telling its WebView both run on the main thread in call order, so the last
/// state read is the one the WebView ends up with.
#[cfg(target_os = "windows")]
pub(crate) fn sync(app: &AppHandle, label: &str) {
    let handle = app.clone();
    let label = label.to_owned();
    let _ = app.run_on_main_thread(move || {
        let (Some(window), Some(state)) = (
            handle.get_webview_window(&label),
            handle.try_state::<WebviewVisibility>(),
        ) else {
            return;
        };
        // An unreadable state counts as on screen: never hide by mistake.
        let visible = window.is_visible().unwrap_or(true);
        let minimized = window.is_minimized().unwrap_or(false);
        if let Some(visible) = state.observe(&label, visible, minimized) {
            tell(&window, visible);
        }
    });
}

/// Every window, after an explicit show or hide that may not raise a window
/// event of its own.
#[cfg(target_os = "windows")]
pub(crate) fn sync_all(app: &AppHandle) {
    for label in app.webview_windows().into_keys() {
        sync(app, &label);
    }
}

#[cfg(target_os = "windows")]
pub(crate) fn forget(app: &AppHandle, label: &str) {
    if let Some(state) = app.try_state::<WebviewVisibility>() {
        state.forget(label);
    }
}

/// Coming back: the normal memory target first, then visible. Going away: hidden
/// first, then the low target. The memory target needs `ICoreWebView2_19`;
/// older WebView2 runtimes only get the visibility change.
#[cfg(target_os = "windows")]
#[allow(unsafe_code)]
fn tell(window: &WebviewWindow, visible: bool) {
    use webview2_com::Microsoft::Web::WebView2::Win32::{
        COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_LOW, COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_NORMAL,
        ICoreWebView2_19,
    };
    use windows::core::Interface;

    let _ = window.with_webview(move |webview| {
        let controller = webview.controller();
        // SAFETY: with_webview runs on the main thread that owns the WebView2
        // controller; these calls only change WebView state and report
        // failures as results, which are ignored.
        unsafe {
            let memory = controller
                .CoreWebView2()
                .and_then(|core| core.cast::<ICoreWebView2_19>());
            if visible {
                if let Ok(memory) = &memory {
                    let _ = memory
                        .SetMemoryUsageTargetLevel(COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_NORMAL);
                }
                let _ = controller.SetIsVisible(true);
            } else {
                let _ = controller.SetIsVisible(false);
                if let Ok(memory) = &memory {
                    let _ = memory
                        .SetMemoryUsageTargetLevel(COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_LOW);
                }
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_window_hidden_since_creation_is_left_alone() {
        let state = WebviewVisibility::default();
        assert_eq!(state.observe("main", false, false), None);
        assert_eq!(state.observe("main", false, false), None);
        // Its first show sends nothing either: a new WebView starts visible.
        assert_eq!(state.observe("main", true, false), None);
    }

    #[test]
    fn minimizing_and_restoring_a_shown_window_hides_and_shows_its_webview() {
        let state = WebviewVisibility::default();
        assert_eq!(state.observe("main", true, false), None);
        assert_eq!(state.observe("main", true, true), Some(false));
        assert_eq!(state.observe("main", true, true), None);
        assert_eq!(state.observe("main", true, false), Some(true));
        assert_eq!(state.observe("main", true, false), None);
    }

    #[test]
    fn hiding_and_showing_a_shown_window_hides_and_shows_its_webview() {
        let state = WebviewVisibility::default();
        assert_eq!(state.observe("main", true, false), None);
        assert_eq!(state.observe("main", false, false), Some(false));
        assert_eq!(state.observe("main", true, false), Some(true));
    }

    #[test]
    fn a_window_first_seen_minimized_has_been_shown() {
        // The show itself raised no event, but a minimized window is on the
        // taskbar: its WebView started visible and is now off screen.
        let state = WebviewVisibility::default();
        assert_eq!(state.observe("composer-1", true, true), Some(false));
    }

    #[test]
    fn windows_are_tracked_separately_and_forgotten_when_destroyed() {
        let state = WebviewVisibility::default();
        assert_eq!(state.observe("main", true, false), None);
        assert_eq!(state.observe("composer-1", true, false), None);
        assert_eq!(state.observe("main", false, false), Some(false));
        assert_eq!(state.observe("composer-1", true, false), None);
        // A recreated main window boots hidden again and is left alone.
        state.forget("main");
        assert_eq!(state.observe("main", false, false), None);
    }
}
