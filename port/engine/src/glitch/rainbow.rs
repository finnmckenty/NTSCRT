//! Rainbow noise: a recording made over a tape that wasn't erased. A port of
//! the Mac's RainbowNoise.swift (keep them in step; the reasoning, what was
//! measured and what was chosen are written there and in DEVELOPMENT.md).
//!
//! The old recording's color-under partly survives under the new picture's
//! FM, at the old recording's timing. One function does it: `timing`, the
//! old line timing against the new (µs) as time passes. Of a blank old
//! recording only the color burst is left, a stripe 2.5 µs wide; the carrier
//! runs at 40 cycles a line, so the timing is also the hue. Intensity adds
//! more of the old recordings as bands (vcr.wgsl's `oldBand`).

use super::receiver::{gauss, timing as T, uniform, value};
use super::tape::{TapeFormat, TapeGeometry, TapeParams};
use super::GlitchSettings;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RainbowNoise {
    /// The share of the old recordings' color-under that survives (Color).
    pub level: f32,
    /// How much of them there is, 0…1 (Intensity).
    pub amount: f32,
    /// 0 SP, 1 LP, 2 EP: a place on the tape takes two or three times as
    /// long to cross the picture at the slower speeds.
    pub speed: usize,
    pub seed: u64,
}

/// How fast the old timing slides against the new while the recording
/// deck's servos lock (µs per second, by seconds since the recording
/// started). Measured from the capture in issue #31.
const LOCK_UP: [(f64, f64); 11] = [
    (0.0, -1300.0), (0.07, -1100.0), (0.2, -270.0), (0.24, 0.0), (0.33, 1000.0), (0.47, 1000.0),
    (0.6, 500.0), (0.73, 300.0), (0.87, 90.0), (1.0, 40.0), (1.15, 0.0),
];
/// Once locked the offset drifts at about this rate, in stops and starts.
const DRIFT_RATE: f64 = 55.0;
/// And it jitters from field to field.
const JITTER_US: f64 = 0.25;

impl RainbowNoise {
    pub fn new(s: &GlitchSettings) -> Option<Self> {
        if !s.vcr() || !s.flag("rainbow_noise") {
            return None;
        }
        let level = s.get("rainbow_color").clamp(0.0, 1.0) as f32;
        let amount = s.get("rainbow_intensity").clamp(0.0, 1.0) as f32;
        if level <= 0.0 || amount <= 0.0 {
            return None;
        }
        Some(Self { level, amount, speed: TapeFormat::new(s).speed, seed: TapeParams::new(s).seed as u64 ^ 0x5241_494E })
    }

    /// Seconds a place on the tape takes to cross the picture, at SP.
    fn crossing_seconds() -> f64 {
        TapeGeometry::track_length() * TapeGeometry::angle().cos() / (TapeGeometry::advance_per_field() * T::FIELD_RATE)
    }

    fn slow(&self) -> f64 {
        (self.speed + 1) as f64
    }

    /// µs per second at `t` seconds.
    fn rate(&self, t: f64) -> f64 {
        // Each cassette's deck locks a little differently.
        let size = 0.8 + 0.4 * uniform(self.seed, 1, 0, 0);
        let pace = 0.88 + 0.24 * uniform(self.seed, 2, 0, 0);
        let ts = t / pace;
        let k = &LOCK_UP;
        let mut fast = 0.0;
        if ts < k[k.len() - 1].0 {
            let mut i = 0;
            while i + 2 < k.len() && ts >= k[i + 1].0 {
                i += 1;
            }
            let f = ((ts - k[i].0) / (k[i + 1].0 - k[i].0)).clamp(0.0, 1.0);
            fast = k[i].1 + (k[i + 1].1 - k[i].1) * f;
        }
        let settled = ((ts - 0.75) / 0.3).clamp(0.0, 1.0);
        let hunt = (1.0 + 1.7 * value(self.seed, 3, t * 1.3)).max(0.0);
        size * fast + settled * DRIFT_RATE * hunt
    }

    /// The old recording's line timing against the new, µs, `t` seconds
    /// after the recording started: the rate, summed (1 ms steps).
    pub fn timing(&self, t: f64, table: &[f64]) -> f64 {
        let x = (t * 1000.0).clamp(0.0, (table.len() - 1) as f64);
        let i = (x as usize).min(table.len() - 2);
        table[i] + (table[i + 1] - table[i]) * (x - i as f64)
    }

