//! Absolute fixed-point audio sample timeline and time specifications.
//!
//! The scheduler represents musical and wall-clock time as absolute fractional
//! sample positions (decision D1). [`SamplePos`] is a fixed-point value with a
//! 32-bit fraction; [`AudioFrame`] is an integer sample frame. Musical positions
//! and time specifications are converted to a [`SamplePos`] and rounded to a
//! frame exactly once, so rounding error never accumulates across a render.
//!
//! [`TimeSpec`] is the value produced by the `seconds`, `beats`, and `ticks`
//! built-ins. `seconds` converts through the negotiated sample rate; `beats`
//! and `ticks` convert through the tempo and TPB in force at the voice's
//! activation position, which is captured once when the voice starts.

pub mod config;

pub use config::{AudioConfig, AudioConfigError, AudioResource, ResourceExhausted};

use crate::timing::{TempoMap, Ticks};

/// Number of fractional bits in a fixed-point sample position.
pub const FRACTION_BITS: u32 = 32;

/// One whole sample frame in fixed-point units (`2^32`).
pub const FRACTION_SCALE: i128 = 1 << FRACTION_BITS;

/// Microseconds in one second, the denominator shared by tempo conversion.
const MICROS_PER_SECOND: i128 = 1_000_000;

/// Errors from constructing a [`SampleTimeline`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum AudioError {
    /// The sample rate must be non-zero.
    #[error("sample rate must be non-zero")]
    ZeroSampleRate,
    /// TPB must be non-zero.
    #[error("ticks per beat must be non-zero")]
    ZeroTpb,
}

/// An integer audio sample frame on the shared timeline.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug, Default)]
pub struct AudioFrame(pub u64);

impl AudioFrame {
    /// The frame value.
    pub fn value(self) -> u64 {
        self.0
    }
}

impl std::fmt::Display for AudioFrame {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// An absolute fractional sample position, fixed-point with a 32-bit fraction.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct SamplePos(i128);

impl SamplePos {
    /// The zero position.
    pub const ZERO: SamplePos = SamplePos(0);

    /// Creates a position from a raw fixed-point value.
    pub const fn from_raw(raw: i128) -> SamplePos {
        SamplePos(raw)
    }

    /// Creates a position exactly on an integer frame.
    pub const fn from_frames(frames: AudioFrame) -> SamplePos {
        SamplePos((frames.0 as i128) << FRACTION_BITS)
    }

    /// The raw fixed-point value.
    pub const fn raw(self) -> i128 {
        self.0
    }

    /// Whether the position is exactly zero.
    pub const fn is_zero(self) -> bool {
        self.0 == 0
    }

    /// Rounds to the nearest integer frame, half away from zero.
    ///
    /// Absolute positions are non-negative, so the result is clamped at zero.
    pub fn to_frame(self) -> AudioFrame {
        let raw = self.0;
        let rounded = if raw >= 0 {
            (raw + FRACTION_SCALE / 2) >> FRACTION_BITS
        } else {
            -(((-raw) + FRACTION_SCALE / 2) >> FRACTION_BITS)
        };
        AudioFrame(rounded.max(0) as u64)
    }

    /// Saturating addition of two positions.
    pub fn saturating_add(self, other: SamplePos) -> SamplePos {
        SamplePos(self.0.saturating_add(other.0))
    }

    /// Saturating subtraction of two positions.
    pub fn saturating_sub(self, other: SamplePos) -> SamplePos {
        SamplePos(self.0.saturating_sub(other.0))
    }
}

impl std::ops::Add for SamplePos {
    type Output = SamplePos;
    fn add(self, rhs: SamplePos) -> SamplePos {
        self.saturating_add(rhs)
    }
}

impl std::ops::Sub for SamplePos {
    type Output = SamplePos;
    fn sub(self, rhs: SamplePos) -> SamplePos {
        self.saturating_sub(rhs)
    }
}

impl std::fmt::Debug for SamplePos {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let frames = self.to_frame().0;
        let fraction = self.0.rem_euclid(FRACTION_SCALE) as f64 / FRACTION_SCALE as f64;
        write!(f, "SamplePos({frames}+{fraction:.4})")
    }
}

