// Additional terms apply to parts of this file: see ADDITIONAL-TERMS.md.

use std::path::{Path, PathBuf};

use tauri::AppHandle;
use tauri_plugin_opener::OpenerExt;

use crate::AppState;

/// Extensions the OS runs, installs or interprets as code when they are
/// opened. Received files come from whoever is nearby, so "Open" shows these
/// in their folder rather than launching them; the user can still run one
/// deliberately from there.
const RUNNABLE_EXTENSIONS: &[&str] = &[
    // Windows
    "exe",
    "com",
    "scr",
    "pif",
    "cpl",
    "msi",
    "msp",
    "msix",
    "msixbundle",
    "appx",
    "appxbundle",
    "appinstaller",
    "application",
    "appref-ms",
    "bat",
    "cmd",
    "ps1",
    "psm1",
    "psd1",
    "vbs",
    "vbe",
    "js",
    "jse",
    "wsf",
    "wsh",
    "hta",
    "lnk",
    "url",
    "reg",
    "inf",
    "msc",
    "scf",
    "chm",
    "gadget",
    "jar",
    "settingcontent-ms",
    "library-ms",
    "search-ms",
    // Linux
    "desktop",
    "sh",
    "bash",
    "run",
    "appimage",
    "deb",
    "rpm",
    "flatpakref",
    "snap",
    // Anywhere an interpreter is associated
    "py",
    "pyw",
    "pl",
    "rb",
];

fn is_runnable(path: &Path) -> bool {
    path.extension().and_then(|e| e.to_str()).is_some_and(|e| {
        RUNNABLE_EXTENSIONS
            .iter()
            .any(|r| e.eq_ignore_ascii_case(r))
    })
}

/// The files a finished inbound transfer saved. Looked up by transfer id, so
/// the webview never hands us a path to open: it can only ask about files
/// this app itself wrote.
fn received_files(id: &str, state: &AppState) -> Result<Vec<PathBuf>, String> {
    state
        .received
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(id)
        .cloned()
        .filter(|files| !files.is_empty())
        .ok_or_else(|| format!("no received files for transfer {id}"))
}

/// Shows received files, selected, in the file manager. Inside a Flatpak that
/// goes through a portal, which works without access to the file manager
/// itself. The opener plugin has a fallback to the same portal, but it calls it
/// by the wrong name.
async fn reveal(files: &[PathBuf], app: &AppHandle) -> Result<(), String> {
    #[cfg(target_os = "linux")]
    if super::is_flatpak() {
        return portal::reveal(files).await;
    }

    let files = files.to_vec();
    on_main_thread(app, move |app| app.opener().reveal_items_in_dir(files)).await
}

/// Runs an opener plugin call on the main thread. On Windows the plugin
/// initializes COM on its thread as single-threaded and leaves it that way,
/// which must not happen to a tokio worker: the Bluetooth code uses WinRT there.
async fn on_main_thread(
    app: &AppHandle,
    call: impl FnOnce(&AppHandle) -> Result<(), tauri_plugin_opener::Error> + Send + 'static,
) -> Result<(), String> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    let capp = app.clone();
    app.run_on_main_thread(move || {
        if tx.send(call(&capp).map_err(|e| e.to_string())).is_err() {
            debug!("on_main_thread: nobody waits for the result any more");
        }
    })
    .map_err(|e| format!("couldn't reach the main thread: {e}"))?;
    // The sender only goes away unused if the main loop stopped first.
    rx.await
        .map_err(|e| format!("the main thread dropped the call: {e}"))?
}

#[cfg(target_os = "linux")]
mod portal {
    use std::{fs::File, path::PathBuf};

    use ashpd::desktop::{open_uri::OpenDirectoryRequest, ResponseError};

    /// The portal takes one file per call, and another call would replace the
    /// selection or open a second window, depending on the file manager. So of
    /// several files, which all share a folder, only the first is selected.
    pub async fn reveal(files: &[PathBuf]) -> Result<(), String> {
        let first = files.first().ok_or("no received files to show")?;
        let file = File::open(first).map_err(|e| e.to_string())?;

        shown(
            OpenDirectoryRequest::default()
                .send(&file)
                .await
                .and_then(|request| request.response()),
        )
    }

    /// The desktop may ask which app to use. Closing that question isn't a
    /// failure.
    pub(super) fn shown(response: ashpd::Result<()>) -> Result<(), String> {
        match response {
            Ok(()) | Err(ashpd::Error::Response(ResponseError::Cancelled)) => Ok(()),
            Err(e) => Err(e.to_string()),
        }
    }
}

/// "Open" on a received transfer: the file itself when there is one, the
/// folder when there are several, and the folder too for anything that
/// would run. Returns "opened" or "revealed", so the front end can say which.
#[tauri::command]
pub async fn open_received(
    id: String,
    app: AppHandle,
    state: tauri::State<'_, AppState>,
) -> Result<&'static str, String> {
    let files = received_files(&id, &state)?;

    if let [file] = files.as_slice() {
        if is_runnable(file) {
            info!("open_received: {file:?} could run code, revealing it instead");
            reveal(&files, &app).await?;
            return Ok("revealed");
        }
        let path = file.to_string_lossy().into_owned();
        on_main_thread(&app, move |app| app.opener().open_path(path, None::<&str>)).await?;
        return Ok("opened");
    }

    reveal(&files, &app).await?;
    Ok("revealed")
}

/// "Open folder" on a received transfer: its files, selected in the file
/// manager.
#[tauri::command]
pub async fn reveal_received(
    id: String,
    app: AppHandle,
    state: tauri::State<'_, AppState>,
) -> Result<(), String> {
    let files = received_files(&id, &state)?;
    reveal(&files, &app).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runnable_files_are_recognized_whatever_the_case() {
        assert!(is_runnable(Path::new("setup.EXE")));
        assert!(is_runnable(Path::new("dir/run.Bat")));
        assert!(is_runnable(Path::new("launcher.desktop")));
        assert!(is_runnable(Path::new("tool.AppImage")));
        assert!(!is_runnable(Path::new("photo.jpg")));
        assert!(!is_runnable(Path::new("notes.txt")));
        assert!(!is_runnable(Path::new("README")));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn only_a_portal_failure_is_an_error() {
        use ashpd::{desktop::ResponseError, Error};

        assert!(portal::shown(Ok(())).is_ok());
        assert!(portal::shown(Err(Error::Response(ResponseError::Cancelled))).is_ok());
        assert!(portal::shown(Err(Error::Response(ResponseError::Other))).is_err());
        assert!(portal::shown(Err(Error::NoResponse)).is_err());
    }
}
