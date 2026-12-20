//! Brain confirmations in the app: what the dialog shows and how an answer
//! becomes the brain's reply.
//!
//! The brain sends `confirm.request` (a summary and `countdown_s`) and waits
//! for `confirm.reply`; no answer within its countdown means no. The dialog
//! follows the same rule: only Yes approves, and No, Esc, closing the dialog,
//! Stop or the countdown running out all deny. Everything here is OS-neutral
//! and unit-tested; the window is in `ui.rs`.

use std::time::Duration;

/// The longest countdown a dialog will wait, whatever the brain sends.
pub const MAX_COUNTDOWN_S: f64 = 86_400.0;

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
}