/// The unit of a [`TimeSpec`].
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum TimeUnit {
    /// Wall-clock seconds at the negotiated sample rate.
    Seconds,
    /// Musical beats at the activation tempo.
    Beats,
    /// Musical ticks at the activation tempo and TPB.
    Ticks,
}

/// A time specification, unit-tagged and stored as fixed-point.
///
/// The magnitude is a fixed-point value with the same 32-bit fraction as
/// [`SamplePos`], so a fractional number of seconds, beats, or ticks is exact
/// once it has been captured from the source.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct TimeSpec {
    unit: TimeUnit,
    magnitude: i128,
}

impl TimeSpec {
    /// A duration in seconds.
    pub fn seconds(value: f64) -> TimeSpec {
        TimeSpec {
            unit: TimeUnit::Seconds,
            magnitude: fixed_from_f64(value),
        }
    }

    /// A duration in beats.
    pub fn beats(value: f64) -> TimeSpec {
        TimeSpec {
            unit: TimeUnit::Beats,
            magnitude: fixed_from_f64(value),
        }
    }

    /// A duration in ticks.
    pub fn ticks(value: f64) -> TimeSpec {
        TimeSpec {
            unit: TimeUnit::Ticks,
            magnitude: fixed_from_f64(value),
        }
    }

    /// A duration from a raw fixed-point magnitude in `unit`.
    pub const fn from_raw(unit: TimeUnit, magnitude: i128) -> TimeSpec {
        TimeSpec { unit, magnitude }
    }

    /// The unit.
    pub const fn unit(self) -> TimeUnit {
        self.unit
    }

    /// The raw fixed-point magnitude.
    pub const fn magnitude_raw(self) -> i128 {
        self.magnitude
    }
}

/// Converts a float to a fixed-point value, rounding half away from zero.
fn fixed_from_f64(value: f64) -> i128 {
    if !value.is_finite() {
        return 0;
    }
    let scaled = value * FRACTION_SCALE as f64;
    if scaled >= i128::MAX as f64 {
        i128::MAX
    } else if scaled <= i128::MIN as f64 {
        i128::MIN
    } else {
        scaled.round() as i128
    }
}

/// Divides, rounding half away from zero. `den` must be positive.
fn div_round(num: i128, den: i128) -> i128 {
    debug_assert!(den > 0);
    if num >= 0 {
        (num + den / 2) / den
    } else {
        -((num.saturating_neg() + den / 2) / den)
    }
}

/// A sample timeline: the negotiated sample rate, TPB, and tempo map that turn
/// musical positions and time specifications into [`SamplePos`] values.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct SampleTimeline {
    sample_rate: u32,
    tpb: u32,
    tempo: TempoMap,
}

impl SampleTimeline {
    /// Creates a timeline, rejecting a zero sample rate or TPB.
    pub fn new(sample_rate: u32, tpb: u32, tempo: TempoMap) -> Result<Self, AudioError> {
        if sample_rate == 0 {
            return Err(AudioError::ZeroSampleRate);
        }
        if tpb == 0 {
            return Err(AudioError::ZeroTpb);
        }
        Ok(SampleTimeline {
            sample_rate,
            tpb,
            tempo,
        })
    }

    /// The negotiated sample rate.
    pub fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    /// The composition's ticks per beat.
    pub fn tpb(&self) -> u32 {
        self.tpb
    }

    /// The tempo map in force.
    pub fn tempo(&self) -> &TempoMap {
        &self.tempo
    }

    /// Replaces the tempo map with a single tempo from tick 0.
    ///
    /// Reuses storage, so the audio thread can retune its timeline to a voice's
    /// activation tempo without allocating.
    pub fn set_single_tempo(&mut self, micros_per_quarter: u32) {
        self.tempo.set_single(micros_per_quarter);
    }

