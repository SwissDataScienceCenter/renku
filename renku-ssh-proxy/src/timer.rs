use crate::activity::REFRESH_WINDOW;
use crate::data_services::{SessionClient, SessionError, SessionStatus};
use std::future::Future;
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

pub(crate) trait SessionAlerts: Send + Sync {
    fn warn(&self, text: &str) -> impl Future<Output = ()> + Send;
    fn disconnect(&self, reason: &str) -> impl Future<Output = ()> + Send;
}

pub(crate) fn spawn_timer<C: SessionClient + 'static, A: SessionAlerts + 'static>(
    client: Arc<C>,
    session: String,
    notify: Arc<Notify>,
    connection: CancellationToken,
    alerts: Arc<A>,
) {
    tokio::spawn(run_timer(client, session, notify, connection, alerts));
}

fn alarms(will_hibernate_in: Duration) -> (Option<Instant>, Option<Instant>) {
    let now = Instant::now();
    (
        Some(now + will_hibernate_in.saturating_sub(WARN_LEAD)),
        Some(now + will_hibernate_in.saturating_sub(CLOSE_LEAD)),
    )
}

#[derive(Debug)]
enum RefreshResult {
    Ok,
    SessionGone,
    Failed,
}

///Helper around touch to avoid repeating code
async fn refresh_api<C: SessionClient>(client: &Arc<C>, session: &str) -> RefreshResult {
    match client.touch_session(session).await {
        Ok(()) => log::debug!("Touched the session for {session}"),
        Err(SessionError::SessionGone) => {
            log::info!("Session {session} is gone; stopping the timer");
            return RefreshResult::SessionGone;
        }
        Err(SessionError::Failed(err)) => {
            log::warn!("Could not touch the session for {session}: {err:#}");
            return RefreshResult::Failed;
        }
    }
    RefreshResult::Ok
}

/// The status of the session coming from the API.
#[derive(Debug)]
enum Status {
    /// is_active == false or SessionGone: stop the timer
    SessionGone,
    /// request or parsing failed
    Unknown,
    /// not idle: no hibernates in
    Active,
    /// idle with hibernates in set
    HibernatesIn(Duration),
}

