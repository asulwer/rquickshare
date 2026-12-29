// Additional terms apply to parts of this file: see ADDITIONAL-TERMS.md.

use std::{path::PathBuf, sync::Arc, time::Duration};

use rqs_lib::Visibility;
use tauri::{AppHandle, Emitter, Wry};
use tauri_plugin_store::{Store, StoreExt};

fn get_store(app_handle: &AppHandle) -> Arc<Store<Wry>> {
    app_handle
        .store_builder(".settings.json")
        .auto_save(Duration::from_millis(100))
        .build()
        .unwrap()
}

pub fn init_default(app_handle: &AppHandle) {
    let store = get_store(app_handle);

    if !store.has("autostart") {
        store.set("autostart", true);
    }

    if !store.has("realclose") {
        store.set("realclose", false);
    }

    if !store.has("visibility") {
        store.set("visibility", Visibility::Visible as u8);
    }

    if !store.has("startminimized") {
        store.set("startminimized", false);
    }

    if !store.has("nearby_alerts") {
        store.set("nearby_alerts", true);
    }
}

pub fn get_realclose(app_handle: &AppHandle) -> bool {
    let store = get_store(app_handle);

    store
        .get("realclose")
        .and_then(|json| json.as_bool())
        .unwrap_or_default()
}

pub fn get_port(app_handle: &AppHandle) -> Option<u32> {
    let store = get_store(app_handle);

    store
        .get("port")
        .and_then(|json| json.as_u64().map(|v| v as u32))
}

pub fn get_visibility(app_handle: &AppHandle) -> Visibility {
    let store = get_store(app_handle);

    store
        .get("visibility")
        .and_then(|json| json.as_u64().and_then(Visibility::from_raw_value))
        .unwrap_or(Visibility::Visible)
}

pub fn set_visibility(app_handle: &AppHandle, v: Visibility) -> Result<(), anyhow::Error> {
    let store = get_store(app_handle);

    store.set("visibility", v as u8);
    app_handle.emit("visibility_updated", ())?;

    Ok(())
}

/// Temporarily's 60 s timer lives in the mDNS server and doesn't survive a
/// restart, so quitting before it ran out would bring Temporarily back at the
/// next launch. Start hidden instead, as the timer would have left it.
pub fn reset_temporarily(app_handle: &AppHandle) {
    if get_visibility(app_handle) == Visibility::Temporarily {
        let store = get_store(app_handle);
        store.set("visibility", Visibility::Invisible as u8);
    }
}

pub fn get_download_path(app_handle: &AppHandle) -> Option<PathBuf> {
    let store = get_store(app_handle);

    store
        .get("download_path")
        .and_then(|json| json.as_str().map(PathBuf::from))
}

pub fn get_logging_level(app_handle: &AppHandle) -> Option<String> {
    let store = get_store(app_handle);

    store
        .get("debug_level")
        .and_then(|json| json.as_str().map(String::from))
}

/// The user's chosen device name, or `None` to advertise the hostname.
///
/// Deliberately not seeded in `init_default`: an absent key means "follow the
/// hostname", so a machine renamed at the OS level keeps advertising correctly
/// instead of being pinned to whatever it was called at first launch.
pub fn get_device_name(app_handle: &AppHandle) -> Option<String> {
    let store = get_store(app_handle);

    store
        .get("device_name")
        .and_then(|json| json.as_str().map(String::from))
        .map(|name| name.trim().to_owned())
        .filter(|name| !name.is_empty())
}

pub fn set_device_name(app_handle: &AppHandle, name: Option<String>) {
    let store = get_store(app_handle);

    match name {
        Some(name) => store.set("device_name", name),
        // Removing the key restores the hostname fallback rather than storing
        // the hostname as if the user had picked it.
        None => {
            store.delete("device_name");
        }
    }
}

pub fn get_startminimized(app_handle: &AppHandle) -> bool {
    let store = get_store(app_handle);

    store
        .get("startminimized")
        .and_then(|json| json.as_bool())
        .unwrap_or_default()
}

/// Whether to alert when a nearby device is sharing. Listening for that can
/// keep Bluetooth mice and keyboards from reconnecting, so it's a setting.
pub fn get_nearby_alerts(app_handle: &AppHandle) -> bool {
    let store = get_store(app_handle);

    store
        .get("nearby_alerts")
        .and_then(|json| json.as_bool())
        .unwrap_or(true)
}
