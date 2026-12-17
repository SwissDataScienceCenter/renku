use crate::activity::REFRESH_WINDOW;
use crate::data_services::Client;
use crate::proxy_server::TargetHandler;
use color_eyre::eyre::Result;
use russh::{ChannelMsg, client, server};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::sync::Notify;
#[cfg(test)]
use tokio::sync::futures::Notified;
use tokio_util::sync::CancellationToken;

#[derive(Debug)]
pub struct ActivityTimer {
    /// Signalled on every client input; the timer decides when to report it.
    activity_notify: Arc<Notify>,
    /// Cancelled when the SSH connection closes, which stops the timer.
    connection: CancellationToken,
    timer_started: AtomicBool,
}

struct ClientAlerts {
    handle: server::Handle,
    upstream: Arc<client::Handle<TargetHandler>>,
}

impl ClientAlerts {
    /// Runs `command` in the session and waits for it to finish.
    async fn exec(&self, command: String) -> Result<Option<u32>> {
        let mut channel = self.upstream.channel_open_session().await?;
        channel.exec(true, command).await?;
        let mut status = None;
        while let Some(msg) = channel.wait().await {
            if let ChannelMsg::ExitStatus { exit_status } = msg {
                status = Some(exit_status);
            }
        }
        Ok(status)
    }
}

// not the old `.renku-idle-warned`: a folder left there by an earlier proxy could not be locked
const WARNED_LOCK: &str = "/tmp/.renku-idle-warning";

/// Like `wall`: writes `text` to every pty in the session. VS Code terminals are ptys inside the
/// session that never cross the proxy, and ssh shells get one from the session's sshd.
/// Every connection to the session has its own timer and they all warn at the same deadline, so
/// they take turns on a `flock` and only the first, which finds no recent stamp, writes. A stamp
/// lives `REFRESH_WINDOW`: far longer than the seconds between timers warning for one deadline,
/// and shorter than the gap to the next warning, at least `REFRESH_WINDOW * 2` for any idle
/// threshold the timer supports (see `MIN_RELIABLE_IDLE_THRESHOLD`).
/// Without tmux, or with no tmux server, nothing is skipped and every pty gets the text.
/// shortcut: only sees tmux on its default socket, add `screen` etc. if users hit doubles.
fn pty_warning_command(text: &str) -> String {
    let quoted_text = format!("'{}'", text.replace('\'', r"'\''"));
    let stamp_max_age_seconds = REFRESH_WINDOW.as_secs();
    format!(
        r#"
        # a write blocked on a terminal would otherwise hold the exec channel open
        exec >/dev/null 2>&1
        lock={WARNED_LOCK}

        # true if another connection warned for this deadline. If the file cannot be opened or
        # read, warn anyway; without flock, or if it times out, check the stamp unlocked
        # fd 9 lives only in this subshell, so the lock is gone before any terminal is written
        already_warned() (
            exec 9>>"$lock" || exit 1
            flock -w 5 9
            now=$(date +%s)
            [ "$(cat "$lock")" -gt "$((now - {stamp_max_age_seconds}))" ] && exit 0
            echo "$now" > "$lock"
            exit 1
        )
        already_warned && exit 0

        # the pane inside a tmux client gets the text, so skip the terminal it draws on
        skip=" $(tmux list-clients -F '#{{client_tty}}' | tr '\n' ' ')"
        for t in /dev/pts/[0-9]*; do
            case "$skip" in *" $t "*) continue ;; esac
            # backgrounded so a terminal that does not read cannot block the others
            [ -w "$t" ] && printf '%s' {quoted_text} > "$t" &
        done
        "#
    )
}

impl crate::timer::SessionAlerts for ClientAlerts {
    async fn warn(&self, text: &str) {
        let command = pty_warning_command(text);
        match tokio::time::timeout(std::time::Duration::from_secs(10), self.exec(command)).await {
            Ok(Ok(status)) => log::debug!("Idle warning written to the session ptys: {status:?}"),
            Ok(Err(err)) => log::warn!("Could not write the idle warning: {err:#}"),
            Err(_) => log::warn!("Writing the idle warning timed out"),
        }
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
            activity_notify: Arc::new(Notify::new()),
            connection: CancellationToken::new(),
            timer_started: AtomicBool::new(false),
        }
    }

    pub(crate) fn shutdown(&self) {
        self.connection.cancel();
    }

    pub(crate) fn is_started(&self) -> bool {
        self.timer_started.load(Ordering::Relaxed)
    }

    pub(crate) fn touch(&self) {
        self.activity_notify.notify_one();
    }

    /// A tunnel-only connection (`ssh -N -L`) never opens a session channel, so a timer started
    /// from `channel_open_session` would miss keepalive, warning and close.
    pub fn start_timer(
        self: &Arc<Self>,
        session: &mut server::Session,
        target_host: String,
        client: Arc<Client>,
        upstream: Arc<client::Handle<TargetHandler>>,
    ) {
        if self.timer_started.swap(true, Ordering::Relaxed) {
            return;
        }
        tokio::spawn(crate::timer::run_timer(
            client,
            target_host,
            Arc::clone(&self.activity_notify),
            self.connection.clone(),
            Arc::new(ClientAlerts {
                handle: session.handle(),
                upstream,
            }),
        ));
    }

    #[cfg(test)]
    pub(crate) fn is_alive(&self) -> bool {
        !self.connection.is_cancelled()
    }

    #[cfg(test)]
    pub(crate) fn notified(&self) -> Notified<'_> {
        self.activity_notify.notified()
    }
}

