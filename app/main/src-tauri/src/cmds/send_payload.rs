use std::path::Path;

use rqs_lib::{OutboundPayload, SendInfo};

use crate::AppState;

#[tauri::command]
pub async fn send_payload(
    message: SendInfo,
    state: tauri::State<'_, AppState>,
) -> Result<(), String> {
    info!("send_payload: {message:?}");

    if let OutboundPayload::Files(files) = &message.ob {
        check_files(files)?;
    }

    state
        .sender_file
        .send(message)
        .await
        .map_err(|e| format!("couldn't send payload: {e}"))
}

/// Quick Share sends a flat list of files - it has no notion of a folder on
/// the wire. Anything else used to fail only once connected, and surface as a
/// bogus "Unexpected disconnection". Reject it up front with a message the UI
/// can show as a toast instead. (The file picker already sets `directory:
/// false`, so this only ever catches dropped folders and files that are gone
/// or that a Flatpak can't see.)
fn check_files(files: &[String]) -> Result<(), String> {
    for path in files.iter().map(Path::new) {
        if path.is_dir() {
            return Err("Folders aren't supported - send the individual files instead".to_owned());
        }
        if !path.is_file() {
            // A Flatpak can't tell a folder it has no access to from a file
            // that doesn't exist.
            let name = path.file_name().unwrap_or(path.as_os_str());
            return Err(format!(
                "Can't read {}. If it's a folder, send the files inside it instead",
                name.to_string_lossy()
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_readable_files_can_be_sent() {
        let file = std::env::current_exe().unwrap();
        let folder = file.parent().unwrap().to_owned();
        let missing = folder.join("not here.txt");
        let [file, folder, missing] =
            [file, folder, missing].map(|p| p.to_string_lossy().into_owned());

        assert!(check_files(std::slice::from_ref(&file)).is_ok());
        assert!(check_files(&[file.clone(), folder])
            .unwrap_err()
            .starts_with("Folders aren't supported"));
        assert!(check_files(&[file, missing])
            .unwrap_err()
            .starts_with("Can't read not here.txt."));
    }
}
