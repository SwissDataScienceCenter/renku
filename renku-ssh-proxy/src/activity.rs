use std::time::Duration;
use tokio::time::Instant;

use crate::data_services::{SessionClient, SessionError};

pub(crate) const REFRESH_WINDOW: Duration = Duration::from_secs(5 * 60);

/// Renku only accepts "now" from the proxy, so a late report overstates how recent the input
/// was. Input this old is dropped instead, e.g. after a long API outage.
const MAX_UNREPORTED_INPUT_AGE: Duration = Duration::from_secs(15 * 60);

#[derive(Debug)]
pub(crate) enum RefreshResult {
    Ok,
    SessionGone,
    Failed,
}

/// What the timer tracks about user input to decide when to report it to Renku: when input
/// happened and whether Renku knows about it, never the input itself.
#[derive(Default)]
pub(crate) struct InputTimes {
    /// When we last received user input through the SSH connection.
    last_input: Option<Instant>,
    /// Whether `last_input` is newer than anything Renku API knows about. Cleared when the
    /// proxy reports it, or when Renku already has a later interaction from somewhere else
    /// (another connection, the Renku UI).
    has_unreported_input: bool,
    /// When the proxy last sent a report to Renku, whether it succeeded or not.
    last_report_sent_at: Option<Instant>,
}

impl InputTimes {
    /// New input was received from the user on the SSH connection.
    pub fn new_input(&mut self, occurred_at: Instant) {
        self.last_input = Some(occurred_at);
        self.has_unreported_input = true;
    }

    ///Sends the last interaction to the Renku API via the client.
    async fn report_to_api<C: SessionClient>(client: &C, session: &str) -> RefreshResult {
        match client.touch_session(session).await {
            Ok(()) => {
                log::debug!("Touched the session for {session}");
                RefreshResult::Ok
            }
            Err(SessionError::SessionGone) => {
                log::info!("Session {session} is gone; stopping the timer");
                RefreshResult::SessionGone
            }
            Err(SessionError::Failed(err)) => {
                log::warn!("Could not touch the session for {session}: {err:#}");
                RefreshResult::Failed
            }
        }
    }

    /// Reports the last input, as "now", if Renku does not know about it yet.
    /// Returns None when nothing was sent: there was no unreported input, the input is older
    /// than `MAX_UNREPORTED_INPUT_AGE`, or Renku's own last interaction (`renku_last_interaction`)
    /// is at least as recent. In the last case reporting "now" would only extend the session for
    /// input Renku has already accounted for.
    /// Pass None for `renku_last_interaction` when it is not known.
    pub async fn maybe_report_to_api<C: SessionClient>(
        &mut self,
        client: &C,
        session: &str,
        renku_last_interaction: Option<Instant>,
    ) -> Option<RefreshResult> {
        if !self.has_unreported_input {
            log::trace!("No unreported input on session {session}");
            return None;
        }
        let input_at = self.last_input?;
        let age = Instant::now().saturating_duration_since(input_at);
        if age > MAX_UNREPORTED_INPUT_AGE {
            log::info!(
                "Dropping input from {age:?} ago on session {session}: older than {MAX_UNREPORTED_INPUT_AGE:?}"
            );
            self.has_unreported_input = false;
            return None;
        }
        if renku_last_interaction.is_some_and(|renku_at| renku_at >= input_at) {
            log::debug!(
                "Renku already has a later interaction for session {session}; not reporting input from {:?} ago",
                Instant::now().saturating_duration_since(input_at),
            );
            self.has_unreported_input = false;
            return None;
        }
        let now = Instant::now();
        log::debug!(
            "Reporting input from {:?} ago on session {session}",
            now.saturating_duration_since(input_at),
        );
        self.last_report_sent_at = Some(now);
        let result = InputTimes::report_to_api(client, session).await;
        if let RefreshResult::Ok = result {
            self.has_unreported_input = false;
        }
        Some(result)
    }

    /// Same as maybe_report_to_api except it will send at most one request per REFRESH_WINDOW to
    /// the Renku API.
    pub async fn debounced_maybe_report_to_api<C: SessionClient>(
        &mut self,
        client: &C,
        session: &str,
        renku_last_interaction: Option<Instant>,
    ) -> Option<RefreshResult> {
        let now = Instant::now();
        if !self
            .last_report_sent_at
            .is_none_or(|sent_at| now - sent_at >= REFRESH_WINDOW)
        {
            log::trace!(
                "Not reporting input on session {session}: last report was under {REFRESH_WINDOW:?} ago"
            );
            return None;
        }
        self.maybe_report_to_api(client, session, renku_last_interaction)
            .await
    }
}

/// Terminal replies are not presence. Resizes and re-attaches make the terminal answer
/// device-attribute, colour and cursor-position queries; those would keep a session alive
/// forever on a tiling window manager. Keys and pasted text use the same ESC prefix and do count.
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
