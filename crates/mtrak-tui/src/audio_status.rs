//! A snapshot of the live audio runtime.
//!
//! The REPL and any other diagnostic surface read this to answer "is there a
//! backend, what is the clock doing, which graphs are loaded, and are there
//! faults?" without touching the real-time path. Every field is a plain value,
//! so callers do not need to depend on `mtrak-output` or `mtrak-dsp`.

/// One loaded graph in the current DSP runtime.
#[derive(Clone, Debug, PartialEq)]
pub struct GraphStatus {
    /// The graph's handle id within the runtime.
    pub id: u32,
    /// The size of the voice pool (`1` for a plain graph).
    pub voices: usize,
    /// The voice-stealing mode (`oldest`, `quietest`, `reject`).
    pub mode: &'static str,
    /// Whether the graph owns a voice pool.
    pub polyphonic: bool,
    /// The declared input names, indexed by slot.
    pub inputs: Vec<String>,
    /// The number of audio instructions in the compiled program.
    pub operations: usize,
    /// The number of mono scratch buffers the graph needs.
    pub mono_buffers: u16,
    /// The number of per-voice persistent-state words the graph needs.
    pub state_words: u16,
}

/// A raised fault, named for machines and humans.
#[derive(Clone, Debug, PartialEq)]
pub struct FaultInfo {
    /// The stable kebab-case name.
    pub kind: &'static str,
    /// The human-readable message.
    pub message: &'static str,
}

/// A snapshot of the audio runtime and DSP graphs.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct AudioStatus {
    /// Whether an audio backend is attached.
    pub connected: bool,
    /// The frame at which the next quantum begins.
    pub frames: u64,
    /// The current quantum size in frames.
    pub quantum: usize,
    /// The negotiated sample rate.
    pub rate: u32,
    /// The peak sample magnitude of the last rendered quantum (`0.0`–`1.0`).
    pub peak: f32,
    /// The command-queue capacity.
    pub queue_capacity: usize,
    /// The command-queue slots in use.
    pub queue_used: usize,
    /// Prepared runtime versions waiting to be reclaimed.
    pub retired_versions: usize,
    /// The faults currently set (not consumed).
    pub faults: Vec<FaultInfo>,
    /// The DSP runtime version the playback side is driving.
    pub runtime_version: u32,
    /// The graphs in that runtime.
    pub graphs: Vec<GraphStatus>,
}

impl AudioStatus {
    /// The stable kind names of the raised faults.
    pub fn fault_kinds(&self) -> Vec<&'static str> {
        self.faults.iter().map(|fault| fault.kind).collect()
    }
}