#[test]
fn test_pty_warning_command_skips_tmux_clients_and_quotes() {
    let dir = std::env::temp_dir().join(format!("pty-warning-{}", std::process::id()));
    let pts = dir.join("pts");
    std::fs::create_dir_all(&pts).unwrap();
    for name in ["0", "1", "ptmx"] {
        std::fs::write(pts.join(name), "").unwrap();
    }
    let pts = pts.to_str().unwrap();
    // a fake tmux whose only client draws on pts/0
    let tmux = dir.join("tmux");
    std::fs::write(&tmux, format!("#!/bin/sh\necho {pts}/0\n")).unwrap();
    std::process::Command::new("chmod")
        .arg("+x")
        .arg(&tmux)
        .status()
        .unwrap();

    let text = "it's \"$(touch pwned)\"\r\n";
    let lock = dir.join("warned");
    let command = pty_warning_command(text)
        .replace("/dev/pts", pts)
        .replace(WARNED_LOCK, lock.to_str().unwrap());
    let path = format!("{}:{}", dir.display(), std::env::var("PATH").unwrap());
    let status = std::process::Command::new("sh")
        .args(["-c", &format!("{command}\nwait")])
        .current_dir(&dir)
        .env("PATH", path)
        .status()
        .unwrap();
    assert!(status.success());

    let read = |name: &str| std::fs::read_to_string(format!("{pts}/{name}")).unwrap();
    assert_eq!(read("0"), "", "the tmux client terminal is skipped");
    assert_eq!(read("1"), text, "the pane gets the text verbatim");
    assert_eq!(read("ptmx"), "");
    assert!(!dir.join("pwned").exists(), "the text is not run");
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn test_pty_warning_command_does_not_wait_for_a_blocked_terminal() {
    let dir = std::env::temp_dir().join(format!("pty-blocked-{}", std::process::id()));
    let pts = dir.join("pts");
    std::fs::create_dir_all(&pts).unwrap();
    // a fifo with no reader blocks the write, like a terminal paused with Ctrl+S
    let fifo = pts.join("0");
    assert!(
        std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap()
            .success()
    );
    let lock = dir.join("warned");
    let command = pty_warning_command("hi")
        .replace("/dev/pts", pts.to_str().unwrap())
        .replace(WARNED_LOCK, lock.to_str().unwrap());
    // piped stdout: output() returns only once every holder of the pipe has closed it, as the
    // exec channel does
    let child = std::process::Command::new("sh")
        .args(["-c", &command])
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || tx.send(child.wait_with_output()).unwrap());
    let done = rx.recv_timeout(std::time::Duration::from_secs(5));
    // reading the fifo lets the blocked write finish
    assert_eq!(std::fs::read_to_string(&fifo).unwrap(), "hi");
    assert!(done.is_ok(), "the command waited for the blocked terminal");
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn test_pty_warning_command_warns_once_for_many_connections() {
    let dir = std::env::temp_dir().join(format!("pty-once-{}", std::process::id()));
    let pts = dir.join("pts");
    std::fs::create_dir_all(&pts).unwrap();
    std::fs::write(pts.join("0"), "").unwrap();
    let lock = dir.join("warned");
    let command = pty_warning_command("hi")
        .replace("/dev/pts", pts.to_str().unwrap())
        .replace(WARNED_LOCK, lock.to_str().unwrap());
    let run = || {
        let status = std::process::Command::new("sh")
            .args(["-c", &format!("{command}\nwait")])
            .status()
            .unwrap();
        assert!(status.success());
    };
    // reads what the last run wrote and clears it, so a skipped run reads empty
    let take = || {
        let written = std::fs::read_to_string(pts.join("0")).unwrap();
        std::fs::write(pts.join("0"), "").unwrap();
        written
    };

    run();
    assert_eq!(take(), "hi", "the first connection warns");
    run();
    assert_eq!(take(), "", "a second connection does not warn again");

    std::fs::write(&lock, "0\n").unwrap();
    run();
    assert_eq!(
        take(),
        "hi",
        "a stamp from an earlier warning does not block the next"
    );

    std::fs::write(&lock, "garbage\n").unwrap();
    run();
    assert_eq!(take(), "hi", "an unreadable stamp does not silence the warning");

    // a folder cannot be opened for writing, so it cannot be locked
    std::fs::remove_file(&lock).unwrap();
    std::fs::create_dir(&lock).unwrap();
    run();
    assert_eq!(
        take(),
        "hi",
        "a lock that cannot be opened does not silence the warning"
    );
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn test_pty_warning_command_warns_without_tmux() {
    let dir = std::env::temp_dir().join(format!("pty-no-tmux-{}", std::process::id()));
    let pts = dir.join("pts");
    std::fs::create_dir_all(&pts).unwrap();
    std::fs::write(pts.join("0"), "").unwrap();
    // a tmux that fails like a missing one, ahead of any real tmux on PATH
    let tmux = dir.join("tmux");
    std::fs::write(&tmux, "#!/bin/sh\necho 'tmux: not found' >&2\nexit 127\n").unwrap();
    std::process::Command::new("chmod")
        .arg("+x")
        .arg(&tmux)
        .status()
        .unwrap();
    let command = pty_warning_command("hi")
        .replace("/dev/pts", pts.to_str().unwrap())
        .replace(WARNED_LOCK, dir.join("warned").to_str().unwrap());
    let path = format!("{}:{}", dir.display(), std::env::var("PATH").unwrap());
    let status = std::process::Command::new("sh")
        .args(["-c", &format!("{command}\nwait")])
        .env("PATH", path)
        .status()
        .unwrap();
    assert!(status.success());
    assert_eq!(std::fs::read_to_string(pts.join("0")).unwrap(), "hi");
    std::fs::remove_dir_all(&dir).unwrap();
}