    /// The absolute fractional sample position of a musical tick.
    ///
    /// The tempo map is integrated over `[0, tick]` in exact integer
    /// arithmetic, so a tempo change never introduces accumulated error.
    pub fn position_at(&self, tick: Ticks) -> SamplePos {
        let weighted = self.tempo.weighted_micros(0, tick);
        let raw = div_round(
            weighted
                .saturating_mul(i128::from(self.sample_rate))
                .saturating_mul(FRACTION_SCALE),
            i128::from(self.tpb) * MICROS_PER_SECOND,
        );
        SamplePos::from_raw(raw)
    }

    /// The absolute frame of a musical tick, rounded once.
    pub fn frame_at(&self, tick: Ticks) -> AudioFrame {
        self.position_at(tick).to_frame()
    }

    /// The duration of a time specification, relative to a voice's activation.
    ///
    /// `seconds` uses the sample rate; `beats` and `ticks` use the tempo and TPB
    /// in force at `activation_tick`. The result is a fractional position that
    /// the caller rounds exactly once when the command is queued.
    pub fn duration(&self, spec: TimeSpec, activation_tick: Ticks) -> SamplePos {
        let magnitude = spec.magnitude;
        let raw = match spec.unit {
            // value seconds * sample_rate * 2^32 == magnitude * sample_rate
            TimeUnit::Seconds => magnitude.saturating_mul(i128::from(self.sample_rate)),
            TimeUnit::Beats => {
                let mpq = self.tempo.tempo_at(activation_tick);
                div_round(
                    magnitude
                        .saturating_mul(i128::from(self.sample_rate))
                        .saturating_mul(i128::from(mpq)),
                    MICROS_PER_SECOND,
                )
            }
            TimeUnit::Ticks => {
                let mpq = self.tempo.tempo_at(activation_tick);
                div_round(
                    magnitude
                        .saturating_mul(i128::from(self.sample_rate))
                        .saturating_mul(i128::from(mpq)),
                    i128::from(self.tpb) * MICROS_PER_SECOND,
                )
            }
        };
        SamplePos::from_raw(raw)
    }

