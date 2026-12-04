//! A preallocated mono channel scratch arena.
//!
//! A compiled graph declares how many mono channel buffers it needs
//! ([`CompiledGraph::mono_buffers`](crate::CompiledGraph::mono_buffers)). The
//! arena reserves them once, off the audio thread, so block execution never
//! allocates. Buffers are indexed by their base; a stereo value occupies two
//! consecutive buffers.

/// A fixed-size arena of mono channel buffers, each one block long.
#[derive(Clone, Debug)]
pub struct Scratch {
    block_size: usize,
    mono_buffers: usize,
    data: Vec<f32>,
}

impl Scratch {
    /// Allocates `mono_buffers` buffers of `block_size` frames, zeroed.
    pub fn new(mono_buffers: usize, block_size: usize) -> Self {
        Scratch {
            block_size,
            mono_buffers,
            data: vec![0.0; mono_buffers * block_size],
        }
    }

    /// The number of mono channel buffers.
    pub fn mono_buffers(&self) -> usize {
        self.mono_buffers
    }

    /// The block size in frames.
    pub fn block_size(&self) -> usize {
        self.block_size
    }

    /// An immutable view of one buffer.
    pub fn buffer(&self, base: u16) -> &[f32] {
        let start = base as usize * self.block_size;
        &self.data[start..start + self.block_size]
    }

    /// A mutable view of one buffer.
    pub fn buffer_mut(&mut self, base: u16) -> &mut [f32] {
        let start = base as usize * self.block_size;
        &mut self.data[start..start + self.block_size]
    }

    /// Copies one buffer over another. The two bases must differ.
    pub fn copy(&mut self, src: u16, dst: u16) {
        assert_ne!(src, dst, "copy source and destination must differ");
        let src = src as usize * self.block_size;
        let dst = dst as usize * self.block_size;
        self.data.copy_within(src..src + self.block_size, dst);
    }

    /// Borrows one buffer immutably and another mutably at once.
    ///
    /// The two bases must differ; because a live operand is never the output of
    /// the instruction reading it, the compiler guarantees this.
    pub fn read_write(&mut self, src: u16, dst: u16) -> (&[f32], &mut [f32]) {
        assert_ne!(src, dst, "read and write buffers must differ");
        let block = self.block_size;
        if src < dst {
            let (low, high) = self.data.split_at_mut(dst as usize * block);
            let src = &low[src as usize * block..][..block];
            let dst = &mut high[..block];
            (src, dst)
        } else {
            let (low, high) = self.data.split_at_mut(src as usize * block);
            let dst = &mut low[dst as usize * block..][..block];
            let src = &high[..block];
            (src, dst)
        }
    }

    /// Zeroes every buffer.
    pub fn clear(&mut self) {
        self.data.fill(0.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn buffers_are_independent() {
        let mut scratch = Scratch::new(2, 4);
        scratch.buffer_mut(0).copy_from_slice(&[1.0, 2.0, 3.0, 4.0]);
        scratch.buffer_mut(1).copy_from_slice(&[5.0, 6.0, 7.0, 8.0]);
        assert_eq!(scratch.buffer(0), &[1.0, 2.0, 3.0, 4.0]);
        assert_eq!(scratch.buffer(1), &[5.0, 6.0, 7.0, 8.0]);
    }

    #[test]
    fn read_write_borrows_disjoint_buffers() {
        let mut scratch = Scratch::new(3, 2);
        scratch.buffer_mut(0).copy_from_slice(&[1.0, 2.0]);
        scratch.buffer_mut(2).copy_from_slice(&[10.0, 20.0]);
        let (src, dst) = scratch.read_write(0, 2);
        assert_eq!(src, &[1.0, 2.0]);
        dst[0] = src[0] + 1.0;
        assert_eq!(scratch.buffer(2), &[2.0, 20.0]);
    }

    #[test]
    fn copy_moves_a_whole_buffer() {
        let mut scratch = Scratch::new(2, 3);
        scratch.buffer_mut(0).copy_from_slice(&[1.0, 2.0, 3.0]);
        scratch.copy(0, 1);
        assert_eq!(scratch.buffer(1), &[1.0, 2.0, 3.0]);
    }

    #[test]
    fn clear_zeroes_everything() {
        let mut scratch = Scratch::new(2, 2);
        scratch.buffer_mut(0).fill(1.0);
        scratch.buffer_mut(1).fill(1.0);
        scratch.clear();
        assert_eq!(scratch.buffer(0), &[0.0, 0.0]);
        assert_eq!(scratch.buffer(1), &[0.0, 0.0]);
    }
}
