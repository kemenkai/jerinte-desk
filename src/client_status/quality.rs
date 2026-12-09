//! The figures a report carries for a video session's quality and the machine's load, rounded
//! coarsely: they go in the snapshot, and a figure that moves by a little is not news.

use serde_json::{json, Value};

/// The fields of an `out.quality` entry that move with every measurement. A change of these alone
/// rides on the next routine report instead of bringing one forward.
pub(super) const VOLATILE: [&str; 5] = ["rtt_ms", "fps", "kbps", "target_kbps", "lowered"];

/// One video session's quality over the controller's last measuring window.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Quality {
    /// `None` until the controlled side has answered a probe.
    pub(crate) rtt_ms: Option<u32>,
    pub(crate) fps: u32,
    pub(crate) kbps: u32,
    pub(crate) target_kbps: u32,
    pub(crate) lowered: bool,
}

impl Quality {
    pub(crate) fn rounded(self) -> Self {
        Self {
            rtt_ms: self.rtt_ms.map(round_rtt),
            fps: round_fps(self.fps),
            kbps: round_kbps(self.kbps),
            target_kbps: round_kbps(self.target_kbps),
            lowered: self.lowered,
        }
    }

    /// The figures as report fields, rounded.
    pub(crate) fn fields(&self) -> Value {
        let rounded = self.rounded();
        json!({
            "rtt_ms": rounded.rtt_ms, "fps": rounded.fps, "kbps": rounded.kbps,
            "target_kbps": rounded.target_kbps, "lowered": rounded.lowered
        })
    }
}

/// To 10 ms below 200 ms, to 50 ms from there.
pub(super) fn round_rtt(ms: u32) -> u32 {
    let step = if ms < 200 { 10 } else { 50 };
    round_to(ms, step)
}

/// To 5 frames, a stream that shows anything at all at least 5.
pub(super) fn round_fps(fps: u32) -> u32 {
    if fps == 0 {
        0
    } else {
        round_to(fps, 5).max(5)
    }
}

/// To 100 kbps below 1000, to 500 from there.
pub(super) fn round_kbps(kbps: u32) -> u32 {
    let step = if kbps < 1000 { 100 } else { 500 };
    round_to(kbps, step)
}

/// A share in percent, to 5; `None` for a reading that is no number.
pub(super) fn round_percent(percent: f64) -> Option<u8> {
    if !percent.is_finite() {
        return None;
    }
    Some(((percent.clamp(0.0, 100.0) / 5.0).round() * 5.0) as u8)
}

fn round_to(value: u32, step: u32) -> u32 {
    value.saturating_add(step / 2) / step * step
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn figures_round_at_their_boundaries() {
        for (ms, rounded) in [
            (0, 0),
            (4, 0),
            (5, 10),
            (194, 190),
            (195, 200),
            (199, 200),
            (200, 200),
            (224, 200),
            (225, 250),
            (u32::MAX, u32::MAX / 50 * 50),
        ] {
            assert_eq!(round_rtt(ms), rounded, "rtt {ms}");
        }
        for (fps, rounded) in [(0, 0), (1, 5), (2, 5), (7, 5), (8, 10), (30, 30), (62, 60)] {
            assert_eq!(round_fps(fps), rounded, "fps {fps}");
        }
        for (kbps, rounded) in [
            (0, 0),
            (49, 0),
            (50, 100),
            (949, 900),
            (950, 1000),
            (999, 1000),
            (1000, 1000),
            (1249, 1000),
            (1250, 1500),
        ] {
            assert_eq!(round_kbps(kbps), rounded, "kbps {kbps}");
        }
        for (percent, rounded) in [
            (0.0, Some(0)),
            (2.4, Some(0)),
            (2.5, Some(5)),
            (97.4, Some(95)),
            (97.5, Some(100)),
            (130.0, Some(100)),
            (-3.0, Some(0)),
            (f64::NAN, None),
            (f64::INFINITY, None),
        ] {
            assert_eq!(round_percent(percent), rounded, "percent {percent}");
        }
    }

    #[test]
    fn quality_fields_are_rounded_and_say_when_no_probe_came_back() {
        let quality = Quality {
            rtt_ms: None,
            fps: 29,
            kbps: 2_340,
            target_kbps: 4_100,
            lowered: true,
        };
        assert_eq!(
            quality.fields(),
            json!({"rtt_ms": null, "fps": 30, "kbps": 2500, "target_kbps": 4000, "lowered": true})
        );
        assert_eq!(
            Quality {
                rtt_ms: Some(33),
                ..quality
            }
            .fields()["rtt_ms"],
            30
        );
    }
}
