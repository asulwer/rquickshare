use tauri::AppHandle;

/// The clipboard's text, for auto-stage and Ctrl+V. `None` when it holds no
/// text.
///
/// On Linux this goes through GTK instead of the clipboard plugin (#124). The
/// plugin's arboard only reads Wayland through the data-control protocol,
/// which GNOME doesn't implement, and then falls back to X11, which the
/// Flatpak doesn't have on a Wayland session. GTK reads the clipboard the
/// ordinary Wayland way, which works on any compositor while the window has
/// focus, and both callers only run when it does.
#[tauri::command]
pub async fn read_clipboard_text(app_handle: AppHandle) -> Result<Option<String>, String> {
    let text = read(&app_handle).await;
    if let Err(e) = &text {
        warn!("read_clipboard_text: {e}");
    }
    text
}

#[cfg(target_os = "linux")]
async fn read(app_handle: &AppHandle) -> Result<Option<String>, String> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    // GTK may only be used from its main thread, and it answers there once
    // the app that owns the clipboard has sent the text.
    app_handle
        .run_on_main_thread(move || {
            gtk::Clipboard::get(&gtk::gdk::SELECTION_CLIPBOARD).request_text(move |_, text| {
                if tx.send(text.map(str::to_owned)).is_err() {
                    debug!("read_clipboard_text: nobody waits for the text any more");
                }
            });
        })
        .map_err(|e| format!("couldn't reach the main thread: {e}"))?;
    // GTK always calls back, with no text if the owner doesn't answer. The
    // sender only goes away unused if the main loop stopped first.
    rx.await
        .map_err(|e| format!("GTK dropped the request: {e}"))
}

#[cfg(not(target_os = "linux"))]
async fn read(app_handle: &AppHandle) -> Result<Option<String>, String> {
    use tauri_plugin_clipboard_manager::ClipboardExt;

    match app_handle.clipboard().read_text() {
        Ok(text) => Ok(Some(text)),
        // arboard fails when the clipboard holds an image or nothing at all,
        // and the plugin turns every error into a string, so that can't be
        // told apart from a real failure. Auto-stage reads on every focus,
        // so treat it as no text rather than warn each time.
        Err(e) => {
            debug!("read_clipboard_text: no text on the clipboard: {e}");
            Ok(None)
        }
    }
}

/// Put text on the clipboard, for the Copy button on a received text. The
/// button is in the window, so the window has focus when this runs.
#[tauri::command]
pub fn write_clipboard_text(app_handle: AppHandle, text: String) -> Result<(), String> {
    let written = write_text(&app_handle, text);
    if let Err(e) = &written {
        warn!("write_clipboard_text: {e}");
    }
    written
}

/// Put text on the clipboard and remember it as the app's own.
pub fn write_text(app_handle: &AppHandle, text: String) -> Result<(), String> {
    set_text(app_handle, text.clone())?;
    remember_own(app_handle, text);
    Ok(())
}

/// On Linux through GTK, for the same reason as reading: arboard can't reach
/// GNOME's Wayland clipboard either. GTK keeps offering the text for as long
/// as the app runs, tray included.
#[cfg(target_os = "linux")]
fn set_text(app_handle: &AppHandle, text: String) -> Result<(), String> {
    app_handle
        .run_on_main_thread(move || {
            gtk::Clipboard::get(&gtk::gdk::SELECTION_CLIPBOARD).set_text(&text);
        })
        .map_err(|e| format!("couldn't reach the main thread: {e}"))
}

#[cfg(not(target_os = "linux"))]
fn set_text(app_handle: &AppHandle, text: String) -> Result<(), String> {
    use tauri_plugin_clipboard_manager::ClipboardExt;

    app_handle
        .clipboard()
        .write_text(text)
        .map_err(|e| e.to_string())
}

/// Text the app put on the clipboard is what auto-stage last saw, so coming
/// back to the window doesn't stage it to send. The page keeps its own copy
/// of that, hence the event; a window opened later loads it from `PageState`.
fn remember_own(app_handle: &AppHandle, text: String) {
    use tauri::{Emitter, Manager};

    if let Some(state) = app_handle.try_state::<crate::AppState>() {
        state
            .page
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .last_clipboard = Some(text.clone());
    }
    if let Err(e) = app_handle.emit("clipboard_written", text) {
        warn!("clipboard_written: {e}");
    }
}

/// Text a notification's Copy is holding until the window has focus.
#[cfg(target_os = "linux")]
#[derive(Default)]
pub struct PendingCopy(std::sync::Mutex<Option<String>>);

/// Copy for a notification's action. X11 takes a clipboard write from any
/// app, so write straight away there. GNOME's Wayland only takes one from
/// the app with keyboard focus, and the action runs while the user is
/// looking at the notification instead. So unless the window has focus,
/// hold the text and raise the window, and the page writes it once the
/// window has focus (`take_pending_copy`) and says so in a toast. GNOME may
/// only show a "ready" banner instead of raising the window; the copy then
/// happens when the user brings it up.
#[cfg(target_os = "linux")]
pub fn copy_from_notification(app_handle: &AppHandle, text: String) {
    let handle = app_handle.clone();
    // On the main thread, where the window's `Focused` event is handled too:
    // a focus that lands first is seen here and the text is written, and one
    // that lands after finds the held text.
    let queued = app_handle.run_on_main_thread(move || {
        use tauri::Manager;

        if !on_wayland() || crate::main_window_in_view(&handle) {
            debug!("copy_from_notification: writing now");
            if let Err(e) = write_text(&handle, text) {
                error!("Couldn't copy the received text: {e}");
            }
            return;
        }
        if let Some(pending) = handle.try_state::<PendingCopy>() {
            // A newer Copy replaces one the window hasn't offered yet.
            *pending.0.lock().unwrap_or_else(|e| e.into_inner()) = Some(text);
        }
        debug!("copy_from_notification: holding the text until the window has focus");
        crate::open_main_window(&handle);
    });
    if let Err(e) = queued {
        error!("Couldn't copy the received text: couldn't reach the main thread: {e}");
    }
}

/// Whether GTK talks to a Wayland compositor rather than an X server
/// (XWayland included).
#[cfg(target_os = "linux")]
fn on_wayland() -> bool {
    use gtk::glib::prelude::*;

    gtk::gdk::Display::default().is_some_and(|d| d.type_().name() == "GdkWaylandDisplay")
}

/// The text a notification's Copy left for the page to write, once.
#[cfg(target_os = "linux")]
#[tauri::command]
pub fn take_pending_copy(pending: tauri::State<'_, PendingCopy>) -> Option<String> {
    pending.0.lock().unwrap_or_else(|e| e.into_inner()).take()
}

/// Only Linux's notifications carry a Copy action.
#[cfg(not(target_os = "linux"))]
#[tauri::command]
pub fn take_pending_copy() -> Option<String> {
    None
}
