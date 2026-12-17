use crate::activity::{InputTimes, REFRESH_WINDOW, RefreshResult};
use crate::data_services::{SessionClient, SessionError, SessionStatus};
use std::future::Future;
use std::ops::ControlFlow;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Notify;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

pub(crate) const DISCONNECT_REASON: &str = "Session paused due to inactivity";
const CLOSE_LEAD: Duration = Duration::from_secs(5);
const COMPARISON_SLACK: Duration = Duration::from_secs(5);
const RETRY_DELAY: Duration = Duration::from_secs(30);
const WARN_LEAD: Duration = Duration::from_mins(10);
/// The shortest idle threshold the timer handles reliably. After a successful report the alarms
/// are cleared and the next deadline read is up to one window away, while the reported input
/// can itself be up to one window old. Below this the warning can come late, and below roughly
/// `REFRESH_WINDOW * 2` the session may hibernate before the proxy warns or closes.
const MIN_RELIABLE_IDLE_THRESHOLD: Duration =
    WARN_LEAD.saturating_add(REFRESH_WINDOW.saturating_mul(2));

pub(crate) trait SessionAlerts: Send + Sync {
    fn warn(&self, text: &str) -> impl Future<Output = ()> + Send;
    fn disconnect(&self, reason: &str) -> impl Future<Output = ()> + Send;
}

/// When to warn and when to close for a session that hibernates at `hibernates_at`. Either may
/// already be in the past, in which case it fires at once.
fn alarms(hibernates_at: Instant) -> (Option<Instant>, Option<Instant>) {
    let before = |lead| hibernates_at.checked_sub(lead).unwrap_or_else(Instant::now);
    (Some(before(WARN_LEAD)), Some(before(CLOSE_LEAD)))
}

/// How long until `at`, or zero if it has passed. For logging: an `Instant` is meaningless on its own.
fn until(at: Instant) -> Duration {
    at.saturating_duration_since(Instant::now())
}

/// How long ago `at` was, or zero if it is in the future.
fn since(at: Instant) -> Duration {
    Instant::now().saturating_duration_since(at)
}

/// Logs a warning if the session's idle threshold in Renku is too short for the timer to warn
/// and close reliably. The threshold is not reported directly, so it is derived from the
/// deadline and the last interaction it was computed from.
fn log_if_too_short_idle_threshold(
    session: &str,
    hibernates_at: Option<Instant>,
    last_interaction: Option<Instant>,
) {
    let (Some(hibernates_at), Some(last_interaction)) = (hibernates_at, last_interaction) else {
        return;
    };
    let Some(threshold) = hibernates_at.checked_duration_since(last_interaction) else {
        return;
    };
    if threshold >= MIN_RELIABLE_IDLE_THRESHOLD {
        log::debug!("Session {session} has an idle threshold of about {threshold:?}");
        return;
    }
    log::warn!(
        "Session {session} has an idle threshold of about {threshold:?}, below \
         {MIN_RELIABLE_IDLE_THRESHOLD:?}: the inactivity warning may come late or not at all, \
         and the session may hibernate before the proxy closes it"
    );
}

/// The status of the session coming from the API.
#[derive(Debug)]
enum Status {
    /// is_active == false or SessionGone: stop the timer
    SessionGone,
    /// request or parsing failed
    Unknown,
    /// The session runs. `hibernates_at` is None when it is not idle.
    Running {
        will_hibernate_at: Option<Instant>,
        last_interaction: Option<Instant>,
    },
}

async fn check_api<C: SessionClient>(client: &C, session: &str) -> Status {
    match client.session_status(session).await {
        Ok(SessionStatus {
            is_active: false, ..
        }) => {
            log::info!("Session {session} is no longer active; stopping the timer");
            Status::SessionGone
        }
        Ok(SessionStatus {
            is_active: true,
            will_hibernate_at,
            last_interaction,
        }) => {
            log::debug!(
                "Session {session} status: hibernates in {:?}, last interaction {:?} ago",
                will_hibernate_at.map(until),
                last_interaction.map(since),
            );
            Status::Running {
                will_hibernate_at,
                last_interaction,
            }
        }
        Err(SessionError::SessionGone) => {
            log::info!("Session {session} is gone; stopping the timer");
            Status::SessionGone
        }
        Err(SessionError::Failed(err)) => {
            log::warn!("Could not read the session status for {session}: {err:#}");
            Status::Unknown
        }
    }
}

/// Runs the timer until the connection closes, the session goes away or the proxy disconnects
/// the client. Cancelling `connection` drops the timer even while it waits on the API, so a
/// closed connection never gets a warning or a disconnect afterwards.
pub(crate) async fn run_timer<C: SessionClient, A: SessionAlerts>(
    client: Arc<C>,
    session: String,
    notify: Arc<Notify>,
    connection: CancellationToken,
    alerts: Arc<A>,
) {
    log::info!("Starting the inactivity timer for session {session}");
    tokio::select! {
        biased;
        () = connection.cancelled() => {
            log::debug!("The SSH connection to session {session} closed; stopping the timer");
        },
        () = timer_loop(client, &session, notify, alerts) => {
            log::debug!("The inactivity timer for session {session} stopped");
        },
    }
}

