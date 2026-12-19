/// Whether the app runs inside a Flatpak. Flathub ships its updates, so the
/// window skips the GitHub release check there (#120), and anything that
/// reaches outside the sandbox has to go through a portal instead.
///
/// Flatpak puts `/.flatpak-info` at the root of every sandbox and sets
/// `FLATPAK_ID` for the app; either is enough.
#[tauri::command]
pub fn is_flatpak() -> bool {
    #[cfg(target_os = "linux")]
    return std::path::Path::new("/.flatpak-info").exists()
        || std::env::var_os("FLATPAK_ID").is_some();
    #[cfg(not(target_os = "linux"))]
    false
}
