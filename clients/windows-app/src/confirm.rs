//! Brain confirmations in the app: what the dialog shows and how an answer
//! becomes the brain's reply.
//!
//! The brain sends `confirm.request` (a summary and `countdown_s`) and waits
//! for `confirm.reply`; no answer within its countdown means no. The dialog
//! follows the same rule: only Yes approves, and No, Esc, closing the dialog,
//! Stop or the countdown running out all deny. Everything here is OS-neutral
//! and unit-tested; the window is in `ui.rs`.

use std::time::{Duration, Instant};

/// The longest countdown a dialog will wait, whatever the brain sends.
pub const MAX_COUNTDOWN_S: f64 = 86_400.0;

/// How long after the dialog appears its Yes button stays disabled: a quick
/// stray keypress or click right as the dialog pops up cannot approve an
/// action. No is the default button and stays enabled throughout.
pub const ARM_DELAY: Duration = Duration::from_millis(500);

/// Yes is disabled once less than this much countdown remains: a reply sent
/// that close to the worker's deadline could reach it after its wait has
/// already answered no.
pub const EXPIRY_GUARD: Duration = Duration::from_millis(150);

/// How the dialog was answered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Choice {
    Yes,
    No,
    Escape,
    Close,
    Timeout,
    Stop,
}

/// Whether an answer approves the brain's action. Only Yes does; every other
/// answer (and no answer) is no.
pub fn approved(choice: Choice) -> bool {
    choice == Choice::Yes
}

/// The countdown as a duration: zero for a missing, zero, negative or
/// non-finite countdown (an immediate no), capped at [`MAX_COUNTDOWN_S`].
pub fn timeout_s(countdown_s: f64) -> Duration {
    if !countdown_s.is_finite() || countdown_s <= 0.0 {
        Duration::ZERO
    } else {
        Duration::from_secs_f64(countdown_s.min(MAX_COUNTDOWN_S))
    }
}

/// Seconds left after `elapsed`; None once the countdown ran out.
pub fn remaining_s(countdown_s: f64, elapsed: Duration) -> Option<f64> {
    let total = timeout_s(countdown_s);
    if total.is_zero() {
        return None;
    }
    let left = total.as_secs_f64() - elapsed.as_secs_f64();
    (left > 0.0).then_some(left)
}

/// The countdown line under the brain's summary. The whole seconds left are
/// rounded up, so 1 s is shown while any time remains.
pub fn countdown_text(countdown_s: f64, elapsed: Duration) -> String {
    let whole = format_seconds(countdown_s);
    match remaining_s(countdown_s, elapsed) {
        Some(left) => format!("No answer within {whole} s means no: {} s left.", left.ceil() as u64),
        None => "Time is up: Freefall answers no.".into(),
    }
}

/// One confirmation on one clock. `since` is when the worker's countdown
/// wait began (the brain's `countdown_s` is measured from there); `shown` is
/// when the dialog actually appeared, a little later. The dialog's countdown
/// text, expiry and Yes button all come from this window, so the dialog never
/// offers Yes after the worker's wait has already answered no.
#[derive(Debug, Clone, Copy)]
pub struct Window {
    pub countdown_s: f64,
    pub since: Instant,
    pub shown: Instant,
}

impl Window {
    pub fn new(countdown_s: f64, since: Instant, shown: Instant) -> Self {
        Window {
            countdown_s,
            since,
            shown,
        }
    }

    /// How much of the brain's countdown had passed at `now`.
    pub fn elapsed(&self, now: Instant) -> Duration {
        now.saturating_duration_since(self.since)
    }

    /// Seconds left at `now`; None once the worker's wait is over.
    pub fn remaining(&self, now: Instant) -> Option<f64> {
        remaining_s(self.countdown_s, self.elapsed(now))
    }

    /// The worker's wait is over at `now` (or the countdown was zero or
    /// unusable): the dialog must answer no.
    pub fn expired(&self, now: Instant) -> bool {
        self.remaining(now).is_none()
    }

    /// Whether Yes may approve at `now`: only after the arming delay since
    /// the dialog appeared, and only while more than [`EXPIRY_GUARD`] remains
    /// before the worker's deadline.
    pub fn yes_enabled(&self, now: Instant) -> bool {
        let armed = now.saturating_duration_since(self.shown) >= ARM_DELAY;
        let left = timeout_s(self.countdown_s)
            .checked_sub(self.elapsed(now))
            .unwrap_or_default();
        armed && left > EXPIRY_GUARD
    }

    /// The countdown line, on the worker's clock.
    pub fn countdown_text(&self, now: Instant) -> String {
        countdown_text(self.countdown_s, self.elapsed(now))
    }
}

