//! Files dropped on the window inside a Flatpak (#130).
//!
//! WebKit, and so wry, only asks a drag for its plain paths, which the sandbox
//! can't read outside Downloads. The file transfer portal gives the app access
//! to the dropped files themselves, so this asks for that as well.

use std::{path::Path, sync::Mutex};

#[cfg(target_os = "linux")]
use tauri::{AppHandle, Manager};

/// What the portal shared for the latest drag over the window. Stays empty
/// outside a Flatpak.
#[derive(Default)]
pub struct SharedFiles(Mutex<Vec<String>>);

#[cfg(target_os = "linux")]
impl SharedFiles {
    fn set(&self, files: Vec<String>) {
        *self.0.lock().unwrap_or_else(|e| e.into_inner()) = files;
    }
}

/// The paths to send for a drop: the portal's when it shared these files, and
/// otherwise the ones the drop came with.
#[tauri::command]
pub fn resolve_drop(paths: Vec<String>, shared: tauri::State<'_, SharedFiles>) -> Vec<String> {
    let shared = std::mem::take(&mut *shared.0.lock().unwrap_or_else(|e| e.into_inner()));
    if same_names(&paths, &shared) {
        shared
    } else {
        paths
    }
}

/// The portal keeps file names, so different ones mean its reply was for
/// another drag, or that it couldn't share everything.
fn same_names(paths: &[String], shared: &[String]) -> bool {
    paths.len() == shared.len()
        && paths
            .iter()
            .zip(shared)
            .all(|(a, b)| Path::new(a).file_name() == Path::new(b).file_name())
}

/// Asks the portal for files dragged over this window, in a Flatpak.
#[cfg(target_os = "linux")]
pub fn use_portal(window: &tauri::WebviewWindow) {
    if !crate::cmds::is_flatpak() {
        return;
    }
    let app_handle = window.app_handle().clone();
    if let Err(e) = window.with_webview(move |webview| portal::watch(&webview.inner(), app_handle))
    {
        error!("file_drop: couldn't reach the webview: {e}");
    }
}

#[cfg(target_os = "linux")]
mod portal {
    use std::{cell::Cell, rc::Rc};

    use gtk::{gdk::Atom, glib, prelude::*};

    use super::{AppHandle, Manager, SharedFiles};

    /// The portal's format, and the older name some apps offer it under.
    const TARGETS: [&str; 2] = [
        "application/vnd.portal.filetransfer",
        "application/vnd.portal.files",
    ];

    /// GTK sends a drag's data to the widget that asked for it. Asking from a
    /// widget of our own keeps this apart from WebKit's requests, which it
    /// counts, and from wry's.
    pub fn watch(webview: &impl IsA<gtk::Widget>, app_handle: AppHandle) {
        let receiver = gtk::Invisible::new();
        let capp_handle = app_handle.clone();
        receiver.connect_drag_data_received(move |_, _, _, _, data, _, _| {
            // GTK calls the portal here and returns the paths it gives.
            let files: Vec<String> = data
                .uris()
                .iter()
                .filter_map(|uri| glib::filename_from_uri(uri).ok())
                .map(|(path, _)| path.to_string_lossy().into_owned())
                .collect();
            debug!("file_drop: the portal shared {} file(s)", files.len());
            capp_handle.state::<SharedFiles>().set(files);
        });

        // Motion repeats for as long as the drag is over the window, so ask on
        // the first one after it enters.
        let asked = Rc::new(Cell::new(false));
        let left = asked.clone();
        webview.connect_drag_leave(move |_, _, _| left.set(false));
        webview.connect_drag_motion(move |_, context, _, _, time| {
            if !asked.replace(true) {
                app_handle.state::<SharedFiles>().set(Vec::new());
                let targets = context.list_targets();
                let is_portal = |target: &&Atom| TARGETS.contains(&target.name().as_str());
                match targets.iter().find(is_portal) {
                    Some(target) => receiver.drag_get_data(context, target, time),
                    None => debug!("file_drop: this drag doesn't offer the portal"),
                }
            }
            // Leaves the drag to wry and WebKit.
            false
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn paths(paths: &[&str]) -> Vec<String> {
        paths.iter().map(|p| (*p).to_owned()).collect()
    }

    #[test]
    fn the_portals_paths_are_used_only_for_the_same_files() {
        let dropped = paths(&["/home/user/a.txt", "/home/user/b.txt"]);

        assert!(same_names(
            &dropped,
            &paths(&["/run/user/1000/doc/x/a.txt", "/run/user/1000/doc/y/b.txt"])
        ));
        assert!(!same_names(
            &dropped,
            &paths(&["/run/user/1000/doc/x/a.txt"])
        ));
        assert!(!same_names(
            &dropped,
            &paths(&["/run/user/1000/doc/x/a.txt", "/run/user/1000/doc/y/c.txt"])
        ));
        assert!(!same_names(&dropped, &[]));
    }
}
