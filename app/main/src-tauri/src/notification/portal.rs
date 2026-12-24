//! Notifications through the desktop portal, for the Flatpak. Every sandbox may
//! use the portal, so the app doesn't need access to the notification server
//! itself.

use std::collections::HashMap;
use std::pin::pin;
use std::time::{SystemTime, UNIX_EPOCH};

use ashpd::desktop::notification::{Action, Notification, NotificationProxy};
use futures_util::StreamExt;
use tauri::AppHandle;
use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender};

use super::Subject;

/// Hands notifications to the task that shows them. Managed by Tauri only
/// inside a Flatpak, so its presence is what picks the portal.
pub struct Notifier(UnboundedSender<(Subject, Notification)>);

impl Notifier {
    pub fn start(app_handle: &AppHandle) -> Self {
        let (sender, receiver) = mpsc::unbounded_channel();
        let capp_handle = app_handle.clone();
        tauri::async_runtime::spawn(async move {
            if let Err(e) = run(receiver, &capp_handle).await {
                error!("Couldn't use the notification portal: {e}");
            }
        });
        Self(sender)
    }

    pub fn show(&self, subject: Subject, notification: Notification) {
        if self.0.send((subject, notification)).is_err() {
            error!("Couldn't show notification: the portal task has stopped");
        }
    }
}

/// Shows notifications and answers their buttons. It listens before it shows
/// the first one, so no click can be missed.
async fn run(
    mut receiver: UnboundedReceiver<(Subject, Notification)>,
    app_handle: &AppHandle,
) -> ashpd::Result<()> {
    let proxy = NotificationProxy::new().await?;
    let mut actions = pin!(proxy.receive_action_invoked().await?);
    let mut pending = Pending::new();

    loop {
        tokio::select! {
            Some((subject, notification)) = receiver.recv() => {
                let id = pending.add(subject);
                debug!("portal: showing notification {id}");
                if let Err(e) = proxy.add_notification(&id, notification).await {
                    error!("Couldn't show notification: {e}");
                    pending.take(&id);
                }
            }
            Some(action) = actions.next() => answer(&mut pending, &action, app_handle).await,
            else => return Ok(()),
        }
    }
}

async fn answer(pending: &mut Pending, action: &Action, app_handle: &AppHandle) {
    debug!("portal: {} invoked on {}", action.name(), action.id());
    if let Some(subject) = pending.take(action.id()) {
        subject.answer(action.name(), app_handle).await;
    }
}

/// What each notification on screen is about, by its portal id. It stays here
/// rather than in the button's target because the desktop may save that to
/// disk, and a received text can be a password. The portal doesn't say when a
/// notification is dismissed, so one nobody clicks stays until the app quits.
struct Pending {
    /// Notifications outlive the app, so ids differ between runs. Otherwise a
    /// click on an old Accept could answer for a new transfer.
    run: u128,
    count: u64,
    subjects: HashMap<String, Subject>,
}

impl Pending {
    fn new() -> Self {
        let run = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        Self {
            run,
            count: 0,
            subjects: HashMap::new(),
        }
    }

    fn add(&mut self, subject: Subject) -> String {
        let id = match subject {
            // A fixed id, so a new one replaces the last instead of stacking.
            Subject::Visibility => "visibility".to_owned(),
            Subject::Request { .. } | Subject::Text { .. } => {
                self.count += 1;
                format!("{}-{}", self.run, self.count)
            }
        };
        self.subjects.insert(id.clone(), subject);
        id
    }

    fn take(&mut self, id: &str) -> Option<Subject> {
        self.subjects.remove(id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(id: &str) -> Subject {
        Subject::Request { id: id.to_owned() }
    }

    #[test]
    fn each_request_is_answered_once_for_its_own_transfer() {
        let mut pending = Pending::new();
        let first = pending.add(request("a"));
        let second = pending.add(request("b"));

        assert_ne!(first, second);
        assert_eq!(pending.take(&second), Some(request("b")));
        assert_eq!(pending.take(&second), None);
        assert_eq!(pending.take(&first), Some(request("a")));
    }

    #[test]
    fn visibility_replaces_itself() {
        let mut pending = Pending::new();
        assert_eq!(
            pending.add(Subject::Visibility),
            pending.add(Subject::Visibility)
        );
        assert_eq!(pending.subjects.len(), 1);
    }

    #[test]
    fn a_click_from_an_earlier_run_is_ignored() {
        let mut old = Pending::new();
        old.run = 1;
        let stale = old.add(request("old"));

        let mut pending = Pending::new();
        pending.add(request("new"));
        assert_eq!(pending.take(&stale), None);
    }
}
