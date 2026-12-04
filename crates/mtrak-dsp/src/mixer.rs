//! The final stereo mixer.
//!
//! Voices are summed into a stereo master with conservative fixed headroom and
//! an emergency clamp to `[-1.0, 1.0]` (decision D5). A mono graph output is
//! duplicated to both channels; a stereo output is mixed directly. Mixing
//! accumulates squared stereo energy so a voice's previous-quantum RMS can be
//! reduced once per quantum.

use crate::arena::Scratch;
use crate::graph::SignalType;
use crate::ir::OutputRef;

/// The fixed master headroom applied to every voice before summing.
pub const MASTER_HEADROOM: f32 = 0.25;

/// Sums rendered voices into a stereo master.
#[derive(Clone, Copy, Debug)]
pub struct Mixer {
    /// The per-voice gain applied before summing.
    pub headroom: f32,
}

impl Default for Mixer {
    fn default() -> Self {
        Mixer {
            headroom: MASTER_HEADROOM,
        }
    }
}

impl Mixer {
    /// Creates a mixer with the given headroom.
    pub fn new(headroom: f32) -> Self {
        Mixer { headroom }
    }

    /// Adds one voice's output to the master and returns its squared energy.
    ///
    /// `left` and `right` are the master channels; `offset..offset + count` is
    /// the part of the quantum this voice occupies.
    pub fn mix(
        &self,
        scratch: &Scratch,
        output: OutputRef,
        offset: usize,
        count: usize,
        left: &mut [f32],
        right: &mut [f32],
    ) -> f64 {
        let gain = self.headroom;
        let end = offset + count;
        let mut energy = 0.0;
        match output.ty {
            SignalType::Mono => {
                let source = scratch.buffer(output.base);
                for index in offset..end {
                    let sample = source[index] * gain;
                    left[index] += sample;
                    right[index] += sample;
                    let sample = f64::from(sample);
                    energy += sample * sample * 2.0;
                }
            }
            SignalType::Stereo => {
                let source_left = scratch.buffer(output.base);
                let source_right = scratch.buffer(output.base + 1);
                for index in offset..end {
                    let l = source_left[index] * gain;
                    let r = source_right[index] * gain;
                    left[index] += l;
                    right[index] += r;
                    let (l, r) = (f64::from(l), f64::from(r));
                    energy += l * l + r * r;
                }
            }
            SignalType::Scalar => {}
        }
        energy
    }

    /// Clamps the master to `[-1.0, 1.0]`.
    pub fn clamp(&self, left: &mut [f32], right: &mut [f32]) {
        for sample in left.iter_mut().chain(right.iter_mut()) {
            *sample = sample.clamp(-1.0, 1.0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mono_is_duplicated_to_both_channels() {
        let mut scratch = Scratch::new(1, 4);
        scratch
            .buffer_mut(0)
            .copy_from_slice(&[1.0, 0.5, -1.0, 0.0]);
        let mixer = Mixer::new(1.0);
        let mut left = [0.0; 4];
        let mut right = [0.0; 4];
        let output = OutputRef {
            base: 0,
            ty: SignalType::Mono,
        };
        let energy = mixer.mix(&scratch, output, 0, 4, &mut left, &mut right);
        assert_eq!(left, right);
        assert_eq!(left, [1.0, 0.5, -1.0, 0.0]);
        // (1^2 + 0.5^2 + 1^2) * 2 channels.
        assert!((energy - 4.5).abs() < 1e-9);
    }

    #[test]
    fn stereo_is_mixed_directly() {
        let mut scratch = Scratch::new(2, 2);
        scratch.buffer_mut(0).copy_from_slice(&[0.5, 1.0]);
        scratch.buffer_mut(1).copy_from_slice(&[-0.5, 0.25]);
        let mixer = Mixer::new(1.0);
        let mut left = [0.0; 2];
        let mut right = [0.0; 2];
        let output = OutputRef {
            base: 0,
            ty: SignalType::Stereo,
        };
        mixer.mix(&scratch, output, 0, 2, &mut left, &mut right);
        assert_eq!(left, [0.5, 1.0]);
        assert_eq!(right, [-0.5, 0.25]);
    }

    #[test]
    fn headroom_scales_and_clamp_bounds() {
        let mut scratch = Scratch::new(1, 2);
        scratch.buffer_mut(0).copy_from_slice(&[8.0, -8.0]);
        let mixer = Mixer::new(0.25);
        let mut left = [0.0; 2];
        let mut right = [0.0; 2];
        let output = OutputRef {
            base: 0,
            ty: SignalType::Mono,
        };
        mixer.mix(&scratch, output, 0, 2, &mut left, &mut right);
        assert_eq!(left, [2.0, -2.0]);
        mixer.clamp(&mut left, &mut right);
        assert_eq!(left, [1.0, -1.0]);
        assert_eq!(right, [1.0, -1.0]);
    }

    #[test]
    fn mix_honors_an_offset() {
        let mut scratch = Scratch::new(1, 4);
        scratch.buffer_mut(0).copy_from_slice(&[9.0, 9.0, 1.0, 1.0]);
        let mixer = Mixer::new(1.0);
        let mut left = [0.0; 4];
        let mut right = [0.0; 4];
        let output = OutputRef {
            base: 0,
            ty: SignalType::Mono,
        };
        mixer.mix(&scratch, output, 2, 2, &mut left, &mut right);
        assert_eq!(left, [0.0, 0.0, 1.0, 1.0]);
    }
}
