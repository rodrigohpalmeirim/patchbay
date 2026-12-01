//! A workaround for WebView2 (Windows): pages that stop following their
//! window.
//!
//! A minimized window's WebView2 sits off screen (at -32000,-32000), and
//! Chromium takes the monitor nearest to that point for the one it is on. If
//! that monitor has another scale than the window's own and its settings
//! change meanwhile (its resolution, say; monitors report changes when the
//! PC wakes up), Chromium puts off telling the page about sizes and scales
//! until the WebView2's scale changes too
//! (`RenderWidgetHostViewAura::OnDisplayMetricsChanged`,
//! `needs_to_update_display_metrics_`). Back on its own monitor it never
//! does, so the page keeps the size and scale it had: drawn in a corner of a
//! larger window, through resizes and reloads.
//!
//! Setting the WebView2's rasterization scale to another value ends the
//! wait, however small the difference, and once it has been set a minimized
//! WebView2 no longer takes the scale of the nearest monitor. WebView2 keeps
//! following the scale of the window's monitor after that. So every WebView2
//! gets its scale moved a hair away and back ([`resync`]) when its window is
//! shown or restored, and shortly after the monitors change, the PC wakes up
//! or the session is unlocked ([`watch`]).

use tauri::{AppHandle, WebviewWindow};

/// Makes the WebView2 of `window` tell its page its size and scale again.
/// Only on Windows.
pub fn resync(window: &WebviewWindow) {
    #[cfg(windows)]
    {
        let label = window.label().to_owned();
        let _ = window.with_webview(move |webview| {
            if let Err(e) = win::nudge_scale(&webview.controller()) {
                tracing::debug!(window = %label, "could not nudge the WebView2 scale: {e}");
            }
        });
    }
    #[cfg(not(windows))]
    let _ = window;
}

/// From now on, [`resync`]s every window shortly after the monitors change,
/// the PC wakes up or the session is unlocked. Call once, on the main
/// thread. Only on Windows.
pub fn watch(app: &AppHandle) {
    #[cfg(windows)]
    win::watch(app);
    #[cfg(not(windows))]
    let _ = app;
}

#[cfg(windows)]
mod win {
    use std::cell::RefCell;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::Duration;

    use tauri::{AppHandle, Manager};
    use webview2_com::Microsoft::Web::WebView2::Win32::{
        ICoreWebView2Controller, ICoreWebView2Controller3,
    };
    use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
    use windows::Win32::System::RemoteDesktop::{
        NOTIFY_FOR_THIS_SESSION, WTSRegisterSessionNotification,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, PBT_APMRESUMEAUTOMATIC, RegisterClassW, WINDOW_EX_STYLE,
        WINDOW_STYLE, WM_DISPLAYCHANGE, WM_POWERBROADCAST, WM_WTSSESSION_CHANGE, WNDCLASSW,
        WTS_SESSION_UNLOCK,
    };
    use windows::core::{Interface, w};

    /// How far the rasterization scale is moved: too little to change the
    /// size of a page (in CSS pixels), whatever its width.
    const NUDGE: f64 = 1e-5;
    /// How long after the last change to the monitors (they come in bursts)
    /// the windows are resynced: WebView2 has to have seen it first.
    const SETTLE: Duration = Duration::from_secs(1);

    thread_local! {
        /// For the window procedure of `watch` (main thread).
        static APP: RefCell<Option<AppHandle>> = const { RefCell::new(None) };
    }

    /// Counts the events seen by `watch`.
    static EVENTS: AtomicU64 = AtomicU64::new(0);

    /// Moves the rasterization scale of `controller` away and back. On the
    /// main thread.
    pub fn nudge_scale(controller: &ICoreWebView2Controller) -> windows::core::Result<()> {
        let controller = controller.cast::<ICoreWebView2Controller3>()?;
        let mut scale = 0.0;
        unsafe {
            controller.RasterizationScale(&mut scale)?;
            controller.SetRasterizationScale(scale + NUDGE)?;
            controller.SetRasterizationScale(scale)
        }
    }

    /// Resyncs every window once no further event has come for `SETTLE`.
    fn resync_soon(app: &AppHandle) {
        let event = EVENTS.fetch_add(1, Ordering::SeqCst) + 1;
        let app = app.clone();
        tauri::async_runtime::spawn(async move {
            tokio::time::sleep(SETTLE).await;
            if EVENTS.load(Ordering::SeqCst) == event {
                for window in app.webview_windows().into_values() {
                    super::resync(&window);
                }
            }
        });
    }

    pub fn watch(app: &AppHandle) {
        unsafe extern "system" fn proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
            let event = match msg {
                WM_DISPLAYCHANGE => true,
                WM_POWERBROADCAST => w.0 as u32 == PBT_APMRESUMEAUTOMATIC,
                WM_WTSSESSION_CHANGE => w.0 as u32 == WTS_SESSION_UNLOCK,
                _ => false,
            };
            if event {
                APP.with(|app| {
                    if let Some(app) = &*app.borrow() {
                        resync_soon(app);
                    }
                });
            }
            unsafe { DefWindowProcW(hwnd, msg, w, l) }
        }
        APP.with(|a| *a.borrow_mut() = Some(app.clone()));
        let class = w!("PatchbayDisplayWatch");
        unsafe {
            RegisterClassW(&WNDCLASSW {
                lpfnWndProc: Some(proc),
                lpszClassName: class,
                ..Default::default()
            });
            // A top-level window (these broadcasts skip message-only ones)
            // that is never shown.
            let window = CreateWindowExW(
                WINDOW_EX_STYLE::default(),
                class,
                class,
                WINDOW_STYLE::default(),
                0,
                0,
                0,
                0,
                None,
                None,
                None,
                None,
            );
            match window {
                Ok(hwnd) => {
                    let _ = WTSRegisterSessionNotification(hwnd, NOTIFY_FOR_THIS_SESSION);
                }
                Err(e) => tracing::warn!("cannot watch for display changes: {e}"),
            }
        }
    }
}
