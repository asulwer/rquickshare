//! Files dropped on the window inside a Flatpak (#130).
//!
//! WebKit, and so wry, only asks a drag for its plain paths, which the sandbox
//! can't read outside Downloads. The file transfer portal gives the app access
//! to the dropped files themselves, so this asks for that as well.

use std::path::Path;

#[cfg(target_os = "linux")]
use tauri::{AppHandle, Manager};
use tokio::sync::watch;

/// What the portal shared for the latest drag over the window, or `None` while
/// it hasn't answered yet. Stays empty outside a Flatpak.
pub struct SharedFiles(watch::Sender<Option<Vec<String>>>);

impl Default for SharedFiles {
    fn default() -> Self {
        Self(watch::Sender::new(Some(Vec::new())))
    }
}

impl SharedFiles {
    #[cfg(target_os = "linux")]
    fn asked(&self) {
        self.0.send_replace(None);
    }

    #[cfg(target_os = "linux")]
    fn answered(&self, files: Vec<String>) {
        self.0.send_replace(Some(files));
    }

    /// Waits for the portal if it was asked: a quick drop gets here before its
    /// answer does. GTK always reports one, with no files if the drag's source
    /// or the portal fails.
    async fn resolve(&self, paths: Vec<String>) -> Vec<String> {
        let mut answer = self.0.subscribe();
        let shared = match answer.wait_for(Option::is_some).await {
            Ok(files) => files.clone().unwrap_or_default(),
            Err(e) => {
                error!("file_drop: no answer from the portal: {e}");
                return paths;
            }
        };
        if same_names(&paths, &shared) {
            shared
        } else {
            paths
        }
    }
}

/// The paths to send for a drop: the portal's when it shared these files, and
/// otherwise the ones the drop came with.
#[tauri::command]
pub async fn resolve_drop(
    paths: Vec<String>,
    shared: tauri::State<'_, SharedFiles>,
) -> Result<Vec<String>, String> {
    Ok(shared.resolve(paths).await)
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
            capp_handle.state::<SharedFiles>().answered(files);
        });

        // An Invisible keeps itself alive until it's destroyed, and the window
        // is rebuilt each time it's reopened from the tray.
        let creceiver = receiver.clone();
        let capp_handle = app_handle.clone();
        webview.connect_destroy(move |_| {
            // SAFETY: only this function's closures use the widget. The webview
            // that calls them is going away, and they own references, so the
            // pointer stays valid.
            unsafe { creceiver.destroy() };
            // The answer can't arrive any more, so nothing should wait for it.
            capp_handle.state::<SharedFiles>().answered(Vec::new());
        });

        // Motion repeats for as long as the drag is over the window, so ask on
        // the first one after it enters.
        let asked = Rc::new(Cell::new(false));
        let left = asked.clone();
        webview.connect_drag_leave(move |_, _, _| left.set(false));
        webview.connect_drag_motion(move |_, context, _, _, time| {
            if !asked.replace(true) {
                let shared = app_handle.state::<SharedFiles>();
                let targets = context.list_targets();
                let is_portal = |target: &&Atom| TARGETS.contains(&target.name().as_str());
                match targets.iter().find(is_portal) {
                    Some(target) => {
                        shared.asked();
                        receiver.drag_get_data(context, target, time);
                    }
                    None => {
                        debug!("file_drop: this drag doesn't offer the portal");
                        shared.answered(Vec::new());
                    }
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

    #[tokio::test]
    async fn a_drop_without_the_portal_keeps_its_paths() {
        let dropped = paths(&["/home/user/a.txt"]);

        assert_eq!(
            SharedFiles::default().resolve(dropped.clone()).await,
            dropped
        );
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_quick_drop_waits_for_the_portal() {
        let shared = SharedFiles::default();
        let from_portal = paths(&["/run/user/1000/doc/x/a.txt"]);
        shared.asked();

        // join! polls in order, so the drop is waiting before the answer comes.
        let (files, ()) = tokio::join!(biased; shared.resolve(paths(&["/home/user/a.txt"])), async {
            shared.answered(from_portal.clone());
        });

        assert_eq!(files, from_portal);
    }
}
