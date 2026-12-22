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

/// On Linux through GTK, for the same reason as reading: arboard can't reach
/// GNOME's Wayland clipboard either. GTK keeps offering the text for as long
/// as the app runs, tray included.
#[cfg(target_os = "linux")]
pub fn write_text(app_handle: &AppHandle, text: String) -> Result<(), String> {
    app_handle
        .run_on_main_thread(move || {
            gtk::Clipboard::get(&gtk::gdk::SELECTION_CLIPBOARD).set_text(&text);
        })
        .map_err(|e| format!("couldn't reach the main thread: {e}"))
}

#[cfg(not(target_os = "linux"))]
pub fn write_text(app_handle: &AppHandle, text: String) -> Result<(), String> {
    use tauri_plugin_clipboard_manager::ClipboardExt;

    app_handle
        .clipboard()
        .write_text(text)
        .map_err(|e| e.to_string())
}

/// Text a notification's Copy is holding until the window has focus.
#[cfg(target_os = "linux")]
#[derive(Default)]
pub struct PendingCopy(std::sync::Mutex<Option<String>>);

/// Copy for a notification's action. GNOME only takes a clipboard write from
/// the app that has keyboard focus, and the action runs while the user is
/// looking at the notification instead. So unless the window already has
/// focus, raise it and write once it gets focus (`write_pending_copy`).
/// GNOME may only show a "ready" banner for the window instead of raising it;
/// the copy then happens when the user brings the window up.
#[cfg(target_os = "linux")]
pub fn copy_when_focused(app_handle: &AppHandle, text: String) {
    use tauri::Manager;

    if crate::main_window_in_view(app_handle) {
        if let Err(e) = write_text(app_handle, text) {
            error!("Couldn't copy the received text: {e}");
        }
        return;
    }
    let Some(pending) = app_handle.try_state::<PendingCopy>() else {
        return;
    };
    // A newer Copy replaces one that never got its focus.
    *pending.0.lock().unwrap_or_else(|e| e.into_inner()) = Some(text);
    crate::open_main_window(app_handle);
}

/// The window got focus: finish a Copy a notification left waiting for it.
#[cfg(target_os = "linux")]
pub fn write_pending_copy(app_handle: &AppHandle) {
    use tauri::Manager;

    let Some(pending) = app_handle.try_state::<PendingCopy>() else {
        return;
    };
    let text = pending.0.lock().unwrap_or_else(|e| e.into_inner()).take();
    if let Some(text) = text {
        if let Err(e) = write_text(app_handle, text) {
            error!("Couldn't copy the received text: {e}");
        }
    }
}
