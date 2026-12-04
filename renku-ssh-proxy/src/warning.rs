use std::time::Duration;

pub(crate) const WARN_LEAD: Duration = Duration::from_secs(10 * 60);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TimerAction {
    Nothing,
    Reset,
    Warn(Duration),
    RecheckAndClose,
}

/// Decide from the remaining deadline. A fresh `remaining` is the only truth: a touch elsewhere
/// moves the deadline, so measuring silence separately would round twice.
pub(crate) fn decide(active: bool, remaining: Option<Duration>) -> TimerAction {
    match (active, remaining) {
        (true, _) => TimerAction::Reset,
        (false, None) => TimerAction::Nothing,
        (false, Some(left)) if left.is_zero() => TimerAction::RecheckAndClose,
        (false, Some(left)) if left <= WARN_LEAD => TimerAction::Warn(left),
        (false, Some(_)) => TimerAction::Nothing,
    }
}

pub(crate) fn warning_line(remaining: Duration) -> String {
    let minutes = remaining.as_secs().div_ceil(60).max(1);
    let unit = if minutes == 1 { "minute" } else { "minutes" };
    format!(
        "*** Your session is inactive and will be paused in {minutes} {unit}. Any input keeps it active.\r\n*** Press Ctrl+L to redraw the screen."
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    const MIN: Duration = Duration::from_secs(60);

    #[test]
    fn test_active_input_resets() {
        assert_eq!(decide(true, Some(MIN)), TimerAction::Reset);
    }

    #[test]
    fn test_no_deadline_never_acts() {
        assert_eq!(decide(false, None), TimerAction::Nothing);
    }

    #[test]
    fn test_a_touch_elsewhere_moves_the_lead_out_of_reach() {
        assert_eq!(decide(false, Some(19 * MIN)), TimerAction::Nothing);
    }

    #[test]
    fn test_warns_only_inside_the_lead() {
        assert_eq!(decide(false, Some(11 * MIN)), TimerAction::Nothing);
        assert_eq!(decide(false, Some(10 * MIN)), TimerAction::Warn(10 * MIN));
    }

    #[test]
    fn test_zero_deadline_rechecks() {
        assert_eq!(
            decide(false, Some(Duration::ZERO)),
            TimerAction::RecheckAndClose
        );
    }

    #[test]
    fn test_copy_clamps_and_pluralises() {
        assert_eq!(
            warning_line(Duration::from_secs(30)),
            "*** Your session is inactive and will be paused in 1 minute. Any input keeps it active.\r\n*** Press Ctrl+L to redraw the screen."
        );
        assert_eq!(
            warning_line(9 * MIN),
            "*** Your session is inactive and will be paused in 9 minutes. Any input keeps it active.\r\n*** Press Ctrl+L to redraw the screen."
        );
    }

    #[test]
    fn test_copy_has_the_redraw_hint() {
        let line = warning_line(Duration::from_secs(9 * 60));
        assert!(line.starts_with("*** Your session is inactive and will be paused in 9 minutes."));
        assert!(line.contains("Press Ctrl+L to redraw the screen."));
    }
}