    /// The duration of a time specification in whole frames, rounded once.
    pub fn duration_frames(&self, spec: TimeSpec, activation_tick: Ticks) -> AudioFrame {
        self.duration(spec, activation_tick).to_frame()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::timing::Bpm;

    fn timeline() -> SampleTimeline {
        // 48 kHz, 24 TPB, 120 BPM.
        SampleTimeline::new(48_000, 24, TempoMap::from_bpm(Bpm::from_int(120).unwrap())).unwrap()
    }

    #[test]
    fn frames_round_trip_exactly() {
        let pos = SamplePos::from_frames(AudioFrame(24000));
        assert_eq!(pos.to_frame(), AudioFrame(24000));
        assert_eq!(pos.raw(), 24000 * FRACTION_SCALE);
    }

    #[test]
    fn rounding_is_half_away_from_zero() {
        let half = SamplePos::from_raw(FRACTION_SCALE / 2);
        assert_eq!(half.to_frame(), AudioFrame(1));
        let under = SamplePos::from_raw(FRACTION_SCALE / 2 - 1);
        assert_eq!(under.to_frame(), AudioFrame(0));
        let over = SamplePos::from_raw(FRACTION_SCALE + FRACTION_SCALE / 2);
        assert_eq!(over.to_frame(), AudioFrame(2));
    }

    #[test]
    fn negative_positions_clamp_to_zero() {
        assert_eq!(
            SamplePos::from_raw(-FRACTION_SCALE).to_frame(),
            AudioFrame(0)
        );
    }

    #[test]
    fn positions_add_and_compare() {
        let a = SamplePos::from_frames(AudioFrame(100));
        let b = SamplePos::from_raw(FRACTION_SCALE / 4);
        assert!(b > SamplePos::ZERO);
        assert_eq!((a + b).to_frame(), AudioFrame(100));
        assert_eq!((a - a), SamplePos::ZERO);
    }

    #[test]
    fn zero_tick_is_the_origin() {
        let t = timeline();
        assert_eq!(t.position_at(0), SamplePos::ZERO);
        assert_eq!(t.frame_at(0), AudioFrame(0));
    }

    #[test]
    fn one_beat_is_half_a_second_at_120_bpm() {
        let t = timeline();
        // 24 ticks = one quarter note = 0.5 s = 24000 frames at 48 kHz.
        assert_eq!(t.frame_at(24), AudioFrame(24_000));
        assert_eq!(t.frame_at(48), AudioFrame(48_000));
    }

    #[test]
    fn seconds_use_the_sample_rate() {
        let t = timeline();
        assert_eq!(
            t.duration_frames(TimeSpec::seconds(0.01), 0),
            AudioFrame(480)
        );
        assert_eq!(
            t.duration_frames(TimeSpec::seconds(1.0), 0),
            AudioFrame(48_000)
        );
    }

    #[test]
    fn beats_use_the_activation_tempo() {
        let t = timeline();
        // One beat at 120 BPM is 0.5 s.
        assert_eq!(
            t.duration_frames(TimeSpec::beats(1.0), 0),
            AudioFrame(24_000)
        );
        assert_eq!(
            t.duration_frames(TimeSpec::beats(0.5), 0),
            AudioFrame(12_000)
        );
    }

    #[test]
    fn ticks_use_the_activation_tempo_and_tpb() {
        let t = timeline();
        // 24 ticks = one beat = 24000 frames; one tick = 1000 frames.
        assert_eq!(
            t.duration_frames(TimeSpec::ticks(24.0), 0),
            AudioFrame(24_000)
        );
        assert_eq!(
            t.duration_frames(TimeSpec::ticks(1.0), 0),
            AudioFrame(1_000)
        );
    }

    #[test]
    fn tempo_changes_shift_later_positions() {
        let mut tempo = TempoMap::from_bpm(Bpm::from_int(120).unwrap());
        // Double the tempo from tick 24 (240 BPM, 250000 us per quarter).
        tempo.insert(24, 250_000);
        let t = SampleTimeline::new(48_000, 24, tempo).unwrap();
        // First beat is still 0.5 s; the second is 0.25 s.
        assert_eq!(t.frame_at(24), AudioFrame(24_000));
        assert_eq!(t.frame_at(48), AudioFrame(36_000));
    }

    #[test]
    fn duration_is_captured_at_activation() {
        let mut tempo = TempoMap::from_bpm(Bpm::from_int(120).unwrap());
        tempo.insert(24, 250_000);
        let t = SampleTimeline::new(48_000, 24, tempo).unwrap();
        // A voice activated before the tempo change uses the slow tempo...
        assert_eq!(
            t.duration_frames(TimeSpec::beats(1.0), 0),
            AudioFrame(24_000)
        );
        // ...and one activated after it uses the fast tempo.
        assert_eq!(
            t.duration_frames(TimeSpec::beats(1.0), 24),
            AudioFrame(12_000)
        );
    }

    #[test]
    fn fractional_specs_round_once() {
        let t = timeline();
        // 0.5 s at 48 kHz is exactly 24000 frames.
        assert_eq!(
            t.duration_frames(TimeSpec::seconds(0.5), 0),
            AudioFrame(24_000)
        );
        // 1.5 ticks is 1500 frames exactly at 1000 frames per tick.
        assert_eq!(
            t.duration_frames(TimeSpec::ticks(1.5), 0),
            AudioFrame(1_500)
        );
    }

    #[test]
    fn rejects_zero_rate_and_tpb() {
        let tempo = TempoMap::from_bpm(Bpm::DEFAULT);
        assert_eq!(
            SampleTimeline::new(0, 24, tempo.clone()),
            Err(AudioError::ZeroSampleRate)
        );
        assert_eq!(
            SampleTimeline::new(48_000, 0, tempo),
            Err(AudioError::ZeroTpb)
        );
    }
}
