//! The per-connection session timer: read at startup, refresh on input, warn before the cull,
//! and close at it.

use crate::activity::{Activity, REFRESH_WINDOW};
use crate::data_services::{SessionClient, SessionDeadline, SessionError};
use crate::warning::{TimerAction, WARN_LEAD, decide, warning_line};
use std::future::Future;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio::sync::Notify;
use tokio::time::Instant;

/// The reason sent to the client when the cull takes the connection.
pub(crate) const DISCONNECT_REASON: &str = "Session paused due to inactivity";

/// Where the warning and the disconnect go. A port so the loop is testable without russh.
pub(crate) trait SessionAlerts: Send + Sync {
    fn warn(&self, text: &str) -> impl Future<Output = ()> + Send;
    fn disconnect(&self, reason: &str) -> impl Future<Output = ()> + Send;
}

/// Starts the timer for one connection.
pub(crate) fn spawn_timer<C: SessionClient + 'static, A: SessionAlerts + 'static>(
    client: Arc<C>,
    session: String,
    activity: Arc<Mutex<Activity>>,
    notify: Arc<Notify>,
    alive: Arc<AtomicBool>,
    alerts: Arc<A>,
) {
    tokio::spawn(run_timer(client, session, activity, notify, alive, alerts));
}

/// One touch per `REFRESH_WINDOW` while input flows. While idle, read at startup, at the warning
/// and the deadline, or once per window when the session reports no deadline.
pub(crate) async fn run_timer<C: SessionClient, A: SessionAlerts>(
    client: Arc<C>,
    session: String,
    activity: Arc<Mutex<Activity>>,
    notify: Arc<Notify>,
    alive: Arc<AtomicBool>,
    alerts: Arc<A>,
) {
    // `(read_at, deadline)` from the last successful read, so its remaining time can age.
    let mut last_read: Option<(Instant, SessionDeadline)> = None;
    let mut last_touch: Option<Instant> = None;
    let mut retry_at: Option<Instant> = None;
    loop {
        let (wake_active, idle_at) = {
            let guard = activity.lock().expect("activity mutex poisoned");
            (
                guard.is_active(REFRESH_WINDOW),
                guard.idle_at(REFRESH_WINDOW),
            )
        };
        match next_wake(
            last_read.as_ref(),
            last_touch,
            idle_at,
            retry_at,
            wake_active,
        ) {
            Some(wake) => {
                let _ = tokio::time::timeout_at(wake, notify.notified()).await;
            }
            None => notify.notified().await,
        }
        if !alive.load(Ordering::Relaxed) {
            return;
        }
        let now = Instant::now();
        let active = activity
            .lock()
            .expect("activity mutex poisoned")
            .is_active(REFRESH_WINDOW);

        if active {
            if last_touch.is_none_or(|at| now.duration_since(at) >= REFRESH_WINDOW) {
                // Count the attempt, not the success: a failed touch waits for the next window
                // instead of retrying on the next keystroke.
                last_touch = Some(now);
                match client.touch_session(&session).await {
                    Ok(()) => log::debug!("Touched the session for {session}"),
                    Err(SessionError::SessionGone) => {
                        log::info!("Session {session} is gone; stopping the timer");
                        return;
                    }
                    Err(SessionError::Failed(err)) => {
                        log::warn!("Could not touch the session for {session}: {err:#}");
                    }
                }
            }
        } else {
            let stale = last_read
                .as_ref()
                .is_none_or(|(at, _)| now.duration_since(*at) >= REFRESH_WINDOW);
            if stale
                || retry_at.is_some_and(|at| now >= at)
                || remaining(last_read.as_ref(), now).is_some_and(|left| left <= WARN_LEAD)
            {
                match client.session_deadline(&session).await {
                    Ok(deadline) => {
                        log::info!(
                            "Session {session} idle: {:?} until hibernation",
                            deadline.remaining
                        );
                        let alive_now = deadline.alive;
                        last_read = Some((Instant::now(), deadline));
                        retry_at = None;
                        if !alive_now {
                            return;
                        }
                    }
                    Err(SessionError::SessionGone) => {
                        log::info!("Session {session} is gone; stopping the timer");
                        return;
                    }
                    Err(SessionError::Failed(err)) => {
                        log::warn!("Could not read the session deadline for {session}: {err:#}");
                        retry_at = Some(now + REFRESH_WINDOW);
                        continue;
                    }
                }
            }
        }

        let active = activity
            .lock()
            .expect("activity mutex poisoned")
            .is_active(REFRESH_WINDOW);
        match decide(active, remaining(last_read.as_ref(), now)) {
            TimerAction::Reset => {
                last_read = None;
                retry_at = None;
            }
            TimerAction::Nothing => {}
            TimerAction::Warn(left) => {
                log::debug!("Sending the idle warning for {session}: {left:?} left");
                alerts.warn(&warning_line(left)).await;
            }
            TimerAction::RecheckAndClose => {
                match client.session_deadline(&session).await {
                    Ok(deadline) => {
                        if !alive.load(Ordering::Relaxed) {
                            return;
                        }
                        if !deadline.alive {
                            return;
                        }
                        let due = deadline.remaining == Some(Duration::ZERO);
                        let inactive = !activity
                            .lock()
                            .expect("activity mutex poisoned")
                            .is_active(REFRESH_WINDOW);
                        if due && inactive {
                            alerts.disconnect(DISCONNECT_REASON).await;
                            return;
                        }
                        // A zero that stays open would spin the loop; wait a window instead.
                        last_read = if due {
                            None
                        } else {
                            Some((Instant::now(), deadline))
                        };
                    }
                    Err(SessionError::SessionGone) => {
                        log::info!("Session {session} is gone; stopping the timer");
                        return;
                    }
                    Err(SessionError::Failed(err)) => {
                        log::warn!("Could not re-read the session deadline for {session}: {err:#}");
                        retry_at = Some(now + REFRESH_WINDOW);
                    }
                }
            }
        }
    }
}

