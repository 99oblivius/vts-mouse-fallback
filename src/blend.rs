//! Pure timing and blending math: when the fallback engages, how far it is blended in,
//! and what each source drives its parameter toward.

use std::collections::HashMap;

use crate::settings::{Rule, Source};

/// Found time counts double so a source that reports found even part of the time wins:
/// a flapping tracker should hand control back, never strand the model on the mouse.
const FOUND_WEIGHT: f32 = 2.0;
/// The held base closes this many time constants of its gap per ramp (~95% at 3).
const GLIDES_PER_RAMP: f64 = 3.0;
/// Fraction of the gap to a new reading closed per tick at full smoothing.
const MIN_SMOOTHING_STEP: f64 = 0.05;
const BLINK_PERIOD_S: f64 = 4.5;
const BLINK_CLOSED_S: f64 = 0.16;

/// Debounced face state. Found time counts `FOUND_WEIGHT` times and its threshold is
/// scaled to match, so continuous evidence switches after exactly the Engage or Release
/// time. Bias is clamped to the side that can still switch: evidence agreeing with the
/// current state is never banked against the next switch.
pub struct Debounce {
    pub found: bool,
    bias: f32,
}

impl Debounce {
    pub fn new(found: bool) -> Self {
        Self { found, bias: 0.0 }
    }

    /// Integrates `dt_ms` of evidence and returns whether `found` flipped.
    pub fn step(&mut self, found_now: bool, dt_ms: f32, lost_ms: u64, found_ms: u64) -> bool {
        let lost_at = -(lost_ms as f32);
        let found_at = found_ms as f32 * FOUND_WEIGHT;

        self.bias += if found_now {
            dt_ms * FOUND_WEIGHT
        } else {
            -dt_ms
        };
        self.bias = if self.found {
            self.bias.clamp(lost_at, 0.0)
        } else {
            self.bias.clamp(0.0, found_at)
        };

        let flip = if self.found {
            !found_now && self.bias <= lost_at
        } else {
            found_now && self.bias >= found_at
        };
        if flip {
            self.found = !self.found;
            self.bias = 0.0;
        }
        flip
    }
}

/// Moves the weight toward 1 while driving and toward 0 otherwise, one full ramp per
/// `ramp_ms`, so a reversal mid-ramp continues from where the weight is.
pub fn step_weight(weight: f64, driving: bool, dt_ms: f32, ramp_ms: u64) -> f64 {
    let step = f64::from(dt_ms) / ramp_ms.max(1) as f64;
    if driving {
        (weight + step).min(1.0)
    } else {
        (weight - step).max(0.0)
    }
}

/// Fraction of the gap to a new base that the held base closes in one tick.
pub fn follow(dt_ms: f32, ramp_ms: u64) -> f64 {
    1.0 - (-f64::from(dt_ms) / (ramp_ms.max(1) as f64 / GLIDES_PER_RAMP)).exp()
}

/// Moves the base an add is computed against. While `VBridger` reports the face, its value
/// is live tracking taking over, so the held base stays put: the model follows the
/// returning face with an offset the ramp fades out, instead of being pulled back to the
/// mouse for a frame and then released. While it reports no face its value is frozen,
/// and the held base glides onto it, so a refreeze after a brief flap shows no jump.
pub fn hold_base(held: f64, base: f64, face_seen: bool, follow: f64) -> f64 {
    if face_seen {
        held
    } else {
        held + (base - held) * follow
    }
}

/// Exponential smoothing of `raw` per `key`, starting from the first reading.
pub fn smooth(values: &mut HashMap<String, f64>, key: &str, raw: f64, smoothing: f64) -> f64 {
    let previous = *values.entry(key.to_owned()).or_insert(raw);
    let alpha = 1.0 - (1.0 - MIN_SMOOTHING_STEP) * smoothing.clamp(0.0, 1.0);
    let next = previous + alpha * (raw - previous);
    values.insert(key.to_owned(), next);
    next
}

