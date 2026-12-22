use tauri::AppHandle;
use tauri_plugin_autostart::ManagerExt;

/// Turns start at login on or off and returns whether it ended up on.
///
/// Inside a Flatpak the autostart plugin's `.desktop` file lands in the
/// sandbox's private config directory, which the session never reads, and
/// names a binary path that doesn't exist on the host (#119). There the
/// Background portal writes the entry on the host instead. The user can refuse
/// it, so the result can be off even when on was asked for.
#[tauri::command]
pub async fn set_autostart(app: AppHandle, enabled: bool) -> Result<bool, String> {
    #[cfg(target_os = "linux")]
    if super::is_flatpak() {
        return portal::request(enabled).await;
    }

    let launcher = app.autolaunch();
    if enabled {
        launcher.enable()
    } else {
        launcher.disable()
    }
    .map_err(|e| e.to_string())?;

    Ok(enabled)
}

#[cfg(target_os = "linux")]
mod portal {
    use ashpd::desktop::{background::Background, ResponseError};

    pub async fn request(enabled: bool) -> Result<bool, String> {
        // Waits for the portal's Response signal, which comes after the user
        // answers its dialog when the desktop asks.
        granted(
            Background::request()
                .reason("Start RQuickShare when you log in, ready to receive files")
                .auto_start(enabled)
                .command(["rquickshare"])
                .dbus_activatable(false)
                .send()
                .await
                .and_then(|request| request.response())
                .map(|background| background.auto_start()),
        )
    }

    /// The portal answers "cancelled" when the user refuses, now or earlier in
    /// the desktop's app settings. That leaves start at login off; it isn't a
    /// failure.
    pub(super) fn granted(response: ashpd::Result<bool>) -> Result<bool, String> {
        response.or_else(|e| match e {
            ashpd::Error::Response(ResponseError::Cancelled) => Ok(false),
            e => Err(e.to_string()),
        })
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::portal::granted;
    use ashpd::desktop::ResponseError;

    #[test]
    fn a_refusal_leaves_it_off() {
        assert_eq!(
            granted(Err(ashpd::Error::Response(ResponseError::Cancelled))),
            Ok(false)
        );
    }

    #[test]
    fn a_portal_failure_is_an_error() {
        assert!(granted(Err(ashpd::Error::Response(ResponseError::Other))).is_err());
        assert!(granted(Err(ashpd::Error::NoResponse)).is_err());
    }
}