/// Renku decides idleness from the last interaction it is told about, and the proxy can only
/// report "now". Keystrokes are reported on the leading edge (the first one after a quiet window)
/// and on the trailing edge (at every tick or alarm, if there was input since the last report),
/// so Renku's copy is at most one window ahead of the user and never behind them.
async fn timer_loop<C: SessionClient, A: SessionAlerts>(
    client: Arc<C>,
    session: &str,
    notify: Arc<Notify>,
    alerts: Arc<A>,
) {
    let mut tick = tokio::time::interval(REFRESH_WINDOW);
    // After a slow API call, tick once and carry on instead of catching up in a burst.
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut warn_at: Option<Instant> = None;
    let mut close_at: Option<Instant> = None;
    let mut input_times = InputTimes::default();
    let mut check_short_idle_threshold = false;
    loop {
        let warn_alarm = async {
            match warn_at {
                Some(at) => tokio::time::sleep_until(at).await,
                None => std::future::pending().await, // never fires
            }
        };
        let close_alarm = async {
            match close_at {
                Some(at) => tokio::time::sleep_until(at).await,
                None => std::future::pending().await, // never fires
            }
        };
        // When handle refresh returns None it means do nothing.
        fn handle_refresh(
            warn_at: &mut Option<Instant>,
            close_at: &mut Option<Instant>,
            res: Option<RefreshResult>,
        ) -> Option<ControlFlow<()>> {
            match res {
                Some(RefreshResult::SessionGone) => Some(ControlFlow::Break(())),
                Some(RefreshResult::Ok) => {
                    *warn_at = None;
                    *close_at = None;
                    Some(ControlFlow::Continue(()))
                }
                Some(RefreshResult::Failed) | None => None,
            }
        }
        tokio::select! {
            biased;
            () = notify.notified() => {
                // user activity occurred: refresh the session with the API
                log::trace!("Input on session {session}");
                let now = Instant::now();
                input_times.new_input(now);
                // handle_refresh_result!(input_times.debounced_maybe_report_to_api(&*client, session, None).await);
                match handle_refresh(
                    &mut warn_at,
                    &mut close_at,
                    input_times.debounced_maybe_report_to_api(&*client, session, None).await,
                ) {
                    Some(ControlFlow::Break(())) => break,
                    Some(ControlFlow::Continue(())) => continue,
                    None => {}
                }
            },
            _ = tick.tick() => {
                // periodic sync with the data services API
                log::debug!("Periodic status check for session {session}");
                let (hibernates_at, last_interaction) = match check_api(&*client, session).await {
                    Status::SessionGone => return,
                    Status::Unknown => {
                        // deadline unknown: keep the alarms
                        log::debug!(
                            "Keeping the alarms for session {session}: warn in {:?}, close in {:?}",
                            warn_at.map(until),
                            close_at.map(until),
                        );
                        continue;
                    }
                    Status::Running { will_hibernate_at, last_interaction } => (will_hibernate_at, last_interaction),
                };
                if !check_short_idle_threshold {
                    log_if_too_short_idle_threshold(session, hibernates_at, last_interaction);
                    check_short_idle_threshold = true;
                }
                match handle_refresh(
                    &mut warn_at,
                    &mut close_at,
                    input_times.maybe_report_to_api(&*client, session, last_interaction).await,
                ) {
                    Some(ControlFlow::Break(())) => break,
                    Some(ControlFlow::Continue(())) => continue,
                    None => {}
                }
                match hibernates_at {
                    Some(hibernates_at) => {
                        log::info!(
                            "Session {session} is idle: {:?} until hibernation",
                            hibernates_at.saturating_duration_since(Instant::now()),
                        );
                        (warn_at, close_at) = alarms(hibernates_at);
                        log::debug!(
                            "Session {session} alarms set: warn in {:?}, close in {:?}",
                            warn_at.map(until),
                            close_at.map(until),
                        );
                    }
                    None => {
                        if warn_at.is_some() || close_at.is_some() {
                            log::debug!("Session {session} is no longer idle; alarms cleared");
                        }
                        warn_at = None;
                        close_at = None;
                    }
                }
            },
            () = close_alarm => {
                log::debug!("Close alarm fired for session {session}");
                let (hibernates_at, last_interaction) = match check_api(&*client, session).await {
                    Status::SessionGone => return,
                    Status::Unknown => {
                        // Just re-trigger the alarm and hope that in the next retry the API call succeeds.
                        log::warn!(
                            "Could not confirm the deadline for session {session} with API before closing; \
                             retrying in {RETRY_DELAY:?}"
                        );
                        close_at = Some(Instant::now() + RETRY_DELAY);
                        continue;
                    }
                    Status::Running { will_hibernate_at, last_interaction } => (will_hibernate_at, last_interaction),
                };
                match handle_refresh(
                    &mut warn_at,
                    &mut close_at,
                    input_times.maybe_report_to_api(&*client, session, last_interaction).await,
                ) {
                    Some(ControlFlow::Break(())) => break,
                    Some(ControlFlow::Continue(())) => continue,
                    None => {}
                }
                let Some(hibernates_at) = hibernates_at else {
                    log::debug!("Session {session} is no longer idle at the close alarm; alarms cleared");
                    warn_at = None;
                    close_at = None;
                    continue;
                };
                let now = Instant::now();
                if hibernates_at > now + CLOSE_LEAD + COMPARISON_SLACK {
                    let (new_warn, new_close) = alarms(hibernates_at);
                    close_at = new_close;
                    if hibernates_at > now + WARN_LEAD + COMPARISON_SLACK {
                        warn_at = new_warn;
                    }
                    log::debug!(
                        "Session {session} deadline moved to {:?} from now; close rescheduled in {:?}, warn in {:?}",
                        until(hibernates_at),
                        close_at.map(until),
                        warn_at.map(until),
                    );
                    continue;
                }
                if hibernates_at <= now {
                    log::warn!(
                        "Session {session} passed its hibernation deadline {:?} ago before the proxy closed it",
                        since(hibernates_at),
                    );
                }
                log::info!(
                    "Disconnecting the client of session {session}: it hibernates in {:?}",
                    until(hibernates_at),
                );
                alerts.disconnect(DISCONNECT_REASON).await;
                return;
            },
            () = warn_alarm => {
                log::debug!("Warn alarm fired for session {session}");
                let (hibernates_at, last_interaction) = match check_api(&*client, session).await {
                    Status::SessionGone => return,
                    Status::Unknown => {
                        // Just re-trigger the alarm and hope that in the next retry the API call succeeds.
                        log::info!(
                            "Could not confirm the deadline for session {session} with API before warning; \
                             retrying in {RETRY_DELAY:?}"
                        );
                        warn_at = Some(Instant::now() + RETRY_DELAY);
                        continue;
                    }
                    Status::Running { will_hibernate_at, last_interaction } => (will_hibernate_at, last_interaction),
                };
                match handle_refresh(
                    &mut warn_at,
                    &mut close_at,
                    input_times.maybe_report_to_api(&*client, session, last_interaction).await,
                ) {
                    Some(ControlFlow::Break(())) => break,
                    Some(ControlFlow::Continue(())) => continue,
                    None => {}
                }
                let Some(hibernates_at) = hibernates_at else {
                    log::debug!("Session {session} is no longer idle at the warn alarm; alarms cleared");
                    warn_at = None;
                    close_at = None;
                    continue;
                };
                if hibernates_at > Instant::now() + WARN_LEAD + COMPARISON_SLACK {
                    (warn_at, close_at) = alarms(hibernates_at);
                    log::debug!(
                        "Session {session} deadline moved to {:?} from now; warn rescheduled in {:?}, close in {:?}",
                        until(hibernates_at),
                        warn_at.map(until),
                        close_at.map(until),
                    );
                    continue;
                }
                log::info!(
                    "Warning the client of session {session}: it hibernates in {:?}",
                    until(hibernates_at),
                );
                alerts.warn(&warning_line(until(hibernates_at))).await;
                warn_at = None;
            },
        }
    }
}

