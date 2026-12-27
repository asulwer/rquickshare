/// Whether the app runs inside a Flatpak. Flathub ships its updates, so the
/// window skips the GitHub release check there (#120), and anything that
/// reaches outside the sandbox has to go through a portal instead.
#[tauri::command]
pub fn is_flatpak() -> bool {
    rqs_lib::is_flatpak()
}