async fn check_api<C: SessionClient>(client: &Arc<C>, session: &str) -> Status {
    match client.session_status(session).await {
        Ok(SessionStatus {
            is_active: false,
            time_to_hibernation: _,
        }) => Status::SessionGone,
        Ok(SessionStatus {
            is_active: true,
            time_to_hibernation: None,
        }) => Status::Active,
        Ok(SessionStatus {
            is_active: true,
            time_to_hibernation: Some(hibernates_in),
        }) => Status::HibernatesIn(hibernates_in),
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

pub(crate) async fn run_timer<C: SessionClient, A: SessionAlerts>(
    client: Arc<C>,
    session: String,
    notify: Arc<Notify>,
    connection: CancellationToken,
    alerts: Arc<A>,
) {
    let mut tick = tokio::time::interval(REFRESH_WINDOW);
    let mut warn_at: Option<Instant> = None;
    let mut close_at: Option<Instant> = None;
    // when the session was last patched to keep it active
    let mut last_refresh: Option<Instant> = None;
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
        tokio::select! {
            biased;
            () = connection.cancelled() => return,  // ssh connection closed
            () = notify.notified() => {
                // user activity occured fefresh the session with the API
                let now = Instant::now();
                if last_refresh.is_none_or(|at| now - at >= REFRESH_WINDOW) {
                    last_refresh = Some(now);
                    match refresh_api(&client, &session).await {
                        RefreshResult::SessionGone => return,
                        RefreshResult::Ok => { warn_at = None; close_at = None; }
                        RefreshResult::Failed => {} // deadline unchanged: keep the alarms
                    }
                }
            },
            _ = tick.tick() => {
                // periodic sync with the data services API
                match check_api(&client, &session).await {
                    Status::SessionGone => return,
                    Status::HibernatesIn(will_hibernate_in) => {
                        log::info!(
                            "Session {session} idle: {:?} until hibernation",
                            will_hibernate_in,
                        );
                        (warn_at, close_at) = alarms(will_hibernate_in);
                    }
                    Status::Active => {
                        warn_at = None;
                        close_at = None;
                    }
                    Status::Unknown => {},
                }
            },
            () = close_alarm => {
                match check_api(&client, &session).await {
                    Status::SessionGone => return,
                    Status::Active => {
                        warn_at = None;
                        close_at = None;
                        continue;
                    }
                    Status::HibernatesIn(will_hibernate_in) => {
                        if will_hibernate_in > CLOSE_LEAD + COMPARISON_SLACK{
                            let (new_warn, new_close) = alarms(will_hibernate_in);
                            close_at = new_close;
                            if will_hibernate_in > WARN_LEAD + COMPARISON_SLACK {
                                warn_at = new_warn;
                            }
                            continue;
                        }
                        alerts.disconnect(DISCONNECT_REASON).await;
                        return;
                    },
                    Status::Unknown => {
                        // Just re-trigger the alarm and hope that in the next retry the API call succeeds.
                        close_at = Some(Instant::now() + RETRY_DELAY);
                    },
                }
            },
            () = warn_alarm => {
                match check_api(&client, &session).await {
                    // the session shut down
                    Status::SessionGone => return,
                    // the session became active or the request to check status failed
                    Status::Active => {
                        warn_at = None;
                        close_at = None;
                        continue;
                    }
                    Status::HibernatesIn(will_hibernate_in) => {
                        if will_hibernate_in > WARN_LEAD + COMPARISON_SLACK{
                            (warn_at, close_at) = alarms(will_hibernate_in);
                            continue;
                        }
                        alerts.warn("the session will be hibernated soon").await;
                        warn_at = None;
                    },
                    Status::Unknown => {
                        // Just re-trigger the alarm and hope that in the next retry the API call succeeds.
                        warn_at = Some(Instant::now() + RETRY_DELAY);
                    },
                }
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::activity::REFRESH_WINDOW;
    use crate::data_services::{SessionClient, SessionError, SessionResult, SessionStatus};
    use color_eyre::eyre::eyre;
    use std::collections::VecDeque;
    use std::sync::atomic::{AtomicUsize, Ordering};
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

        fn session_status(
            &self,
            _session: &str,
        ) -> impl Future<Output = SessionResult<SessionStatus>> + Send {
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
                    Scripted::Ok => Ok(SessionStatus {
                        time_to_hibernation: Some(20 * MIN),
                        is_active: true,
                    }),
                    Scripted::Deadline(remaining) => Ok(SessionStatus {
                        time_to_hibernation: remaining,
                        is_active: true,
                    }),
                    Scripted::NotAlive => Ok(SessionStatus {
                        time_to_hibernation: Some(Duration::ZERO),
                        is_active: false,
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
        notify: Arc<Notify>,
        connection: CancellationToken,
        alerts: Arc<FakeAlerts>,
        handle: JoinHandle<()>,
    }

    impl Timer {
        async fn start() -> Self {
            let fake = FakeClient::new();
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
                fake,
                notify,
                connection,
                alerts,
                handle,
            }
        }

        async fn input(&self) {
            self.notify.notify_one();
            tokio::task::yield_now().await;
            tokio::task::yield_now().await;
        }

        async fn wait(&self, duration: Duration) {
            tokio::task::yield_now().await;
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
        assert_eq!(
            timer.fake.reads(),
            2,
            "the read at connection start and one at the window boundary"
        );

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
            2,
            "the read at connection start and one at the window boundary"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn test_reads_at_the_warning_not_before() {
        let timer = Timer::start().await;
        timer.fake.script_read(Some(18 * MIN));
        timer.fake.script_read(Some(13 * MIN));
        timer.fake.script_read(Some(WARN_LEAD));

        timer.wait(8 * MIN - Duration::from_secs(1)).await;
        assert_eq!(
            timer.fake.reads(),
            2,
            "only the start read and the read at the window boundary"
        );
        assert!(timer.alerts.warns().is_empty());

        timer.wait(Duration::from_secs(1)).await;
        assert_eq!(timer.fake.reads(), 3, "the warning instant reads again");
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
        timer.wait(Duration::ZERO).await;
        assert_eq!(timer.fake.reads(), 1);
        assert!(
            !timer.handle.is_finished(),
            "a failure does not stop the loop"
        );

        timer.wait_window().await;
        assert_eq!(timer.fake.reads(), 2, "the next window retries");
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
        timer.connection.cancel();
        tokio::task::yield_now().await;
        assert!(timer.handle.is_finished());
        assert_eq!(timer.fake.reads(), 1, "only the read at connection start");
    }

    #[tokio::test(start_paused = true)]
    async fn test_warns_when_the_deadline_is_exactly_the_lead() {
        let timer = Timer::start().await;
        timer.fake.script_read(Some(15 * MIN));
        timer.fake.script_read(Some(WARN_LEAD));
        timer.fake.script_read(Some(WARN_LEAD));

        timer.wait(5 * MIN).await;
        let warns = timer.alerts.warns();
        assert_eq!(warns.len(), 1, "{warns:?}");
    }

    #[tokio::test(start_paused = true)]
    async fn test_warns_ten_minutes_before_and_closes_at_the_deadline() {
        let timer = Timer::start().await;
        timer.fake.script_read(Some(20 * MIN)); // start
        timer.fake.script_read(Some(15 * MIN)); // tick at 5 min
        timer.fake.script_read(Some(10 * MIN)); // tick at 10 min
        timer.fake.script_read(Some(10 * MIN)); // warning re-read at 10 min
        timer.fake.script_read(Some(5 * MIN)); // tick at 15 min
        timer.fake.script_read(Some(5 * MIN)); // warning re-read at 15 min
        timer.fake.script_read(Some(CLOSE_LEAD)); // close re-read

        timer.wait(10 * MIN - Duration::from_secs(1)).await;
        assert!(timer.alerts.warns().is_empty(), "no warning before T-10");

        timer.wait(Duration::from_secs(1)).await;
        assert_eq!(timer.alerts.warns().len(), 1, "the warning fires at T-10");
        assert!(
            timer.alerts.disconnects().is_empty(),
            "no disconnect before the deadline"
        );

        timer.wait(5 * MIN).await;
        assert_eq!(
            timer.alerts.warns().len(),
            2,
            "a tick in the final stretch repeats the warning"
        );
        assert!(timer.alerts.disconnects().is_empty());

        timer
            .wait(5 * MIN - CLOSE_LEAD - Duration::from_secs(1))
            .await;
        assert!(timer.alerts.disconnects().is_empty());

        timer.wait(Duration::from_secs(1)).await;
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
        timer.fake.script_read(Some(15 * MIN));
        timer.fake.script_read(Some(WARN_LEAD));
        timer.fake.script_read(Some(WARN_LEAD));
        for _ in 0..5 {
            timer.fake.script_read(Some(Duration::ZERO));
        }
        *timer.alerts.warn_delay.lock().unwrap() = WARN_LEAD + MIN;

        timer.wait(10 * MIN).await;
        assert_eq!(timer.alerts.warns().len(), 1);
        assert_eq!(
            timer.alerts.disconnects(),
            vec![DISCONNECT_REASON.to_string()]
        );
        assert!(timer.handle.is_finished(), "the loop ends after the close");
    }

    #[tokio::test(start_paused = true)]
    async fn test_failed_warning_read_is_retried_and_does_not_duplicate_warning() {
        let timer = Timer::start().await;
        timer.fake.script_read(Some(19 * MIN)); // start
        timer.fake.script_read(Some(14 * MIN)); // tick at 5 min
        timer
            .fake
            .read_script
            .lock()
            .unwrap()
            .push_back(Scripted::Failed);
        timer.fake.script_read(Some(9 * MIN + RETRY_DELAY));

        timer.wait(9 * MIN).await;
        assert_eq!(timer.fake.reads(), 3, "the warning read fails");
        assert!(timer.alerts.warns().is_empty());

        timer.wait(RETRY_DELAY).await;
        assert_eq!(timer.fake.reads(), 4, "the warning read is retried");
        let warns = timer.alerts.warns();
        assert_eq!(warns.len(), 1, "the retry warns once: {warns:?}");
        assert!(timer.alerts.disconnects().is_empty());

        timer.wait(RETRY_DELAY - Duration::from_secs(1)).await;
        assert_eq!(timer.alerts.warns().len(), 1, "no duplicate warning");
        assert_eq!(timer.fake.reads(), 4);
    }

    #[tokio::test(start_paused = true)]
    async fn test_warning_waits_for_the_lead_not_the_window() {
        let timer = Timer::start().await;
        timer.fake.script_read(Some(22 * MIN));
        timer.fake.script_read(Some(17 * MIN));
        timer.fake.script_read(Some(12 * MIN));
        timer.fake.script_read(Some(WARN_LEAD));

        timer.wait(12 * MIN - Duration::from_secs(1)).await;
        assert!(
            timer.alerts.warns().is_empty(),
            "a window boundary does not warn early"
        );

        timer.wait(Duration::from_secs(1)).await;
        let warns = timer.alerts.warns();
        assert_eq!(warns.len(), 1, "{warns:?}");
    }

    #[tokio::test(start_paused = true)]
    async fn test_a_touch_elsewhere_pushes_the_warning_out() {
        let timer = Timer::start().await;
        timer.fake.script_read(Some(19 * MIN)); // start
        timer.fake.script_read(Some(14 * MIN)); // tick at 5 min
        timer.fake.script_read(Some(15 * MIN)); // warning re-read at 9 min: touched elsewhere
        timer.fake.script_read(Some(14 * MIN)); // tick at 10 min
        timer.fake.script_read(Some(10 * MIN)); // warning re-read at 14 min

        timer.wait(14 * MIN - Duration::from_secs(1)).await;
        assert!(
            timer.alerts.warns().is_empty(),
            "a moving deadline never warns"
        );
        assert!(timer.alerts.disconnects().is_empty());

        timer.wait(Duration::from_secs(1)).await;
        let warns = timer.alerts.warns();
        assert_eq!(
            warns.len(),
            1,
            "it warns once the lead is reached: {warns:?}"
        );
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
        timer.fake.script_read(Some(Duration::ZERO)); // start
        timer
            .fake
            .read_script
            .lock()
            .unwrap()
            .push_back(Scripted::Failed);
        timer.fake.script_read(Some(Duration::ZERO)); // warning re-read
        timer.fake.script_read(Some(Duration::ZERO)); // close retry

        timer.wait(Duration::ZERO).await;
        assert!(
            timer.alerts.disconnects().is_empty(),
            "a failed re-read leaves the connection open"
        );
        assert!(!timer.handle.is_finished());

        timer.wait(RETRY_DELAY).await;
        assert_eq!(timer.fake.reads(), 4, "the close re-read is retried");
        assert_eq!(
            timer.alerts.disconnects(),
            vec![DISCONNECT_REASON.to_string()]
        );
        assert!(timer.handle.is_finished());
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
        timer.fake.script_read(Some(2 * MIN));
        timer.fake.script_read(Some(2 * MIN));

        timer.wait(Duration::ZERO).await;
        assert_eq!(timer.alerts.warns().len(), 1, "the warning fires at once");

        timer.wait(MIN).await;
        timer.input().await;
        assert_eq!(timer.fake.touches(), 1, "input touches the session");

        timer.wait(3 * MIN).await;
        assert!(
            timer.alerts.disconnects().is_empty(),
            "input cancels the close"
        );
        assert_eq!(
            timer.alerts.warns().len(),
            1,
            "and the warning does not repeat"
        );
        assert_eq!(timer.fake.reads(), 2, "no read until the next window");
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
