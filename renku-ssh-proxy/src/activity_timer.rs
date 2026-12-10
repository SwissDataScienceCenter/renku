use crate::activity::Activity;
use crate::activity::REFRESH_WINDOW;
use crate::data_services::Client;
use russh::ChannelId;
use russh::server;
#[cfg(test)]
use tokio::sync::futures::Notified;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::sync::Notify;

#[derive(Debug)]
pub struct ActivityTimer {
    pub activity: Mutex<Activity>,
    pub activity_notify: Notify,
    pub alive: AtomicBool,
    pub timer_started: AtomicBool,
    shell_channels: Mutex<Vec<ChannelId>>,
}

struct ClientAlerts {
    handle: server::Handle,
    timer: Arc<ActivityTimer>,
}

impl crate::timer::SessionAlerts for ClientAlerts {
    async fn warn(&self, text: &str) {
        let ids = self.timer.shell_channel_ids();
        let count = ids.len();
        for id in ids {
            // A channel that closed between the snapshot and the write is not worth failing over.
            // Stderr, not stdout: on a shell started without a pty (`ssh -T`), stdout would feed
            // the remote command's stdin and run the text.
            if let Err(err) = self
                .handle
                .extended_data(id, 1, format!("\r\n{text}\r\n"))
                .await
            {
                log::warn!("Could not write the idle warning to {id}: {err:?}");
            }
        }
        log::debug!("Idle warning handed to {count} shell channel(s)");
    }

    async fn disconnect(&self, reason: &str) {
        let _ = self
            .handle
            .disconnect(
                russh::Disconnect::ByApplication,
                reason.to_string(),
                String::new(),
            )
            .await;
    }
}

impl ActivityTimer {
    pub fn new() -> Self {
        Self {
            activity: Mutex::new(Activity::default()),
            activity_notify: Notify::new(),
            alive: AtomicBool::new(true),
            timer_started: AtomicBool::new(false),
            shell_channels: Mutex::new(Vec::new()),
        }
    }

    pub(crate) fn shutdown(&self) {
        self.alive.store(false, Ordering::Relaxed);
        self.activity_notify.notify_one();
    }

    pub(crate) fn shell_channel_ids(&self) -> Vec<ChannelId> {
        self.shell_channels
            .lock()
            .expect("shell channels mutex poisoned")
            .clone()
    }

    pub(crate) fn remember_shell(&self, channel: ChannelId) {
        let mut channels = self
            .shell_channels
            .lock()
            .expect("shell channels mutex poisoned");
        if !channels.contains(&channel) {
            channels.push(channel);
        }
    }

    pub(crate) fn forget_shell(&self, channel: ChannelId) {
        self.shell_channels
            .lock()
            .expect("shell channels mutex poisoned")
            .retain(|id| *id != channel);
    }

    pub(crate) fn touch(&self) {
        // A poison means a panic unwound through this per-connection lock, which nothing
        // guarded here can cause: a poison is a bug, so fail loudly rather than hide it.
        let mut activity = self.activity.lock().expect("activity mutex poisoned");
        let reopened = !activity.is_active(REFRESH_WINDOW);
        activity.touch();
        drop(activity);
        if reopened {
            self.activity_notify.notify_one();
        }
    }

    /// A tunnel-only connection (`ssh -N -L`) never opens a session channel, so a timer started
    /// from `channel_open_session` would miss keepalive, warning and close.
    pub(crate) fn start_timer(
        self: &Arc<Self>,
        session: &mut server::Session,
        target_host: String,
        client: Arc<Client>,
    ) {
        if self.timer_started.swap(true, Ordering::Relaxed) {
            return;
        }
        crate::timer::spawn_timer(
            client,
            target_host.clone(),
            Arc::clone(self),
            Arc::new(ClientAlerts {
                handle: session.handle(),
                timer: Arc::clone(self),
            }),
        );
    }

    #[cfg(test)]
    pub(crate) fn is_active(&self, window: std::time::Duration) -> bool {
        self.activity
            .lock()
            .expect("activity mutex poisoned")
            .is_active(window)
    }

    #[cfg(test)]
    pub(crate) fn is_alive(&self) -> bool {
        self.alive.load(Ordering::Relaxed)
    }

    #[cfg(test)]
    pub(crate) fn notified(&self) -> Notified<'_> {
        self.activity_notify.notified()
    }
}
