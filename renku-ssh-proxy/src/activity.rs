use std::time::Duration;

use tokio::time::Instant;

/// Presence window: input within this window means the connection is active.
/// Section 3 of the build shares it as the refresh debounce (at most one touch per window).
pub(crate) const REFRESH_WINDOW: Duration = Duration::from_secs(5 * 60);

/// Client input on one connection. Counts as presence: data on any channel,
/// `pty_request` and `shell_request`. Never counts: `exec_request`,
/// `subsystem_request`, `channel_open_session`, `channel_open_direct_tcpip`,
/// `window_change_request`, `signal`, output, EOF/close and keepalives.
/// Terminal replies are excluded later in the stack (#4777).
///
/// These call sites cannot be unit-tested because russh's `server::Session` has
/// no public constructor, so this list is the contract.
#[derive(Debug, Default)]
pub(crate) struct Activity {
    last_input: Option<Instant>,
}

impl Activity {
    /// Records input.
    pub(crate) fn touch(&mut self) {
        self.last_input = Some(Instant::now());
    }

    /// Whether there was input within `window`. No input ever means inactive.
    pub(crate) fn is_active(&self, window: Duration) -> bool {
        self.last_input.is_some_and(|at| at.elapsed() < window)
    }

    /// The instant the activity window closes after the last input; `None` with no input.
    #[allow(dead_code)] // consumed by the refresh timer added with the keepalive work
    pub(crate) fn idle_at(&self, window: Duration) -> Option<Instant> {
        self.last_input.map(|at| at + window)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[tokio::test(start_paused = true)]
    async fn test_window_boundary() {
        let mut activity = Activity::default();
        assert!(!activity.is_active(REFRESH_WINDOW), "no input is inactive");
        activity.touch();
        assert!(activity.is_active(REFRESH_WINDOW));
        tokio::time::advance(REFRESH_WINDOW - Duration::from_secs(1)).await;
        assert!(activity.is_active(REFRESH_WINDOW));
        tokio::time::advance(Duration::from_secs(1)).await;
        assert!(
            !activity.is_active(REFRESH_WINDOW),
            "exactly one window old is inactive"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn test_touch_only_records() {
        let mut activity = Activity::default();
        activity.touch();
        assert!(activity.is_active(REFRESH_WINDOW), "input opens the window");
        tokio::time::advance(REFRESH_WINDOW).await;
        assert!(
            !activity.is_active(REFRESH_WINDOW),
            "a window later it is closed"
        );
        activity.touch();
        assert!(activity.is_active(REFRESH_WINDOW), "input reopens it");
    }

    #[tokio::test(start_paused = true)]
    async fn test_idle_at_is_one_window_after_the_input() {
        let mut activity = Activity::default();
        assert_eq!(activity.idle_at(REFRESH_WINDOW), None, "never touched");
        activity.touch();
        let idle_at = activity.idle_at(REFRESH_WINDOW).unwrap();
        tokio::time::advance(REFRESH_WINDOW).await;
        assert_eq!(tokio::time::Instant::now(), idle_at);
    }
}