    /// The table, long enough for `seconds`; it grows as time passes.
    pub fn timing_table(&self, seconds: f64) -> Vec<f64> {
        // Where the old lines start is anyone's guess.
        let mut out = vec![T::LINE * uniform(self.seed, 4, 0, 0)];
        self.extend(&mut out, seconds);
        out
    }

    pub fn extend(&self, table: &mut Vec<f64>, seconds: f64) {
        let n = ((seconds + 0.1) * 1000.0) as usize + 2;
        for i in table.len()..n {
            let next = table[i - 1] + self.rate((i as f64 - 0.5) / 1000.0) / 1000.0;
            table.push(next);
        }
    }

    /// A splice in the old recording: a place on the tape where its timing
    /// jumps, so the hue steps there; it moves down the picture as the tape
    /// does. The first is the capture's; others follow, one somewhere in
    /// every five seconds of tape.
    fn splice_at(&self, n: i64) -> f64 {
        let u = uniform(self.seed, 5, n, 0);
        (if n == 0 { 0.3 + 0.6 * u } else { 5.0 * (n as f64 + u) }) * self.slow()
    }
    fn splice_jump(&self, n: i64) -> f64 {
        (0.5 + 0.4 * uniform(self.seed, 6, n, 0)) * if uniform(self.seed, 7, n, 0) < 0.5 { -1.0 } else { 1.0 }
    }

    /// One line's share of the old recording: `t` seconds after the
    /// recording started, `down` of the way down the head's sweep, in field
    /// `field`: the old timing (µs, within a line) and what survives there.
    pub fn line(&self, t: f64, down: f64, field: i64, table: &[f64]) -> (f32, f32) {
        if t < 0.0 {
            return (0.0, 0.0);
        }
        let crossing = Self::crossing_seconds() * self.slow();
        let mut tau = self.timing(t, table);
        // Every splice that has reached this far down the picture.
        let reached = t - down * crossing;
        let mut n = 0;
        while self.splice_at(n) < reached && n < 100_000 {
            tau += self.splice_jump(n);
            n += 1;
        }
        tau += JITTER_US * gauss(self.seed, 8, field, 0);
        tau -= T::LINE * (tau / T::LINE).floor();
        (tau as f32, self.level)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings(pairs: &[(&str, f64)]) -> GlitchSettings {
        let mut s = GlitchSettings::default();
        for (k, v) in pairs {
            s.values.insert(k.to_string(), *v);
        }
        s
    }

    #[test]
    fn it_needs_the_switch_the_vcr_and_both_sliders() {
        assert!(RainbowNoise::new(&settings(&[("vcr", 1.0)])).is_none());
        assert!(RainbowNoise::new(&settings(&[("rainbow_noise", 1.0)])).is_none());
        assert!(RainbowNoise::new(&settings(&[("vcr", 1.0), ("rainbow_noise", 1.0), ("rainbow_intensity", 0.0)])).is_none());
        assert!(RainbowNoise::new(&settings(&[("vcr", 1.0), ("rainbow_noise", 1.0), ("rainbow_color", 0.0)])).is_none());
        let on = RainbowNoise::new(&settings(&[("vcr", 1.0), ("rainbow_noise", 1.0)])).unwrap();
        assert_eq!((on.level, on.amount, on.speed), (0.5, 0.5, 0));
    }

    /// It races while the deck locks, then drifts for as long as it is on,
    /// and a table grown later is the table made long at once.
    #[test]
    fn the_timing_races_then_drifts_without_end() {
        let n = RainbowNoise::new(&settings(&[("vcr", 1.0), ("rainbow_noise", 1.0)])).unwrap();
        let long = n.timing_table(90.0);
        let mut grown = n.timing_table(30.0);
        n.extend(&mut grown, 90.0);
        assert_eq!(long, grown);
        let at = |t: f64| n.timing(t, &long);
        assert!((at(0.2) - at(0.0)).abs() > 80.0);
        for t in [5.0, 30.0, 60.0, 80.0] {
            let d = at(t + 5.0) - at(t);
            assert!(d > 100.0 && d < 600.0, "{t}: {d}");
        }
        let (shift, level) = n.line(61.0, 0.5, 3, &long);
        assert!((0.0..T::LINE as f32).contains(&shift));
        assert_eq!(level, 0.5);
    }
}
