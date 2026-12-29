// Additional terms apply to parts of this file: see ADDITIONAL-TERMS.md.

#[cfg(target_os = "linux")]
use ashpd::desktop::notification::{Button, Notification as PortalNotification};
#[cfg(target_os = "linux")]
use notify_rust::{Notification, NotificationHandle};
use rqs_lib::TextPayloadType;
#[cfg(target_os = "linux")]
use rqs_lib::{
    channel::{ChannelAction, ChannelDirection, ChannelMessage},
    Visibility,
};
use tauri::AppHandle;
#[cfg(target_os = "linux")]
use tauri::Manager;
#[cfg(not(target_os = "linux"))]
use tauri_plugin_notification::NotificationExt;

#[cfg(target_os = "linux")]
use tauri_plugin_opener::OpenerExt;

#[cfg(target_os = "linux")]
use crate::cmds;

#[cfg(target_os = "linux")]
mod portal;

/// Longest slice of a received text shown in its notification body.
const TEXT_PREVIEW_CHARS: usize = 200;

/// Freedesktop notification servers render a subset of HTML in the body
/// (`<a href>`, `<img>`), and device names and shared text are the sender's to
/// choose, so escape them before they go in.
#[cfg(target_os = "linux")]
fn escape_markup(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// What a notification is about, and so what its buttons act on.
#[cfg(target_os = "linux")]
#[derive(Debug, PartialEq)]
enum Subject {
    /// An incoming transfer waiting for an answer, by its id.
    Request { id: String },
    /// A device is sharing while this one is hidden.
    Visibility,
    /// A received text, and whether it's a link that may be opened.
    Text { text: String, openable: bool },
}

#[cfg(target_os = "linux")]
impl Subject {
    /// Does what the clicked button says.
    async fn answer(self, action: &str, app_handle: &AppHandle) {
        match (self, action) {
            (Self::Request { id }, "accept") => {
                answer_request(id, ChannelAction::AcceptTransfer, app_handle);
            }
            (Self::Request { id }, "reject") => {
                answer_request(id, ChannelAction::RejectTransfer, app_handle);
            }
            (Self::Visibility, "visible") => {
                if let Err(e) =
                    cmds::change_visibility(Visibility::Temporarily, app_handle.state()).await
                {
                    error!("Couldn't make the device visible: {e}");
                }
            }
            (
                Self::Text {
                    text,
                    openable: true,
                },
                "open",
            ) => {
                if let Err(e) = app_handle.opener().open_url(&text, None::<&str>) {
                    error!("Couldn't open the received link: {e}");
                }
            }
            (Self::Text { text, .. }, "copy") => cmds::copy_from_notification(app_handle, text),
            _ => (),
        }
    }
}

#[cfg(target_os = "linux")]
fn answer_request(id: String, action: ChannelAction, app_handle: &AppHandle) {
    if let Err(e) = cmds::send_to_rs(
        ChannelMessage {
            id,
            direction: ChannelDirection::FrontToLib,
            action: Some(action),
            ..Default::default()
        },
        app_handle.state(),
    ) {
        error!("Couldn't answer the transfer request: {e}");
    }
}

/// Inside a Flatpak, sends notifications through the portal from here on.
#[cfg(target_os = "linux")]
pub fn init(app_handle: &AppHandle) {
    if cmds::is_flatpak() {
        app_handle.manage(portal::Notifier::start(app_handle));
    }
}

/// Takes back a transfer's request once it's answered or over. Portal
/// notifications stay in the desktop's list, so an old Accept would too.
#[cfg(target_os = "linux")]
pub fn withdraw_request_notification(id: &str, app_handle: &AppHandle) {
    if let Some(notifier) = app_handle.try_state::<portal::Notifier>() {
        notifier.withdraw_request(id);
    }
}

/// Shows a notification: through the portal in a Flatpak, and otherwise
/// straight on the notification server. The portal takes the body as plain
/// text, but the server may render markup, so only there is it escaped.
#[cfg(target_os = "linux")]
fn show(
    subject: Subject,
    summary: &str,
    body: &str,
    buttons: &[(&str, &str)],
    app_handle: &AppHandle,
) {
    if let Some(notifier) = app_handle.try_state::<portal::Notifier>() {
        let notification = buttons.iter().fold(
            PortalNotification::new(summary).body(body),
            |notification, (action, label)| notification.button(Button::new(label, action)),
        );
        notifier.show(subject, notification);
        return;
    }

    let mut notification = Notification::new();
    notification
        .summary(&escape_markup(summary))
        .body(&escape_markup(body));
    for (action, label) in buttons {
        notification.action(action, label);
    }
    if subject == Subject::Visibility {
        // A fixed id, so a new one replaces the last instead of stacking.
        notification.id(1919);
    }
    match notification.show() {
        Ok(handle) => answer_when_clicked(handle, subject, app_handle.clone()),
        Err(e) => error!("Couldn't show notification: {e}"),
    }
}

#[cfg(target_os = "linux")]
fn answer_when_clicked(handle: NotificationHandle, subject: Subject, app_handle: AppHandle) {
    debug!("showing notification {}", handle.id());
    tokio::task::spawn(async move {
        // wait_for_action blocks until the user clicks or the notification
        // expires, so it can't sit on an async worker: a handful of pending
        // requests would stall the runtime. It also takes a sync closure, which
        // is why the action is carried back out rather than acted on in place.
        let chosen = tokio::task::spawn_blocking(move || {
            let mut chosen: Option<String> = None;
            handle.wait_for_action(|action| chosen = Some(action.to_owned()));
            chosen
        })
        .await;
        debug!("wait_for_action returned {chosen:?}");

        if let Ok(Some(action)) = chosen {
            subject.answer(&action, &app_handle).await;
        }
    });
}

/// Asks about an incoming transfer. On Linux the notification carries Accept
/// and Reject buttons, so it needs the transfer's id to answer for it.
#[cfg(target_os = "linux")]
pub fn send_request_notification(name: String, id: String, app_handle: &AppHandle) {
    show(
        Subject::Request { id },
        "RQuickShare",
        &format!("{name} want to initiate a transfer"),
        &[("accept", "Accept"), ("reject", "Reject")],
        app_handle,
    );
}

/// Elsewhere the notification plugin has no action buttons, so it only says
/// who is asking; the answer comes from the window.
#[cfg(not(target_os = "linux"))]
pub fn send_request_notification(name: String, app_handle: &AppHandle) {
    let _ = app_handle
        .notification()
        .builder()
        .title("RQuickShare")
        .body(format!("{name} want to initiate a transfer"))
        .show();
}

pub fn send_temporarily_notification(app_handle: &AppHandle) {
    let summary = "A nearby device is sharing";

    #[cfg(not(target_os = "linux"))]
    let _ = app_handle
        .notification()
        .builder()
        .title(summary)
        .body("You're hidden, so it can't see this computer. Open RQuickShare to become visible.")
        .show();

    #[cfg(target_os = "linux")]
    show(
        Subject::Visibility,
        summary,
        "You're hidden, so it can't see this computer. Become visible for 1 minute to receive?",
        &[("visible", "Visible for 1 min"), ("ignore", "Stay hidden")],
        app_handle,
    );
}

/// Tell the user a text/link share landed, with Copy (and Open, for links)
/// right on the notification so they don't have to dig the window out.
pub fn send_text_notification(
    name: String,
    text_type: TextPayloadType,
    text: String,
    app_handle: &AppHandle,
) {
    let mut body: String = text.chars().take(TEXT_PREVIEW_CHARS).collect();
    if body.len() < text.len() {
        body.push('…');
    }
    let summary = match text_type {
        TextPayloadType::Url => format!("{name} shared a link"),
        TextPayloadType::Wifi => format!("{name} shared a Wi-Fi network"),
        TextPayloadType::Text => format!("{name} shared text"),
    };

    #[cfg(not(target_os = "linux"))]
    let _ = app_handle
        .notification()
        .builder()
        .title(&summary)
        .body(&body)
        .show();

    #[cfg(target_os = "linux")]
    {
        // The Rust-side opener isn't bound by the capability scope, so only
        // offer Open for plain web links - not file:// or app-specific schemes
        // a sender could slip in.
        let openable = matches!(text_type, TextPayloadType::Url)
            && (text.starts_with("https://") || text.starts_with("http://"));

        let buttons: &[(&str, &str)] = if openable {
            &[("open", "Open"), ("copy", "Copy")]
        } else {
            &[("copy", "Copy")]
        };
        show(
            Subject::Text { text, openable },
            &summary,
            &body,
            buttons,
            app_handle,
        );
    }
}
