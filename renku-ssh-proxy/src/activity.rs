use std::time::Duration;
use tokio::time::Instant;

use crate::data_services::{SessionClient, SessionError};

pub(crate) const REFRESH_WINDOW: Duration = Duration::from_secs(5 * 60);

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
    async fn report_to_api<C: SessionClient>(
        client: &C,
        session: &str,
        input_at: Instant,
    ) -> RefreshResult {
        match client.touch_session(session, input_at).await {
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

    /// Reports the last input if Renku does not know about it yet.
    /// Returns None when nothing was sent: there was no unreported input,
    /// or Renku's own last interaction (`renku_last_interaction`) is at least as recent.
    /// In that case nothing is sent because data-services stores whatever it
    /// gets, and an older time would move the session's deadline backwards.
    /// Pass None for `renku_last_interaction` when it is not known; the input is then always reported.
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
        let result = InputTimes::report_to_api(client, session, input_at).await;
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

/// VS Code Remote-SSH talks to its server through the `code` CLI's exec server, which wraps each
/// message as msgpack `{"method": "servermsg", "params": {"i": <connection>, "body": <bytes>}}`.
const VSCODE_SERVERMSG_PREFIX: &[u8] = b"\x82\xa6method\xa9servermsg\xa6params\x82\xa1i";

/// The `body` is a per-connection deflate stream: keepalives and acks compress to 8-12 bytes,
/// a single terminal keystroke to 18 (measured with VS Code 2026-12).
/// shortcut: a size cut-off, not a decode; if real input ever compresses this small, decode the
/// stream per connection instead.
const VSCODE_CONTROL_MAX_BODY: usize = 15;

/// VS Code's background traffic is not presence. Over Remote-SSH it sends a keepalive on every
/// server connection every 5 s, which would keep a session alive forever. True when `data` is
/// made only of whole exec-server messages with tiny bodies; anything else counts as input.
pub(crate) fn is_vscode_heartbeat(mut data: &[u8]) -> bool {
    if data.is_empty() {
        return false;
    }
    while !data.is_empty() {
        let Some(rest) = data.strip_prefix(VSCODE_SERVERMSG_PREFIX) else {
            return false;
        };
        // `i` is a msgpack uint: positive fixint, uint8 or uint16.
        let rest = match rest {
            //0x00 indicates fixint so we drop the first byte only
            [0x00..=0x7f, rest @ ..] => rest, //fixint
            //0xcc inidcates it is uint8, so we skip the next byte
            [0xcc, _, rest @ ..] => rest,
            //0xcd indicates uint16, so we skip the next 2 bytes
            [0xcd, _, _, rest @ ..] => rest,
            _ => return false,
        };
        // `body` as msgpack bin8; anything bigger is not a heartbeat.
        let Some([0xc4, len, rest @ ..]) = rest.strip_prefix(b"\xa4body") else {
            return false;
        };
        let len = usize::from(*len);
        if len > VSCODE_CONTROL_MAX_BODY || rest.len() < len {
            return false;
        }
        data = &rest[len..];
    }
    true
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

    fn servermsg(i: u8, body: &[u8]) -> Vec<u8> {
        let mut msg = VSCODE_SERVERMSG_PREFIX.to_vec();
        msg.push(i);
        msg.extend_from_slice(b"\xa4body\xc4");
        msg.push(u8::try_from(body.len()).unwrap());
        msg.extend_from_slice(body);
        msg
    }

    #[test]
    fn test_vscode_keepalives_are_not_input() {
        let keepalive = servermsg(2, b"B\xe1\x00\x00\x00\x00\xff\xff");
        assert!(is_vscode_heartbeat(&keepalive), "keepalive (captured)");
        let ack = servermsg(3, b"\x82\xb9\x1c\xb4G\x9e\x01\x00\x00\x00\xff\xff");
        assert!(is_vscode_heartbeat(&ack), "ack (captured)");
        assert!(
            is_vscode_heartbeat(&[keepalive.clone(), ack].concat()),
            "two heartbeats in one chunk"
        );
    }

    #[test]
    fn test_vscode_input_stays_input() {
        let keystroke = servermsg(2, b"\x02i\xf1e``\x8e\x85k9MH\x0b\x00\x00\x00\xff\xff");
        assert!(
            !is_vscode_heartbeat(&keystroke),
            "terminal keystroke (captured)"
        );
        let keepalive = servermsg(2, b"B\xe1\x00\x00\x00\x00\xff\xff");
        assert!(
            !is_vscode_heartbeat(&[keepalive.clone(), keystroke].concat()),
            "keystroke behind a keepalive"
        );
        assert!(
            !is_vscode_heartbeat(&keepalive[..keepalive.len() - 1]),
            "message split across chunks"
        );
        assert!(!is_vscode_heartbeat(b""), "empty");
        assert!(!is_vscode_heartbeat(b"ls -la\r"), "typed text");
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