/// What a read said, aged by the elapsed monotonic time since it was made.
fn remaining(last_read: Option<&(Instant, SessionDeadline)>, now: Instant) -> Option<Duration> {
    let (read_at, deadline) = last_read?;
    deadline
        .remaining
        .map(|left| left.saturating_sub(now.duration_since(*read_at)))
}

/// The next read or decision point, or `None` when only a notification can make progress.
fn next_wake(
    last_read: Option<&(Instant, SessionDeadline)>,
    last_touch: Option<Instant>,
    idle_at: Option<Instant>,
    retry_at: Option<Instant>,
    active: bool,
) -> Option<Instant> {
    let now = Instant::now();
    let mut wake = retry_at;
    if active {
        for candidate in [last_touch.map(|at| at + REFRESH_WINDOW), idle_at]
            .into_iter()
            .flatten()
        {
            wake = Some(wake.map_or(candidate, |current| current.min(candidate)));
        }
    } else if let Some((read_at, deadline)) = last_read {
        if let Some(left) = deadline.remaining {
            let warn_at = *read_at + left.saturating_sub(WARN_LEAD);
            if warn_at > now {
                wake = Some(wake.map_or(warn_at, |current| current.min(warn_at)));
            }
            let deadline_at = *read_at + left;
            // A past warning must not repeat; a past deadline needs a close recheck unless
            // a failed read is backing off.
            if deadline_at > now || retry_at.is_none() {
                wake = Some(wake.map_or(deadline_at, |current| current.min(deadline_at)));
            }
        } else {
            let candidate = now + REFRESH_WINDOW;
            wake = Some(wake.map_or(candidate, |current| current.min(candidate)));
        }
    } else if retry_at.is_none() {
        // Input may have just stopped: the first idle read is due now, not a window later.
        wake = Some(now);
    }
    wake
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::activity::{Activity, REFRESH_WINDOW};
    use crate::data_services::{SessionClient, SessionDeadline, SessionError, SessionResult};
    use color_eyre::eyre::eyre;
    use std::collections::VecDeque;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;
    use tokio::sync::Notify;
    use tokio::task::JoinHandle;

    const MIN: Duration = Duration::from_secs(60);

    #[derive(Clone, Copy)]
    enum Scripted {
        Ok,
        Deadline(Option<Duration>),
        NotAlive,
        Gone,
        Failed,
    }

    #[derive(Default)]
    struct FakeClient {
        touches: AtomicUsize,
        reads: AtomicUsize,
        touch_script: Mutex<VecDeque<Scripted>>,
        read_script: Mutex<VecDeque<Scripted>>,
        read_gate: Mutex<Option<Arc<Notify>>>,
    }

    impl FakeClient {
        fn new() -> Arc<Self> {
            Arc::new(Self::default())
        }

        fn touches(&self) -> usize {
            self.touches.load(Ordering::Relaxed)
        }

        fn reads(&self) -> usize {
            self.reads.load(Ordering::Relaxed)
        }

        fn script_read(&self, remaining: Option<Duration>) {
            self.read_script
                .lock()
                .unwrap()
                .push_back(Scripted::Deadline(remaining));
        }
    }

    #[expect(
        clippy::manual_async_fn,
        reason = "`async fn` in a trait cannot state the `Send` bound `tokio::spawn` needs"
    )]
    impl SessionClient for FakeClient {
        fn touch_session(&self, _session: &str) -> impl Future<Output = SessionResult<()>> + Send {
            async move {
                self.touches.fetch_add(1, Ordering::Relaxed);
                match self
                    .touch_script
                    .lock()
                    .unwrap()
                    .pop_front()
                    .unwrap_or(Scripted::Ok)
                {
                    Scripted::Ok => Ok(()),
                    Scripted::NotAlive | Scripted::Gone => Err(SessionError::SessionGone),
                    Scripted::Failed => Err(SessionError::Failed(eyre!("touch failed"))),
                    Scripted::Deadline(_) => unreachable!("deadlines are read scripts"),
                }
            }
        }

        fn session_deadline(
            &self,
            _session: &str,
        ) -> impl Future<Output = SessionResult<SessionDeadline>> + Send {
            async move {
                self.reads.fetch_add(1, Ordering::Relaxed);
                let gate = self.read_gate.lock().unwrap().clone();
                if let Some(gate) = gate {
                    gate.notified().await;
                }
                match self
                    .read_script
                    .lock()
                    .unwrap()
                    .pop_front()
                    .unwrap_or(Scripted::Ok)
                {
                    Scripted::Ok => Ok(SessionDeadline {
                        // A session that was just touched: the default must not sit on the lead.
                        remaining: Some(20 * MIN),
                        alive: true,
                    }),
                    Scripted::Deadline(remaining) => Ok(SessionDeadline {
                        remaining,
                        alive: true,
                    }),
                    Scripted::NotAlive => Ok(SessionDeadline {
                        remaining: Some(Duration::ZERO),
                        alive: false,
                    }),
                    Scripted::Gone => Err(SessionError::SessionGone),
                    Scripted::Failed => Err(SessionError::Failed(eyre!("read failed"))),
                }
            }
        }
    }

    #[derive(Default)]
    struct FakeAlerts {
        warns: Mutex<Vec<String>>,
        disconnects: Mutex<Vec<String>>,
        warn_delay: Mutex<Duration>,
    }

    impl FakeAlerts {
        fn warns(&self) -> Vec<String> {
            self.warns.lock().unwrap().clone()
        }

        fn disconnects(&self) -> Vec<String> {
            self.disconnects.lock().unwrap().clone()
        }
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
                self.warns.lock().unwrap().push(text.to_string());
            }
        }

        fn disconnect(&self, reason: &str) -> impl Future<Output = ()> + Send {
            async move {
                self.disconnects.lock().unwrap().push(reason.to_string());
            }
        }
    }

    struct Timer {
        fake: Arc<FakeClient>,
        activity: Arc<Mutex<Activity>>,
        notify: Arc<Notify>,
        alive: Arc<AtomicBool>,
        alerts: Arc<FakeAlerts>,
        handle: JoinHandle<()>,
    }

    impl Timer {
        async fn start() -> Self {
            let fake = FakeClient::new();
            let activity = Arc::new(Mutex::new(Activity::default()));
            let notify = Arc::new(Notify::new());
            let alive = Arc::new(AtomicBool::new(true));
            let alerts = Arc::new(FakeAlerts::default());
            let handle = tokio::spawn(run_timer(
                fake.clone(),
                "s1".to_string(),
                activity.clone(),
                notify.clone(),
                alive.clone(),
                alerts.clone(),
            ));
            // Leave the startup read pending so the test can script it before advancing time.
            Timer {
                fake,
                activity,
                notify,
                alive,
                alerts,
                handle,
            }
        }

        /// Simulates one keystroke: records input, and wakes the loop only when the
        /// activity window reopens, as production does.
        async fn input(&self) {
            let reopened = {
                let mut activity = self.activity.lock().unwrap();
                let reopened = !activity.is_active(REFRESH_WINDOW);
                activity.touch();
                reopened
            };
            if reopened {
                self.notify.notify_one();
            }
            tokio::task::yield_now().await;
            tokio::task::yield_now().await;
        }

        async fn wait(&self, duration: Duration) {
            // Run the pending startup read at the current instant before advancing time.
            tokio::task::yield_now().await;
            // Step one second at a time: a timer registered by a woken loop has to be due
            // at a moment the paused time still passes through.
            let mut left = duration;
            while left > Duration::ZERO {
                let step = left.min(Duration::from_secs(1));
                tokio::time::advance(step).await;
                tokio::task::yield_now().await;
                left -= step;
            }
            tokio::task::yield_now().await;
        }

        async fn wait_window(&self) {
            self.wait(REFRESH_WINDOW).await;
        }
    }

    #[tokio::test(start_paused = true)]
    async fn test_input_touches_once_per_window() {
        let timer = Timer::start().await;
        for _ in 0..10 {
            timer.wait(Duration::from_secs(30)).await;
            timer.input().await;
        }
        assert_eq!(timer.fake.touches(), 1, "10 inputs, one touch");
        assert_eq!(timer.fake.reads(), 1, "only the read at connection start");

        for _ in 0..10 {
            timer.wait(Duration::from_secs(30)).await;
            timer.input().await;
        }
        assert_eq!(timer.fake.touches(), 2, "the next window touches again");
    }

    #[tokio::test(start_paused = true)]
    async fn test_output_only_never_touches() {
        let timer = Timer::start().await;
        timer.wait_window().await;
        assert_eq!(timer.fake.touches(), 0, "output never touches");
        assert_eq!(
            timer.fake.reads(),
            1,
            "silence does not add a read at the window boundary"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn test_reads_at_the_warning_not_before() {
        let timer = Timer::start().await;
        timer.fake.script_read(Some(20 * MIN));
        timer.fake.script_read(Some(WARN_LEAD));

        timer.wait(10 * MIN - Duration::from_secs(1)).await;
        assert_eq!(timer.fake.reads(), 1, "only the read at connection start");
        assert!(timer.alerts.warns().is_empty());

        timer.wait(Duration::from_secs(1)).await;
        assert_eq!(timer.fake.reads(), 2, "the warning instant reads again");
        assert_eq!(timer.alerts.warns().len(), 1);
        assert_eq!(timer.fake.touches(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn test_stops_on_not_alive() {
        let timer = Timer::start().await;
        timer.fake.script_read(Some(20 * MIN));
        timer
            .fake
            .read_script
            .lock()
            .unwrap()
            .push_back(Scripted::NotAlive);
        timer.wait(10 * MIN).await;
        assert_eq!(timer.fake.reads(), 2);
        assert!(timer.handle.is_finished(), "alive: false stops the loop");
    }

    #[tokio::test(start_paused = true)]
    async fn test_stops_on_session_gone() {
        let timer = Timer::start().await;
        timer.fake.script_read(Some(20 * MIN));
        timer
            .fake
            .read_script
            .lock()
            .unwrap()
            .push_back(Scripted::Gone);
        timer.wait(10 * MIN).await;
        assert_eq!(timer.fake.reads(), 2);
        assert!(timer.handle.is_finished(), "a 404 stops the loop");
    }

    #[tokio::test(start_paused = true)]
    async fn test_failure_is_logged_and_retried_next_window() {
        let timer = Timer::start().await;
        timer
            .fake
            .read_script
            .lock()
            .unwrap()
            .push_back(Scripted::Failed);
        timer.wait(10 * MIN).await;
        assert_eq!(timer.fake.reads(), 2);
        assert!(
            !timer.handle.is_finished(),
            "a failure does not stop the loop"
        );

        timer.wait_window().await;
        assert_eq!(timer.fake.reads(), 3, "the next window retries");
    }

    #[tokio::test(start_paused = true)]
    async fn test_touch_failure_is_retried_next_window() {
        let timer = Timer::start().await;
        timer
            .fake
            .touch_script
            .lock()
            .unwrap()
            .push_back(Scripted::Failed);

        timer.wait(Duration::from_secs(30)).await;
        timer.input().await;
        assert_eq!(timer.fake.touches(), 1);

        timer.wait(Duration::from_secs(30)).await;
        timer.input().await;
        assert_eq!(timer.fake.touches(), 1, "no retry inside the window");

        timer.wait(REFRESH_WINDOW).await;
        timer.input().await;
        assert_eq!(timer.fake.touches(), 2, "the next window retries");
    }

    #[tokio::test(start_paused = true)]
    async fn test_exits_when_connection_drops() {
        let timer = Timer::start().await;
        timer.wait(Duration::ZERO).await;
        timer.alive.store(false, Ordering::Relaxed);
        timer.notify.notify_one();
        tokio::task::yield_now().await;
        assert!(timer.handle.is_finished());
        assert_eq!(timer.fake.reads(), 1, "only the read at connection start");
    }

    #[tokio::test(start_paused = true)]
    async fn test_warns_at_the_lead_when_silence_is_a_second_short() {
        let timer = Timer::start().await;
        // The server reports one deadline as two numbers that are rounded apart, so at the
        // warning boundary the silence can read a second short.
        timer.fake.script_read(Some(15 * MIN));
        timer.fake.script_read(Some(WARN_LEAD));

        timer.wait(10 * MIN).await;
        let warns = timer.alerts.warns();
        assert_eq!(warns.len(), 1, "{warns:?}");
        assert!(warns[0].contains("10 minutes"), "{}", warns[0]);
    }

    #[tokio::test(start_paused = true)]
    async fn test_warns_once_ten_minutes_before_the_deadline() {
        let timer = Timer::start().await;
        timer.fake.script_read(Some(20 * MIN));
        timer.fake.script_read(Some(10 * MIN));
        timer.fake.script_read(Some(Duration::ZERO));
        timer.fake.script_read(Some(Duration::ZERO));

        timer.wait(10 * MIN).await;
        let warns = timer.alerts.warns();
        assert_eq!(warns.len(), 1, "{warns:?} reads={}", timer.fake.reads());
        assert!(warns[0].contains("10 minutes"), "{}", warns[0]);
        assert!(
            timer.alerts.disconnects().is_empty(),
            "no disconnect before the deadline"
        );

        timer.wait(5 * MIN).await;
        assert_eq!(timer.fake.reads(), 2, "no read before the deadline");
        assert_eq!(timer.alerts.warns().len(), 1, "no duplicate warning");
        assert!(timer.alerts.disconnects().is_empty());

        timer.wait(5 * MIN).await;
        assert_eq!(
            timer.alerts.disconnects(),
            vec![DISCONNECT_REASON.to_string()]
        );
        assert!(timer.handle.is_finished(), "the loop ends after the close");
    }

    #[tokio::test(start_paused = true)]
    async fn test_closes_when_warning_delivery_finishes_after_the_deadline() {
        let timer = Timer::start().await;
        timer.fake.script_read(Some(20 * MIN));
        timer.fake.script_read(Some(WARN_LEAD));
        timer.fake.script_read(Some(Duration::ZERO));
        timer.fake.script_read(Some(Duration::ZERO));
        *timer.alerts.warn_delay.lock().unwrap() = WARN_LEAD + MIN;

        timer.wait(10 * MIN).await;
        assert_eq!(timer.alerts.warns().len(), 1);
        assert_eq!(timer.fake.reads(), 4, "the past deadline is re-read");
        assert_eq!(
            timer.alerts.disconnects(),
            vec![DISCONNECT_REASON.to_string()]
        );
        assert!(timer.handle.is_finished(), "the loop ends after the close");
    }

    #[tokio::test(start_paused = true)]
    async fn test_failed_warning_read_does_not_duplicate_warning() {
        let timer = Timer::start().await;
        timer.fake.script_read(Some(19 * MIN));
        timer
            .fake
            .read_script
            .lock()
            .unwrap()
            .push_back(Scripted::Failed);
        timer.fake.script_read(Some(5 * MIN));
        timer.fake.script_read(Some(Duration::ZERO));
        timer.fake.script_read(Some(Duration::ZERO));

        timer.wait(9 * MIN).await;
        assert_eq!(timer.fake.reads(), 2, "the warning read fails");
        assert!(timer.alerts.warns().is_empty());

        timer.wait_window().await;
        let warns = timer.alerts.warns();
        assert_eq!(warns.len(), 1, "the retry warns once: {warns:?}");
        assert!(timer.alerts.disconnects().is_empty());

        timer.wait_window().await;
        assert_eq!(timer.alerts.warns().len(), 1, "no duplicate warning");
        assert_eq!(
            timer.alerts.disconnects(),
            vec![DISCONNECT_REASON.to_string()],
            "the close still happens at the original deadline"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn test_warning_waits_for_the_lead_not_the_window() {
        let timer = Timer::start().await;
        timer.fake.script_read(Some(22 * MIN));
        timer.fake.script_read(Some(17 * MIN));
        timer.fake.script_read(Some(12 * MIN));
        timer.fake.script_read(Some(WARN_LEAD));

        timer.wait(20 * MIN).await;
        assert!(
            timer.alerts.warns().is_empty(),
            "a window boundary does not warn early"
        );

        timer.wait(MIN).await;
        let warns = timer.alerts.warns();
        assert_eq!(warns.len(), 1, "{warns:?}");
        assert!(warns[0].contains("10 minutes"), "{}", warns[0]);
    }

    #[tokio::test(start_paused = true)]
    async fn test_a_touch_elsewhere_pushes_the_warning_out() {
        let timer = Timer::start().await;
        // A peer is typing: every read sees the deadline pushed out again.
        timer.fake.script_read(Some(19 * MIN));
        timer.fake.script_read(Some(14 * MIN));
        timer.fake.script_read(Some(10 * MIN));

        timer.wait(10 * MIN).await;
        assert!(
            timer.alerts.warns().is_empty(),
            "a moving deadline never warns"
        );
        assert!(timer.alerts.disconnects().is_empty());

        timer.wait(5 * MIN).await;
        let warns = timer.alerts.warns();
        assert_eq!(
            warns.len(),
            1,
            "it warns once the lead is reached: {warns:?}"
        );
        assert!(warns[0].contains("10 minutes"), "{}", warns[0]);
    }

    #[tokio::test(start_paused = true)]
    async fn test_recheck_moves_the_deadline_and_keeps_the_connection() {
        let timer = Timer::start().await;
        timer.fake.script_read(Some(Duration::ZERO));
        timer.fake.script_read(Some(5 * MIN));
        timer.fake.script_read(Some(5 * MIN));

        timer.wait_window().await;
        assert!(
            timer.alerts.disconnects().is_empty(),
            "a moved deadline keeps the connection"
        );

        timer.wait_window().await;
        assert!(timer.alerts.disconnects().is_empty());
        let warns = timer.alerts.warns();
        assert_eq!(warns.len(), 1, "the new deadline warns once: {warns:?}");
        assert!(warns[0].contains("5 minutes"), "{}", warns[0]);
        assert!(!timer.handle.is_finished());
    }

    #[tokio::test(start_paused = true)]
    async fn test_a_touch_at_the_deadline_prevents_the_disconnect() {
        let timer = Timer::start().await;
        timer.fake.script_read(Some(Duration::ZERO));
        timer.fake.script_read(Some(10 * MIN));
        timer.fake.script_read(Some(15 * MIN));

        timer.wait(10 * MIN).await;
        assert!(
            timer.alerts.disconnects().is_empty(),
            "a moved deadline keeps every connection"
        );
        assert!(
            timer.alerts.warns().is_empty(),
            "and a deadline still above the lead does not warn"
        );
        assert!(!timer.handle.is_finished());
    }

    #[tokio::test(start_paused = true)]
    async fn test_failed_recheck_keeps_the_connection() {
        let timer = Timer::start().await;
        timer.fake.script_read(Some(Duration::ZERO));
        timer
            .fake
            .read_script
            .lock()
            .unwrap()
            .push_back(Scripted::Failed);

        timer.wait_window().await;
        assert!(
            timer.alerts.disconnects().is_empty(),
            "a failed re-read leaves the connection open"
        );
        assert!(!timer.handle.is_finished());

        timer.wait_window().await;
        assert_eq!(timer.fake.reads(), 3, "the next window retries the recheck");
        assert!(!timer.handle.is_finished());
    }

    #[tokio::test(start_paused = true)]
    async fn test_recheck_stops_on_a_session_that_is_not_alive() {
        let timer = Timer::start().await;
        timer.fake.script_read(Some(Duration::ZERO));
        timer
            .fake
            .read_script
            .lock()
            .unwrap()
            .push_back(Scripted::NotAlive);

        timer.wait_window().await;
        assert!(
            timer.alerts.disconnects().is_empty(),
            "a hibernated session is not disconnected"
        );
        assert!(
            timer.handle.is_finished(),
            "a terminal re-read stops the loop"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn test_input_during_deadline_read_does_not_warn() {
        let timer = Timer::start().await;
        timer.fake.script_read(Some(WARN_LEAD));
        let release = Arc::new(Notify::new());
        *timer.fake.read_gate.lock().unwrap() = Some(release.clone());
        tokio::task::yield_now().await;
        assert_eq!(timer.fake.reads(), 1, "the deadline read is pending");

        timer.input().await;
        release.notify_one();
        tokio::task::yield_now().await;
        tokio::task::yield_now().await;

        assert!(timer.alerts.warns().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn test_input_cancels_the_warning_and_the_close() {
        let timer = Timer::start().await;
        timer.fake.script_read(Some(10 * MIN));
        timer.fake.script_read(Some(20 * MIN));

        timer.wait_window().await;
        assert_eq!(timer.alerts.warns().len(), 1, "the warning fires at T-10");

        timer.wait(2 * MIN).await;
        timer.input().await;
        assert_eq!(timer.fake.touches(), 1, "input touches the session");

        timer.wait(13 * MIN).await;
        assert!(
            timer.alerts.disconnects().is_empty(),
            "input cancels the close"
        );
        assert_eq!(
            timer.alerts.warns().len(),
            1,
            "and the warning does not repeat"
        );
        assert!(!timer.handle.is_finished());
    }

    #[tokio::test(start_paused = true)]
    async fn test_no_deadline_never_warns_or_closes() {
        let timer = Timer::start().await;
        for _ in 0..4 {
            timer.fake.script_read(None);
        }
        for _ in 0..3 {
            timer.wait_window().await;
        }
        assert!(timer.alerts.warns().is_empty());
        assert!(timer.alerts.disconnects().is_empty());
        assert!(!timer.handle.is_finished());
        assert_eq!(timer.fake.reads(), 4, "the start read plus one per window");
    }

    #[tokio::test(start_paused = true)]
    async fn test_disconnect_happens_once() {
        let timer = Timer::start().await;
        timer.fake.script_read(Some(Duration::ZERO));
        timer.fake.script_read(Some(Duration::ZERO));

        timer.wait_window().await;
        assert_eq!(
            timer.alerts.disconnects(),
            vec![DISCONNECT_REASON.to_string()]
        );
        assert!(timer.handle.is_finished());

        timer.wait_window().await;
        assert_eq!(
            timer.alerts.disconnects().len(),
            1,
            "one disconnect per connection"
        );
    }
}