fn warning_line(remaining: Duration) -> String {
    let minutes = remaining.as_secs().div_ceil(60).max(1);
    let unit = if minutes == 1 { "minute" } else { "minutes" };
    format!(
        "***************************\r\n\
        ***** Message from Renku:\r\n\
        ***** Your session is inactive and will be paused in {minutes} {unit}.\r\n\
        ***** Any input or activity in the shell will keep it active.\r\n\
        ***** You can press Ctrl+L to redraw the screen and clear this message.\r\n\
        ***************************\r\n"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::data_services::SessionResult;
    use color_eyre::eyre::eyre;
    use std::collections::VecDeque;
    use std::sync::Mutex;
    use tokio::task::JoinHandle;

    const SEC: Duration = Duration::from_secs(1);
    const MIN: Duration = Duration::from_secs(60);

    #[derive(Clone, Copy)]
    enum Scripted {
        Ok,
        Deadline(Option<Duration>),
        NotAlive,
        Gone,
        Failed,
    }

    /// Renku as one session sees it: it hibernates `idle_timeout` after the last interaction.
    struct Renku {
        idle_timeout: Duration,
        last_interaction: Instant,
    }

    /// Answers reads from the script first, then from the Renku model if one is set, and
    /// otherwise with a deadline 20 minutes out.
    #[derive(Default)]
    struct FakeClient {
        /// When each touch was sent.
        touches: Mutex<Vec<Instant>>,
        /// When each read started.
        reads: Mutex<Vec<Instant>>,
        touch_script: Mutex<VecDeque<Scripted>>,
        read_script: Mutex<VecDeque<Scripted>>,
        /// How long each read takes, in order; reads past the end are instant.
        read_delays: Mutex<VecDeque<Duration>>,
        read_gate: Mutex<Option<Arc<Notify>>>,
        renku: Mutex<Option<Renku>>,
    }

    impl FakeClient {
        fn script_read(&self, remaining: Option<Duration>) {
            self.script(Scripted::Deadline(remaining));
        }

        fn script(&self, read: Scripted) {
            self.read_script.lock().unwrap().push_back(read);
        }

        fn script_touch(&self, touch: Scripted) {
            self.touch_script.lock().unwrap().push_back(touch);
        }

        fn delay_reads(&self, delays: &[Duration]) {
            self.read_delays.lock().unwrap().extend(delays);
        }

        /// Holds every read until the returned gate is notified once per read.
        fn gate_reads(&self) -> Arc<Notify> {
            let gate = Arc::new(Notify::new());
            *self.read_gate.lock().unwrap() = Some(gate.clone());
            gate
        }

        /// Model Renku with `idle_timeout`, `remaining` of which is left right now.
        fn renku(&self, idle_timeout: Duration, remaining: Duration) {
            *self.renku.lock().unwrap() = Some(Renku {
                idle_timeout,
                last_interaction: Instant::now() - (idle_timeout - remaining),
            });
        }

        /// Another connection, or the Renku UI, interacts with the session.
        fn touch_elsewhere(&self) {
            self.renku
                .lock()
                .unwrap()
                .as_mut()
                .expect("touch_elsewhere needs a Renku model")
                .last_interaction = Instant::now();
        }
    }

    #[expect(
        clippy::manual_async_fn,
        reason = "`async fn` in a trait cannot state the `Send` bound `tokio::spawn` needs"
    )]
    impl SessionClient for FakeClient {
        fn touch_session(&self, _session: &str) -> impl Future<Output = SessionResult<()>> + Send {
            async move {
                let now = Instant::now();
                self.touches.lock().unwrap().push(now);
                let scripted = self.touch_script.lock().unwrap().pop_front();
                match scripted.unwrap_or(Scripted::Ok) {
                    Scripted::Ok => {
                        // Like data-services: the proxy may only set "now".
                        if let Some(renku) = self.renku.lock().unwrap().as_mut() {
                            renku.last_interaction = now;
                        }
                        Ok(())
                    }
                    Scripted::NotAlive | Scripted::Gone => Err(SessionError::SessionGone),
                    Scripted::Failed => Err(SessionError::Failed(eyre!("touch failed"))),
                    Scripted::Deadline(_) => unreachable!("deadlines are read scripts"),
                }
            }
        }

        fn session_status(
            &self,
            _session: &str,
        ) -> impl Future<Output = SessionResult<SessionStatus>> + Send {
            async move {
                self.reads.lock().unwrap().push(Instant::now());
                let gate = self.read_gate.lock().unwrap().clone();
                if let Some(gate) = gate {
                    gate.notified().await;
                }
                let delay = self.read_delays.lock().unwrap().pop_front();
                if let Some(delay) = delay {
                    tokio::time::sleep(delay).await;
                }
                let scripted = self.read_script.lock().unwrap().pop_front();
                if scripted.is_none()
                    && let Some(renku) = self.renku.lock().unwrap().as_ref()
                {
                    return Ok(SessionStatus {
                        will_hibernate_at: Some(renku.last_interaction + renku.idle_timeout),
                        is_active: true,
                        last_interaction: Some(renku.last_interaction),
                    });
                }
                // Scripts say how much time is left; like the real client, convert to an
                // `Instant` when the answer arrives.
                let now = Instant::now();
                match scripted.unwrap_or(Scripted::Ok) {
                    Scripted::Ok => Ok(SessionStatus {
                        will_hibernate_at: Some(now + 20 * MIN),
                        is_active: true,
                        last_interaction: None,
                    }),
                    Scripted::Deadline(remaining) => Ok(SessionStatus {
                        will_hibernate_at: remaining.map(|left| now + left),
                        is_active: true,
                        last_interaction: None,
                    }),
                    Scripted::NotAlive => Ok(SessionStatus {
                        will_hibernate_at: Some(now),
                        is_active: false,
                        last_interaction: None,
                    }),
                    Scripted::Gone => Err(SessionError::SessionGone),
                    Scripted::Failed => Err(SessionError::Failed(eyre!("read failed"))),
                }
            }
        }
    }

    #[derive(Default)]
    struct FakeAlerts {
        warns: Mutex<Vec<(Instant, String)>>,
        disconnects: Mutex<Vec<(Instant, String)>>,
        warn_delay: Mutex<Duration>,
    }

    #[expect(
        clippy::manual_async_fn,
        reason = "`async fn` in a trait cannot state the `Send` bound the port requires"
    )]
    impl SessionAlerts for FakeAlerts {
        fn warn(&self, text: &str) -> impl Future<Output = ()> + Send {
            async move {
                let delay = *self.warn_delay.lock().unwrap();
                if !delay.is_zero() {
                    tokio::time::advance(delay).await;
                }
                self.warns
                    .lock()
                    .unwrap()
                    .push((Instant::now(), text.to_string()));
            }
        }

        fn disconnect(&self, reason: &str) -> impl Future<Output = ()> + Send {
            async move {
                self.disconnects
                    .lock()
                    .unwrap()
                    .push((Instant::now(), reason.to_string()));
            }
        }
    }

    /// A timer under test. All times it reports are measured from its start.
    struct Timer {
        start: Instant,
        fake: Arc<FakeClient>,
        notify: Arc<Notify>,
        connection: CancellationToken,
        alerts: Arc<FakeAlerts>,
        handle: JoinHandle<()>,
    }

    impl Timer {
        /// Spawns the timer; it first runs at the next `settle`, `wait` or `input`, so scripts
        /// set right after `start` apply from the first read on.
        fn start() -> Self {
            let fake = Arc::new(FakeClient::default());
            let notify = Arc::new(Notify::new());
            let connection = CancellationToken::new();
            let alerts = Arc::new(FakeAlerts::default());
            let handle = tokio::spawn(run_timer(
                fake.clone(),
                "s1".to_string(),
                notify.clone(),
                connection.clone(),
                alerts.clone(),
            ));
            Timer {
                start: Instant::now(),
                fake,
                notify,
                connection,
                alerts,
                handle,
            }
        }

        fn since_start(&self, at: &[Instant]) -> Vec<Duration> {
            at.iter().map(|at| *at - self.start).collect()
        }

        /// When each touch was sent.
        fn touches(&self) -> Vec<Duration> {
            self.since_start(&self.fake.touches.lock().unwrap())
        }

        /// Renku's last interaction, in the model.
        fn renku_last_interaction(&self) -> Duration {
            let renku = self.fake.renku.lock().unwrap();
            renku.as_ref().unwrap().last_interaction - self.start
        }

        fn reads(&self) -> usize {
            self.fake.reads.lock().unwrap().len()
        }

        fn warns(&self) -> Vec<Duration> {
            let warns = self.alerts.warns.lock().unwrap();
            self.since_start(&warns.iter().map(|(at, _)| *at).collect::<Vec<_>>())
        }

        fn disconnects(&self) -> Vec<Duration> {
            let disconnects = self.alerts.disconnects.lock().unwrap();
            assert!(
                disconnects
                    .iter()
                    .all(|(_, reason)| reason == DISCONNECT_REASON)
            );
            self.since_start(&disconnects.iter().map(|(at, _)| *at).collect::<Vec<_>>())
        }

        fn is_finished(&self) -> bool {
            self.handle.is_finished()
        }

        /// Lets the timer run until it waits on something, without moving the clock.
        async fn settle(&self) {
            for _ in 0..10 {
                tokio::task::yield_now().await;
            }
        }

        /// A keystroke from the user.
        async fn input(&self) {
            self.notify.notify_one();
            self.settle().await;
        }

        /// Moves the clock a second at a time, letting the timer run at every step.
        async fn wait(&self, duration: Duration) {
            self.settle().await;
            let mut left = duration;
            while left > Duration::ZERO {
                let step = left.min(SEC);
                tokio::time::advance(step).await;
                self.settle().await;
                left -= step;
            }
        }

        /// Moves the clock to `at` after the start.
        async fn wait_until(&self, at: Duration) {
            let now = Instant::now() - self.start;
            assert!(now <= at, "already at {now:?}, cannot go back to {at:?}");
            self.wait(at - now).await;
        }
    }

    // --- Connection lifecycle -------------------------------------------------------------

    #[tokio::test(start_paused = true)]
    async fn test_cancel_stops_the_timer_while_it_waits() {
        let timer = Timer::start();
        timer.settle().await;
        assert_eq!(timer.reads(), 1, "only the read at connection start");
        assert!(!timer.is_finished());

        timer.connection.cancel();
        timer.settle().await;
        assert!(timer.is_finished());
    }

    #[tokio::test(start_paused = true)]
    async fn test_cancel_wins_over_ready_branches() {
        let timer = Timer::start();
        // The first tick is due at once and the input is pending, but the connection is gone.
        timer.notify.notify_one();
        timer.connection.cancel();
        timer.settle().await;
        assert!(timer.is_finished());
        assert_eq!(timer.reads(), 0);
        assert!(timer.touches().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn test_cancel_during_a_slow_read_sends_nothing() {
        let timer = Timer::start();
        timer.fake.script_read(Some(Duration::ZERO)); // tick: both alarms due at once
        timer.fake.script_read(Some(Duration::ZERO)); // close re-read: would disconnect
        let gate = timer.fake.gate_reads();
        gate.notify_one(); // let the tick read through
        timer.settle().await;
        assert_eq!(timer.reads(), 2, "the close re-read is in flight");
        assert!(!timer.is_finished());

        timer.connection.cancel();
        timer.settle().await;
        assert!(timer.is_finished(), "cancel does not wait for the read");
        gate.notify_one();
        timer.wait(MIN).await;
        assert!(timer.warns().is_empty());
        assert!(timer.disconnects().is_empty());
    }

    // --- Refreshing Renku -----------------------------------------------------------------

    #[tokio::test(start_paused = true)]
    async fn test_first_input_refreshes_at_once() {
        let timer = Timer::start();
        timer.wait(30 * SEC).await;
        assert!(timer.touches().is_empty(), "no input, no refresh");
        timer.input().await;
        assert_eq!(timer.touches(), vec![30 * SEC]);
    }

    #[tokio::test(start_paused = true)]
    async fn test_input_after_a_quiet_window_refreshes_at_once() {
        // Start off the tick grid so the tick at 5:00 has nothing to report.
        let timer = Timer::start();
        timer.wait_until(MIN).await;
        timer.input().await;
        timer.wait(REFRESH_WINDOW - SEC).await;
        timer.input().await;
        assert_eq!(timer.touches(), vec![MIN], "still inside the window");

        timer.wait(SEC).await;
        timer.input().await;
        assert_eq!(timer.touches(), vec![MIN, MIN + REFRESH_WINDOW]);
    }

    #[tokio::test(start_paused = true)]
    async fn test_input_inside_a_window_is_reported_at_the_next_tick() {
        let timer = Timer::start();
        for _ in 0..10 {
            timer.wait(30 * SEC).await;
            timer.input().await;
        }
        // The first input at once; the tick at 5:00 reports the ones after it.
        assert_eq!(timer.touches(), vec![30 * SEC, 5 * MIN]);
        assert_eq!(
            timer.reads(),
            2,
            "the read at connection start and one at the window boundary"
        );

        for _ in 0..10 {
            timer.wait(30 * SEC).await;
            timer.input().await;
        }
        assert_eq!(timer.touches().len(), 3, "one report per window");
    }

    #[tokio::test(start_paused = true)]
    async fn test_typing_for_an_hour_refreshes_once_per_window() {
        // Regression: an earlier version refreshed only once while the user kept typing.
        let timer = Timer::start();
        timer.fake.renku(60 * MIN, 60 * MIN);
        for _ in 0..3600 {
            timer.input().await;
            timer.wait(SEC).await;
        }
        let expected: Vec<_> = (0..=12).map(|i| i * REFRESH_WINDOW).collect();
        assert_eq!(timer.touches(), expected);
        assert!(timer.warns().is_empty());
        assert!(timer.disconnects().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn test_a_burst_of_input_refreshes_once() {
        let timer = Timer::start();
        timer.settle().await;
        for _ in 0..1000 {
            timer.notify.notify_one();
            tokio::task::yield_now().await;
        }
        timer.settle().await;
        assert_eq!(
            timer.touches().len(),
            1,
            "a paste or an upload is one refresh"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn test_output_only_never_touches() {
        let timer = Timer::start();
        timer.wait(REFRESH_WINDOW).await;
        assert!(timer.touches().is_empty(), "output never touches");
        assert_eq!(
            timer.reads(),
            2,
            "the read at connection start and one at the window boundary"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn test_refresh_of_a_gone_session_stops_the_timer() {
        let timer = Timer::start();
        timer.fake.script_touch(Scripted::Gone);
        timer.input().await;
        assert_eq!(timer.touches().len(), 1);
        assert!(timer.is_finished());
    }

    #[tokio::test(start_paused = true)]
    async fn test_failed_refresh_is_retried_at_the_next_tick() {
        let timer = Timer::start();
        timer.fake.script_touch(Scripted::Failed);

        timer.wait(30 * SEC).await;
        timer.input().await;
        assert_eq!(timer.touches().len(), 1);

        timer.wait(30 * SEC).await;
        timer.input().await;
        assert_eq!(timer.touches().len(), 1, "no retry on the next keystroke");

        timer.wait_until(REFRESH_WINDOW).await;
        assert_eq!(
            timer.touches(),
            vec![30 * SEC, REFRESH_WINDOW],
            "the tick retries"
        );
        assert!(!timer.is_finished());
    }

    #[tokio::test(start_paused = true)]
    async fn test_input_older_than_15_min_is_dropped() {
        let timer = Timer::start();
        timer.fake.script_touch(Scripted::Failed); // the report at the input
        for _ in 0..4 {
            timer.fake.script(Scripted::Failed); // the reads at 0:00, 5:00, 10:00 and 15:00
        }
        timer.wait_until(MIN).await;
        timer.input().await;
        assert_eq!(timer.touches(), vec![MIN]);

        timer.wait_until(20 * MIN).await; // the API answers again, 19 min after the input
        assert_eq!(
            timer.touches(),
            vec![MIN],
            "the stale input is not sent as now"
        );
        assert_eq!(timer.reads(), 5);
    }

    #[tokio::test(start_paused = true)]
    async fn test_deadline_follows_the_last_report() {
        let timer = Timer::start();
        timer.fake.renku(30 * MIN, 30 * MIN);
        timer.input().await; // reported at once
        timer.wait_until(4 * MIN).await;
        timer.input().await; // reported by the tick at 5:00, as "now"
        assert_eq!(timer.touches(), vec![Duration::ZERO]);

        timer.wait_until(5 * MIN).await;
        assert_eq!(timer.touches(), vec![Duration::ZERO, 5 * MIN]);

        timer.wait_until(36 * MIN).await;
        assert_eq!(
            timer.warns().first(),
            Some(&(25 * MIN)),
            "warned 10 min before 30 min after the last report"
        );
        assert_eq!(timer.disconnects(), vec![35 * MIN - CLOSE_LEAD]);
    }

    #[tokio::test(start_paused = true)]
    async fn test_short_timeout_does_not_warn_while_typing() {
        // Regression: Renku used to hear of the first keystroke of a window only, so with a
        // timeout under WARN_LEAD + REFRESH_WINDOW a tick could find less than WARN_LEAD left
        // while the user was typing.
        let timer = Timer::start();
        timer.fake.renku(12 * MIN, 12 * MIN);
        for _ in 0..(30 * 60) {
            timer.input().await;
            timer.wait(SEC).await;
        }
        assert!(timer.warns().is_empty(), "{:?}", timer.warns());
        assert!(timer.disconnects().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn test_never_moves_the_interaction_backwards() {
        let timer = Timer::start();
        timer.fake.renku(60 * MIN, 60 * MIN);
        timer.wait_until(MIN).await;
        timer.input().await; // reported at once
        timer.wait_until(2 * MIN).await;
        timer.input().await; // waits for the tick
        timer.wait_until(3 * MIN).await;
        timer.fake.touch_elsewhere(); // the Renku UI, later than 2:00

        timer.wait_until(6 * MIN).await;
        assert_eq!(
            timer.touches(),
            vec![MIN],
            "2:00 is older than what Renku has"
        );
        assert_eq!(timer.renku_last_interaction(), 3 * MIN);

        timer.wait_until(11 * MIN).await;
        assert_eq!(timer.touches(), vec![MIN], "and is not retried later");
    }

    // --- Alarm clearing on input ----------------------------------------------------------

    #[tokio::test(start_paused = true)]
    async fn test_input_cancels_the_warning_and_the_close() {
        let timer = Timer::start();
        timer.fake.script_read(Some(2 * MIN));
        timer.fake.script_read(Some(2 * MIN));

        timer.settle().await;
        assert_eq!(
            timer.warns(),
            vec![Duration::ZERO],
            "the warning fires at once"
        );

        timer.wait(MIN).await;
        timer.input().await;
        assert_eq!(timer.touches().len(), 1, "input touches the session");

        timer.wait(3 * MIN).await;
        assert!(timer.disconnects().is_empty(), "input cancels the close");
        assert_eq!(timer.warns().len(), 1, "and the warning does not repeat");
        assert_eq!(timer.reads(), 2, "no read until the next window");
        assert!(!timer.is_finished());
    }

    #[tokio::test(start_paused = true)]
    async fn test_input_inside_the_window_is_reported_at_the_close() {
        // Renku's deadline only moves on a report, so input inside the window leaves the alarms
        // in place; when the close fires, it reports the input instead of disconnecting.
        let timer = Timer::start();
        timer.fake.renku(7 * MIN, 7 * MIN);
        timer.wait_until(MIN).await;
        timer.input().await; // reported at 1:00, deadline 8:00
        timer.wait_until(5 * MIN).await; // tick: 3 min left, warns, close at 7:55
        assert_eq!(timer.warns().last(), Some(&(5 * MIN)));

        timer.wait_until(5 * MIN + 30 * SEC).await;
        timer.input().await; // 4:30 after the report: waits
        assert_eq!(timer.touches(), vec![MIN]);

        timer.wait_until(8 * MIN - CLOSE_LEAD - SEC).await;
        assert_eq!(timer.touches(), vec![MIN], "the alarms survived the input");
        timer.wait(SEC).await;
        assert_eq!(timer.touches(), vec![MIN, 8 * MIN - CLOSE_LEAD]);
        assert!(
            timer.disconnects().is_empty(),
            "the close reported the input instead"
        );

        timer.wait_until(16 * MIN).await;
        assert_eq!(
            timer.disconnects(),
            vec![15 * MIN - 2 * CLOSE_LEAD],
            "7 min after the report at the close"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn test_failed_refresh_keeps_the_alarms() {
        let timer = Timer::start();
        timer.fake.script_read(Some(12 * MIN)); // tick: warn at 2:00
        timer.fake.script_read(Some(WARN_LEAD)); // warning re-read
        timer.fake.script_touch(Scripted::Failed); // at the input
        timer.fake.script_touch(Scripted::Failed); // retried at the warning

        timer.wait_until(MIN).await;
        timer.input().await;
        assert_eq!(timer.touches().len(), 1);

        timer.wait_until(2 * MIN).await;
        assert_eq!(
            timer.touches().len(),
            2,
            "the warning retries the report first"
        );
        assert_eq!(timer.warns(), vec![2 * MIN]);
    }

    // --- Periodic tick --------------------------------------------------------------------

    #[tokio::test(start_paused = true)]
    async fn test_first_tick_reads_at_start() {
        let timer = Timer::start();
        timer.settle().await;
        assert_eq!(timer.reads(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn test_alarms_count_from_when_the_read_returned() {
        let timer = Timer::start();
        timer.fake.delay_reads(&[2 * SEC]);
        timer.fake.script_read(Some(12 * MIN)); // returns at 0:02: warn at 2:02
        timer.fake.script_read(Some(WARN_LEAD));

        timer.wait_until(2 * MIN + SEC).await;
        assert_eq!(timer.reads(), 1);
        timer.wait(SEC).await;
        assert_eq!(timer.reads(), 2, "the warning re-reads");
        assert_eq!(timer.warns(), vec![2 * MIN + 2 * SEC]);
    }

    #[tokio::test(start_paused = true)]
    async fn test_reads_at_the_warning_not_before() {
        let timer = Timer::start();
        timer.fake.script_read(Some(18 * MIN));
        timer.fake.script_read(Some(13 * MIN));
        timer.fake.script_read(Some(WARN_LEAD));

        timer.wait(8 * MIN - SEC).await;
        assert_eq!(
            timer.reads(),
            2,
            "only the start read and the read at the window boundary"
        );
        assert!(timer.warns().is_empty());

        timer.wait(SEC).await;
        assert_eq!(timer.reads(), 3, "the warning instant reads again");
        assert_eq!(timer.warns().len(), 1);
        assert!(timer.touches().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn test_tick_without_a_deadline_clears_the_alarms() {
        let timer = Timer::start();
        timer.fake.script_read(Some(16 * MIN)); // warn at 6:00, close at 15:55
        for _ in 0..4 {
            timer.fake.script_read(None);
        }
        timer.wait_until(20 * MIN).await;
        assert_eq!(timer.reads(), 5, "ticks only, no alarm fired");
        assert!(timer.warns().is_empty());
        assert!(timer.disconnects().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn test_no_deadline_never_warns_or_closes() {
        let timer = Timer::start();
        for _ in 0..4 {
            timer.fake.script_read(None);
        }
        for _ in 0..3 {
            timer.wait(REFRESH_WINDOW).await;
        }
        assert!(timer.warns().is_empty());
        assert!(timer.disconnects().is_empty());
        assert!(!timer.is_finished());
        assert_eq!(timer.reads(), 4, "the start read plus one per window");
    }

    #[tokio::test(start_paused = true)]
    async fn test_tick_stops_on_a_session_that_is_not_active() {
        for end in [Scripted::NotAlive, Scripted::Gone] {
            let timer = Timer::start();
            timer.fake.script_read(Some(20 * MIN));
            timer.fake.script(end);
            timer.wait(10 * MIN).await;
            assert_eq!(timer.reads(), 2);
            assert!(timer.is_finished(), "the tick stops the loop");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn test_failed_tick_is_retried_next_window() {
        let timer = Timer::start();
        timer.fake.script(Scripted::Failed);
        timer.settle().await;
        assert_eq!(timer.reads(), 1);
        assert!(!timer.is_finished(), "a failure does not stop the loop");

        timer.wait(REFRESH_WINDOW).await;
        assert_eq!(timer.reads(), 2, "the next window retries");
    }

    #[tokio::test(start_paused = true)]
    async fn test_failed_tick_keeps_the_alarms() {
        let timer = Timer::start();
        timer.fake.script_read(Some(16 * MIN)); // warn at 6:00
        timer.fake.script(Scripted::Failed); // tick at 5:00
        timer.fake.script_read(Some(WARN_LEAD)); // warning re-read

        timer.wait_until(6 * MIN - SEC).await;
        assert!(timer.warns().is_empty());
        timer.wait(SEC).await;
        assert_eq!(
            timer.warns(),
            vec![6 * MIN],
            "the alarm survived the failed tick"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn test_little_time_left_warns_at_once() {
        let timer = Timer::start();
        timer.fake.script_read(Some(2 * MIN));
        timer.fake.script_read(Some(2 * MIN));
        timer.settle().await;
        assert_eq!(timer.warns(), vec![Duration::ZERO]);
        assert!(timer.disconnects().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn test_warns_ten_minutes_before_and_closes_at_the_deadline() {
        let timer = Timer::start();
        timer.fake.renku(20 * MIN, 20 * MIN);

        timer.wait_until(10 * MIN - SEC).await;
        assert!(timer.warns().is_empty(), "no warning before T-10");

        timer.wait(SEC).await;
        assert_eq!(timer.warns(), vec![10 * MIN], "the warning fires at T-10");
        let text = timer.alerts.warns.lock().unwrap()[0].1.clone();
        assert!(text.contains("paused in 10 minutes"), "{text}");

        timer.wait_until(20 * MIN - CLOSE_LEAD - SEC).await;
        // Accepted: every tick in the final stretch repeats the warning.
        assert_eq!(timer.warns(), vec![10 * MIN, 15 * MIN]);
        assert!(timer.disconnects().is_empty());

        timer.wait(SEC).await;
        assert_eq!(timer.disconnects(), vec![20 * MIN - CLOSE_LEAD]);
        assert!(timer.is_finished(), "the loop ends after the close");
    }

    #[tokio::test(start_paused = true)]
    async fn test_missed_ticks_do_not_fire_in_a_burst() {
        let timer = Timer::start();
        timer.fake.delay_reads(&[12 * MIN]); // misses the ticks at 5:00 and 10:00
        for _ in 0..3 {
            timer.fake.script_read(None);
        }
        timer.wait_until(12 * MIN).await;
        assert_eq!(timer.reads(), 2, "one catch-up tick, not two");
        timer.wait_until(17 * MIN - SEC).await;
        assert_eq!(timer.reads(), 2);
        timer.wait(SEC).await;
        assert_eq!(timer.reads(), 3, "ticks resume a window after the catch-up");
    }

    #[tokio::test(start_paused = true)]
    async fn test_constant_input_does_not_starve_the_ticks() {
        let timer = Timer::start();
        timer.fake.renku(60 * MIN, 60 * MIN);
        let notify = timer.notify.clone();
        let typist = tokio::spawn(async move {
            loop {
                notify.notify_one();
                tokio::task::yield_now().await;
            }
        });
        timer.wait_until(20 * MIN).await;
        typist.abort();
        let expected: Vec<_> = (0..5).map(|i| i * REFRESH_WINDOW).collect();
        assert_eq!(timer.touches(), expected);
        assert_eq!(timer.reads(), 5, "a tick every window");
    }

    // --- Warning alarm --------------------------------------------------------------------

    #[tokio::test(start_paused = true)]
    async fn test_warning_is_sent_once() {
        let timer = Timer::start();
        timer.fake.script_read(Some(12 * MIN));
        timer.fake.script_read(Some(WARN_LEAD));

        timer.wait_until(2 * MIN).await;
        assert_eq!(timer.warns(), vec![2 * MIN]);
        assert_eq!(timer.reads(), 2);

        timer.wait_until(REFRESH_WINDOW - SEC).await;
        assert_eq!(timer.warns().len(), 1, "the warning alarm is cleared");
        assert_eq!(timer.reads(), 2, "and does not re-read");
    }

    #[tokio::test(start_paused = true)]
    async fn test_warns_when_the_deadline_is_exactly_the_lead() {
        let timer = Timer::start();
        timer.fake.script_read(Some(15 * MIN));
        timer.fake.script_read(Some(WARN_LEAD));
        timer.fake.script_read(Some(WARN_LEAD));

        timer.wait(5 * MIN).await;
        let warns = timer.warns();
        assert_eq!(warns.len(), 1, "{warns:?}");
    }

    #[tokio::test(start_paused = true)]
    async fn test_warning_waits_for_the_lead_not_the_window() {
        let timer = Timer::start();
        timer.fake.script_read(Some(22 * MIN));
        timer.fake.script_read(Some(17 * MIN));
        timer.fake.script_read(Some(12 * MIN));
        timer.fake.script_read(Some(WARN_LEAD));

        timer.wait(12 * MIN - SEC).await;
        assert!(
            timer.warns().is_empty(),
            "a window boundary does not warn early"
        );

        timer.wait(SEC).await;
        assert_eq!(timer.warns(), vec![12 * MIN]);
    }

    #[tokio::test(start_paused = true)]
    async fn test_a_touch_elsewhere_pushes_the_warning_out() {
        let timer = Timer::start();
        timer.fake.renku(19 * MIN, 19 * MIN); // warn at 9:00
        timer.wait_until(4 * MIN).await;
        timer.fake.touch_elsewhere(); // deadline 23:00

        timer.wait_until(13 * MIN - SEC).await;
        assert!(timer.warns().is_empty(), "a moving deadline never warns");
        assert!(timer.disconnects().is_empty());

        timer.wait(SEC).await;
        assert_eq!(
            timer.warns(),
            vec![13 * MIN],
            "it warns once the lead is reached"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn test_warning_within_the_slack_still_warns() {
        // Rounding and request latency must not turn into a re-read loop.
        let timer = Timer::start();
        timer.fake.script_read(Some(12 * MIN));
        timer.fake.script_read(Some(WARN_LEAD + COMPARISON_SLACK));

        timer.wait_until(REFRESH_WINDOW - SEC).await;
        assert_eq!(timer.warns(), vec![2 * MIN]);
        assert_eq!(timer.reads(), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn test_warning_without_a_deadline_clears_the_alarms() {
        let timer = Timer::start();
        timer.fake.script_read(Some(12 * MIN)); // warn at 2:00, close at 11:55
        for _ in 0..3 {
            timer.fake.script_read(None); // warning re-read, ticks at 5:00 and 10:00
        }
        timer.wait_until(12 * MIN).await;
        assert!(timer.warns().is_empty());
        assert!(timer.disconnects().is_empty());
        assert_eq!(timer.reads(), 4);
    }

    #[tokio::test(start_paused = true)]
    async fn test_failed_warning_read_is_retried_and_does_not_duplicate_warning() {
        let timer = Timer::start();
        timer.fake.script_read(Some(19 * MIN)); // start
        timer.fake.script_read(Some(14 * MIN)); // tick at 5 min
        timer.fake.script(Scripted::Failed);
        timer.fake.script_read(Some(9 * MIN + RETRY_DELAY));

        timer.wait(9 * MIN).await;
        assert_eq!(timer.reads(), 3, "the warning read fails");
        assert!(timer.warns().is_empty());

        timer.wait(RETRY_DELAY).await;
        assert_eq!(timer.reads(), 4, "the warning read is retried");
        assert_eq!(
            timer.warns(),
            vec![9 * MIN + RETRY_DELAY],
            "the retry warns once"
        );
        assert!(timer.disconnects().is_empty());

        timer.wait(RETRY_DELAY - SEC).await;
        assert_eq!(timer.warns().len(), 1, "no duplicate warning");
        assert_eq!(timer.reads(), 4);
    }

    #[tokio::test(start_paused = true)]
    async fn test_warning_stops_on_a_session_that_is_not_active() {
        for end in [Scripted::NotAlive, Scripted::Gone] {
            let timer = Timer::start();
            timer.fake.script_read(Some(12 * MIN));
            timer.fake.script(end);
            timer.wait_until(2 * MIN).await;
            assert!(timer.is_finished());
            assert!(timer.warns().is_empty());
        }
    }

    // --- Close alarm ----------------------------------------------------------------------

    #[tokio::test(start_paused = true)]
    async fn test_disconnect_happens_once() {
        let timer = Timer::start();
        timer.fake.script_read(Some(Duration::ZERO));
        timer.fake.script_read(Some(Duration::ZERO));

        timer.wait(REFRESH_WINDOW).await;
        assert_eq!(timer.disconnects(), vec![Duration::ZERO]);
        assert!(timer.is_finished());

        timer.wait(REFRESH_WINDOW).await;
        assert_eq!(
            timer.disconnects().len(),
            1,
            "one disconnect per connection"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn test_close_wins_when_both_alarms_are_due() {
        let timer = Timer::start();
        timer.fake.script_read(Some(3 * SEC));
        timer.fake.script_read(Some(3 * SEC));
        timer.settle().await;
        assert_eq!(timer.disconnects(), vec![Duration::ZERO]);
        assert!(
            timer.warns().is_empty(),
            "no warning right before the close"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn test_closes_when_warning_delivery_finishes_after_the_deadline() {
        let timer = Timer::start();
        timer.fake.script_read(Some(20 * MIN));
        timer.fake.script_read(Some(15 * MIN));
        timer.fake.script_read(Some(WARN_LEAD));
        timer.fake.script_read(Some(WARN_LEAD));
        for _ in 0..5 {
            timer.fake.script_read(Some(Duration::ZERO));
        }
        *timer.alerts.warn_delay.lock().unwrap() = WARN_LEAD + MIN;

        timer.wait(10 * MIN).await;
        assert_eq!(timer.warns().len(), 1);
        assert_eq!(timer.disconnects().len(), 1);
        assert!(timer.is_finished(), "the loop ends after the close");
    }

    #[tokio::test(start_paused = true)]
    async fn test_rounding_and_latency_still_disconnect() {
        // Regression: the re-read at the close rounds up and arrives late; it must not
        // reschedule the close over and over.
        let timer = Timer::start();
        timer.fake.script_read(Some(20 * SEC)); // warn at once, close at 0:15
        timer.fake.script_read(Some(20 * SEC)); // warning re-read
        timer.fake.script_read(Some(CLOSE_LEAD + COMPARISON_SLACK)); // close re-read
        timer
            .fake
            .delay_reads(&[Duration::ZERO, Duration::ZERO, SEC]);

        timer.wait_until(MIN).await;
        assert_eq!(timer.disconnects(), vec![16 * SEC]);
        assert_eq!(timer.reads(), 3);
    }

    #[tokio::test(start_paused = true)]
    async fn test_a_touch_at_the_deadline_prevents_the_disconnect() {
        let timer = Timer::start();
        timer.fake.script_read(Some(Duration::ZERO));
        timer.fake.script_read(Some(10 * MIN));
        timer.fake.script_read(Some(15 * MIN));

        timer.wait(10 * MIN).await;
        assert!(
            timer.disconnects().is_empty(),
            "a moved deadline keeps every connection"
        );
        assert!(
            timer.warns().is_empty(),
            "and a deadline still above the lead does not warn"
        );
        assert!(!timer.is_finished());
    }

    #[tokio::test(start_paused = true)]
    async fn test_recheck_moves_the_deadline_and_keeps_the_connection() {
        let timer = Timer::start();
        timer.fake.script_read(Some(Duration::ZERO));
        timer.fake.script_read(Some(5 * MIN));
        timer.fake.script_read(Some(5 * MIN));

        timer.wait(REFRESH_WINDOW).await;
        assert!(
            timer.disconnects().is_empty(),
            "a moved deadline keeps the connection"
        );

        timer.wait(REFRESH_WINDOW).await;
        assert!(timer.disconnects().is_empty());
        assert_eq!(timer.warns().len(), 1, "the new deadline warns once");
        assert!(!timer.is_finished());
    }

    #[tokio::test(start_paused = true)]
    async fn test_deadline_moved_far_warns_again() {
        let timer = Timer::start();
        timer.fake.renku(12 * MIN, 2 * MIN); // warns at once, close at 1:55
        timer.wait_until(110 * SEC).await;
        assert_eq!(timer.warns(), vec![Duration::ZERO]);
        timer.fake.touch_elsewhere(); // deadline 13:50

        timer.wait_until(3 * MIN + 50 * SEC - SEC).await;
        assert!(timer.disconnects().is_empty(), "the close was rescheduled");
        assert_eq!(timer.warns().len(), 1);
        timer.wait(SEC).await;
        assert_eq!(
            timer.warns(),
            vec![Duration::ZERO, 3 * MIN + 50 * SEC],
            "and so was the warning: 10 min before the new deadline"
        );

        timer.wait_until(14 * MIN).await;
        assert_eq!(timer.disconnects(), vec![13 * MIN + 50 * SEC - CLOSE_LEAD]);
    }

    #[tokio::test(start_paused = true)]
    async fn test_deadline_moved_a_little_does_not_warn_again() {
        // Regression: an extra warning fired about a second before the disconnect.
        let timer = Timer::start();
        timer.fake.renku(2 * MIN, 2 * MIN); // warns at once, close at 1:55
        timer.wait_until(55 * SEC).await;
        timer.fake.touch_elsewhere(); // deadline 2:55

        timer.wait_until(3 * MIN).await;
        assert_eq!(timer.disconnects(), vec![2 * MIN + 55 * SEC - CLOSE_LEAD]);
        assert_eq!(timer.warns(), vec![Duration::ZERO], "no second warning");
    }

    #[tokio::test(start_paused = true)]
    async fn test_failed_recheck_keeps_the_connection() {
        let timer = Timer::start();
        timer.fake.script_read(Some(Duration::ZERO)); // start
        timer.fake.script(Scripted::Failed); // close re-read
        timer.fake.script_read(Some(Duration::ZERO)); // warning re-read
        timer.fake.script_read(Some(Duration::ZERO)); // close retry

        timer.settle().await;
        assert!(
            timer.disconnects().is_empty(),
            "a failed re-read leaves the connection open"
        );
        assert!(!timer.is_finished());

        timer.wait(RETRY_DELAY).await;
        assert_eq!(timer.reads(), 4, "the close re-read is retried");
        assert_eq!(timer.disconnects(), vec![RETRY_DELAY]);
        assert!(timer.is_finished());
    }

    #[tokio::test(start_paused = true)]
    async fn test_recheck_stops_on_a_session_that_is_not_active() {
        for end in [Scripted::NotAlive, Scripted::Gone] {
            let timer = Timer::start();
            timer.fake.script_read(Some(Duration::ZERO));
            timer.fake.script(end);

            timer.wait(REFRESH_WINDOW).await;
            assert!(
                timer.disconnects().is_empty(),
                "a hibernated session is not disconnected"
            );
            assert!(timer.is_finished(), "a terminal re-read stops the loop");
        }
    }

    // --- Interaction and ordering ---------------------------------------------------------

    #[tokio::test(start_paused = true)]
    async fn test_input_during_deadline_read_does_not_warn() {
        let timer = Timer::start();
        timer.fake.script_read(Some(WARN_LEAD));
        let release = timer.fake.gate_reads();
        timer.settle().await;
        assert_eq!(timer.reads(), 1, "the deadline read is pending");

        timer.input().await;
        release.notify_one();
        timer.settle().await;

        assert!(timer.warns().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn test_a_deadline_that_keeps_moving_does_not_spin() {
        // Someone else keeps the session alive; every alarm finds the deadline moved. Each
        // wake-up must leave the next one in the future.
        let timer = Timer::start();
        timer.fake.renku(12 * MIN, 12 * MIN);
        for _ in 0..60 {
            timer.wait(MIN).await;
            timer.fake.touch_elsewhere();
        }
        assert!(timer.warns().is_empty());
        assert!(timer.disconnects().is_empty());
        assert!(timer.reads() < 100, "{} reads in an hour", timer.reads());
    }
}
