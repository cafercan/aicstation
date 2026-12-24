//! Lets WebView2 give memory back while the main window is off screen.
//!
//! With the memory target set to low, WebView2 drops caches and GPU buffers
//! it can rebuild (most of what the hidden window holds), and takes them back
//! when set to normal again. Only meant for a window the user cannot see:
//! a low target on a visible page would slow it down.

/// Sets the main webview's memory target: low while off screen, normal
/// otherwise. Best effort; a runtime too old for the setting is left as is.
#[cfg(windows)]
pub fn set_off_screen(app: &tauri::AppHandle, off_screen: bool) {
    use tauri::Manager;
    use webview2_com::Microsoft::Web::WebView2::Win32::{
        ICoreWebView2_19, COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_LOW, COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_NORMAL,
    };
    use windows::core::Interface;

    let Some(w) = app.get_webview_window("main") else { return };
    let level = if off_screen {
        COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_LOW
    } else {
        COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_NORMAL
    };
    let _ = w.with_webview(move |wv| {
        // SAFETY: plain COM calls on the webview's own (UI) thread, which is
        // where with_webview runs this closure.
        unsafe {
            let Ok(core) = wv.controller().CoreWebView2() else { return };
            if let Ok(core) = core.cast::<ICoreWebView2_19>() {
                let _ = core.SetMemoryUsageTargetLevel(level);
            }
        }
    });
}

#[cfg(not(windows))]
pub fn set_off_screen(_app: &tauri::AppHandle, _off_screen: bool) {}
