use std::time::Duration;

use tokio::time::Instant;

pub(crate) const REFRESH_WINDOW: Duration = Duration::from_secs(5 * 60);

/// Client input on one connection. Counts as presence: data on any channel,
/// `pty_request` and `shell_request`. Never counts: `exec_request`,
/// `subsystem_request`, `channel_open_session`, `channel_open_direct_tcpip`,
/// `window_change_request`, `signal`, output, EOF/close and keepalives.
///
/// The call sites cannot be unit-tested (`server::Session` has no public
/// constructor), so this list is the contract.
#[derive(Debug, Default)]
pub(crate) struct Activity {
    last_input: Option<Instant>,
}

impl Activity {
    pub(crate) fn touch(&mut self) {
        self.last_input = Some(Instant::now());
    }

    pub(crate) fn is_active(&self, window: Duration) -> bool {
        self.last_input.is_some_and(|at| at.elapsed() < window)
    }

    pub(crate) fn idle_at(&self, window: Duration) -> Option<Instant> {
        self.last_input.map(|at| at + window)
    }
}

/// Whether a client data chunk is a terminal answering a query rather than a keystroke.
///
/// A resize or an attach makes the client ask the terminal what it is, where the cursor is and
/// what colours it uses; the answers arrive as ordinary channel data. Counting them keeps a
/// session alive forever on a tiling window manager, so they are not presence. Keys and pasted
/// text share the same ESC prefix and do count.
pub(crate) fn is_terminal_reply(data: &[u8]) -> bool {
    let Some(rest) = data.strip_prefix(b"\x1b[") else {
        return data.starts_with(b"\x1b]");
    };
    match rest {
        // Primary and secondary device attributes: ESC [ ? ... c, ESC [ > ... c
        [b'?', .., b'c'] | [b'>', .., b'c'] => true,
        // Cursor position report: ESC [ row ; col R. A modified F3 sends the same shape, which is
        // rare enough to accept losing.
        [.., b'R'] => rest[..rest.len() - 1]
            .iter()
            .all(|b| b.is_ascii_digit() || *b == b';'),
        _ => false,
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

    #[test]
    fn test_terminal_replies_are_not_input() {
        assert!(
            is_terminal_reply(b"\x1b[?62;22c"),
            "primary device attributes"
        );
        assert!(
            is_terminal_reply(b"\x1b[>1;10;0c"),
            "secondary device attributes"
        );
        assert!(
            is_terminal_reply(b"\x1b]10;rgb:ffff/ffff/ffff\x07"),
            "OSC colour answer"
        );
        assert!(is_terminal_reply(b"\x1b[24;80R"), "cursor position report");
    }

    #[test]
    fn test_keys_and_payloads_stay_input() {
        assert!(!is_terminal_reply(b"\x1b[A"), "up arrow");
        assert!(!is_terminal_reply(b"\x1bOP"), "F1");
        assert!(!is_terminal_reply(b"\x1b[200~"), "paste start");
        assert!(!is_terminal_reply(b"\x1b[201~"), "paste end");
        assert!(!is_terminal_reply(b"ls -la\r"), "typed text");
        assert!(!is_terminal_reply(b"\r"), "enter");
    }
}