/// A source reading as a 0..=1 fraction of the rule's range: mouse axes span -1..=1,
/// every other source 0..=1.
pub fn fraction(source: Source, reading: f64) -> f64 {
    if source.is_mouse() {
        f64::midpoint(reading, 1.0)
    } else {
        reading
    }
}

/// Maps a source reading onto the rule's parameter range.
pub fn target(rule: &Rule, reading: f64) -> f64 {
    rule.min + fraction(rule.source, reading) * (rule.max - rule.min)
}

/// Eye openness for a periodic blink: 1 open, dipping to 0 and back once per period.
pub fn blink(elapsed_s: f64) -> f64 {
    let phase = elapsed_s % BLINK_PERIOD_S;
    if phase < BLINK_CLOSED_S {
        1.0 - (std::f64::consts::PI * (phase / BLINK_CLOSED_S)).sin()
    } else {
        1.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ENGAGE_MS: u64 = 150;
    const RELEASE_MS: u64 = 250;

    /// Feeds `ms` of constant evidence in 10 ms ticks; returns when `found` flipped.
    fn feed(face: &mut Debounce, found_now: bool, ms: u32, lost_ms: u64) -> Option<u32> {
        (1..=ms / 10).find_map(|step| {
            face.step(found_now, 10.0, lost_ms, RELEASE_MS)
                .then_some(step * 10)
        })
    }

    #[test]
    fn debounce_switches_after_exactly_the_configured_time() {
        let mut face = Debounce::new(true);

        assert_eq!(feed(&mut face, true, 5000, ENGAGE_MS), None);
        assert_eq!(
            feed(&mut face, false, 5000, ENGAGE_MS),
            Some(ENGAGE_MS as u32),
            "a long found stretch must not delay Engage"
        );
        assert_eq!(feed(&mut face, false, 5000, ENGAGE_MS), None);
        assert_eq!(
            feed(&mut face, true, 5000, ENGAGE_MS),
            Some(RELEASE_MS as u32),
            "a long lost stretch must not delay Release"
        );

        let mut face = Debounce::new(false);
        let flapped = (0..400).any(|tick| face.step(tick % 2 == 0, 10.0, ENGAGE_MS, RELEASE_MS));
        assert!(flapped, "a tracker reporting found half the time must win");

        let mut face = Debounce::new(true);
        assert_eq!(feed(&mut face, true, 1000, 0), None);
        assert_eq!(feed(&mut face, false, 1000, 0), Some(10));
    }

    #[test]
    fn held_base_waits_for_the_face_and_otherwise_glides_within_a_ramp() {
        let (ramp, dt) = (480, 16.0);
        let follow = follow(dt, ramp);
        let one_ramp = |face_seen| {
            (0..ramp / 16).fold(0.0, |held, _| hold_base(held, 10.0, face_seen, follow))
        };

        assert_eq!(
            one_ramp(true),
            0.0,
            "the base must hold while the face is seen"
        );
        let glided = one_ramp(false);
        assert!(
            (9.5..10.0).contains(&glided),
            "one ramp must close ~95% of the gap without overshoot: {glided}"
        );
    }

    #[test]
    fn weight_moves_continuously_through_reversals() {
        let (ramp, dt) = (350, 16.0);
        let limit = f64::from(dt) / ramp as f64 + 1e-9;
        let mut weight = 0.0;

        for driving in [true, false, true, true, false, false, false] {
            for _ in 0..7 {
                let next = step_weight(weight, driving, dt, ramp);
                assert!((next - weight).abs() <= limit, "{weight} -> {next}");
                assert!((0.0..=1.0).contains(&next));
                weight = next;
            }
        }
        assert_eq!(weight, 0.0);
        assert_eq!(
            (0..30).fold(0.0, |w, _| step_weight(w, true, dt, ramp)),
            1.0
        );
    }
}