/// The brain's countdown for the message: whole seconds as an integer when
/// possible ("60"), else one decimal ("5.5"), never negative or huge.
fn format_seconds(countdown_s: f64) -> String {
    let s = if countdown_s.is_finite() && countdown_s > 0.0 {
        countdown_s.min(MAX_COUNTDOWN_S)
    } else {
        0.0
    };
    if (s - s.round()).abs() < f64::EPSILON {
        format!("{}", s.round() as u64)
    } else {
        format!("{s:.1}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_yes_approves() {
        assert!(approved(Choice::Yes));
        for choice in [Choice::No, Choice::Escape, Choice::Close, Choice::Timeout, Choice::Stop] {
            assert!(!approved(choice), "{choice:?}");
        }
    }

    #[test]
    fn the_countdown_shows_the_seconds_left_and_runs_out() {
        assert_eq!(timeout_s(60.0), Duration::from_secs(60));
        assert_eq!(remaining_s(60.0, Duration::ZERO), Some(60.0));
        assert_eq!(remaining_s(60.0, Duration::from_secs(59)), Some(1.0));
        let left = remaining_s(60.0, Duration::from_millis(59_200)).unwrap();
        assert!((left - 0.8).abs() < 1e-9, "{left}");
        assert_eq!(remaining_s(60.0, Duration::from_secs(60)), None, "time is up");
        assert_eq!(remaining_s(60.0, Duration::from_secs(61)), None);
        assert_eq!(
            countdown_text(60.0, Duration::ZERO),
            "No answer within 60 s means no: 60 s left."
        );
        assert_eq!(
            countdown_text(60.0, Duration::from_millis(59_200)),
            "No answer within 60 s means no: 1 s left."
        );
        assert_eq!(
            countdown_text(60.0, Duration::from_secs(60)),
            "Time is up: Freefall answers no."
        );
        assert_eq!(
            countdown_text(5.5, Duration::ZERO),
            "No answer within 5.5 s means no: 6 s left."
        );
    }

    #[test]
    fn a_missing_or_broken_countdown_means_no_at_once() {
        for bad in [0.0, -1.0, f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            assert_eq!(timeout_s(bad), Duration::ZERO, "{bad}");
            assert_eq!(remaining_s(bad, Duration::ZERO), None, "{bad}");
            assert_eq!(
                countdown_text(bad, Duration::ZERO),
                "Time is up: Freefall answers no.",
                "{bad}"
            );
        }
        assert_eq!(timeout_s(1e12), Duration::from_secs(MAX_COUNTDOWN_S as u64), "capped");
    }

    #[test]
    fn yes_waits_for_the_arming_delay_and_stops_before_the_deadline() {
        let t0 = Instant::now();
        let shown = t0 + Duration::from_millis(120);
        let window = Window::new(60.0, t0, shown);
        let at = |ms: u64| t0 + Duration::from_millis(ms);

        // Before and right after the dialog appears: Yes is disabled.
        assert!(!window.yes_enabled(t0));
        assert!(!window.yes_enabled(shown));
        assert!(!window.yes_enabled(at(619)), "499 ms after it appeared");
        // Armed 500 ms after it appeared.
        assert!(window.yes_enabled(at(620)), "500 ms after it appeared");
        assert!(window.yes_enabled(at(30_000)), "in the middle of the countdown");
        // Near the deadline: the worker could already have answered no.
        assert!(
            window.yes_enabled(at(60_000) - EXPIRY_GUARD - Duration::from_millis(1)),
            "just before the guard"
        );
        assert!(!window.yes_enabled(at(60_000) - EXPIRY_GUARD), "at the guard");
        assert!(!window.yes_enabled(at(60_000) - Duration::from_millis(50)));
        assert!(!window.yes_enabled(at(60_000)), "at the deadline");
        assert!(!window.yes_enabled(at(60_001)), "after the deadline");
        assert!(window.expired(at(60_000)) && !window.expired(at(59_999)));

        // Zero, negative and broken countdowns never enable Yes.
        for bad in [0.0, -5.0, f64::NAN, f64::INFINITY] {
            let w = Window::new(bad, t0, t0);
            assert!(!w.yes_enabled(t0 + Duration::from_secs(10)), "{bad}");
            assert!(w.expired(t0 + Duration::from_secs(10)), "{bad}");
        }
    }

    #[test]
    fn the_countdown_runs_from_the_workers_wait_start_not_the_dialog() {
        let t0 = Instant::now();
        // The dialog appeared 2 s after the worker's countdown wait began.
        let showed = t0 + Duration::from_secs(2);
        let window = Window::new(60.0, t0, showed);
        assert_eq!(window.elapsed(showed), Duration::from_secs(2));
        assert_eq!(window.remaining(showed), Some(58.0));
        assert_eq!(
            window.countdown_text(showed),
            "No answer within 60 s means no: 58 s left."
        );
        assert_eq!(
            window.countdown_text(t0 + Duration::from_secs(59)),
            "No answer within 60 s means no: 1 s left."
        );
        // The worker's deadline is 60 s from its wait start, not 62 s from
        // when the dialog appeared.
        assert!(window.expired(t0 + Duration::from_secs(60)));
        assert!(!window.yes_enabled(t0 + Duration::from_secs(59) + Duration::from_millis(900)));
        assert_eq!(
            window.countdown_text(t0 + Duration::from_secs(60)),
            "Time is up: Freefall answers no."
        );
    }
}
