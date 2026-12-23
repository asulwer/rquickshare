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
