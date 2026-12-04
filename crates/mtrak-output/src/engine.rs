//! The allocation-free audio process callback.
//!
//! The callback consumes the command queue, applies each command at its frame
//! offset within the quantum, renders and mixes voices, writes external MIDI,
//! and publishes real-time faults atomically (decisions D5, D13). It never
//! executes Fennel, allocates, blocks on locks, or touches the filesystem.
//!
//! Runtime reload uses a bounded, lock-free handoff: the control side builds a
//! prepared version (its voice pools and arena) and parks it in an inbox; the
//! audio thread adopts it at a quantum boundary. Superseded versions keep
//! rendering their already-active voices until those finish, so a reload never
//! cuts a sounding voice; the drained state is handed back to the control side
//! to drop (decisions D8, D13).

use std::sync::Arc;

use mtrak_core::audio::{AudioFrame, SampleTimeline};
use mtrak_core::timing::{Bpm, TempoMap};
use mtrak_dsp::{
    Command, CommandReceiver, Mixer, Poly, Runtime, RuntimeError, Scratch, VoiceCommand,
};

use crate::clock::SharedClock;
use crate::fault::{Fault, Faults};
use crate::midi::{MidiError, MidiPort};

/// How many prepared runtime versions may be in flight between the control and
/// audio threads.
const HANDOFF_CAPACITY: usize = 4;

/// The audio-thread-owned execution state for one runtime version.
///
/// It is prepared entirely on the control side (pools, arena), so adopting it on
/// the audio thread only moves ownership.
struct PreparedState {
    runtime: Arc<Runtime>,
    pools: Vec<Poly>,
    scratch: Scratch,
    /// Set once a newer version has been adopted; the state is retired when its
    /// last voice finishes.
    draining: bool,
}

impl PreparedState {
    fn build(runtime: Arc<Runtime>, block_size: usize) -> PreparedState {
        let pools = runtime
            .graphs()
            .iter()
            .map(|graph| Poly::new(graph.compiled().clone(), graph.voices(), graph.mode()))
            .collect();
        let scratch = Scratch::new(runtime.buffer_usage(), block_size);
        PreparedState {
            runtime,
            pools,
            scratch,
            draining: false,
        }
    }

    fn version(&self) -> u32 {
        self.runtime.version()
    }

    fn active(&self) -> usize {
        self.pools.iter().map(Poly::active).sum()
    }
}

/// The control-side half of the runtime handoff.
///
/// `send` builds a prepared version off the audio thread and parks it in the
/// inbox; `collect` drops retired versions on the control thread. Neither side
/// allocates, locks, or frees on the audio thread.
pub struct RuntimePublisher {
    block_size: usize,
    inbox: rtrb::Producer<PreparedState>,
    retire: rtrb::Consumer<PreparedState>,
}

impl RuntimePublisher {
    /// The number of versions the audio thread may have outstanding.
    pub fn capacity(&self) -> usize {
        self.inbox.buffer().capacity()
    }

    /// Hands a prepared runtime version to the audio thread.
    ///
    /// Returns [`RuntimeError::Busy`] when the audio thread has not yet adopted
    /// earlier versions.
    pub fn send(&mut self, runtime: Arc<Runtime>) -> Result<(), RuntimeError> {
        let state = PreparedState::build(runtime, self.block_size);
        self.inbox.push(state).map_err(|_| RuntimeError::Busy)
    }

    /// Drops retired versions on the control thread, returning how many.
    pub fn collect(&mut self) -> usize {
        let mut dropped = 0;
        while self.retire.pop().is_ok() {
            dropped += 1;
        }
        dropped
    }
}

/// The audio-thread state that renders live runtime versions.
pub struct AudioEngine {
    /// The live versions, oldest first; the last is current.
    states: Vec<PreparedState>,
    /// Drained versions parked until there is room in the retire ring.
    pending_retire: Vec<PreparedState>,
    inbox: rtrb::Consumer<PreparedState>,
    retire: rtrb::Producer<PreparedState>,
    queue: CommandReceiver,
    midi: Box<dyn MidiPort>,
    mixer: Mixer,
    timeline: SampleTimeline,
    sample_rate: u32,
    block_size: usize,
    block_start: AudioFrame,
    faults: Arc<Faults>,
    clock: Option<Arc<SharedClock>>,
}

impl AudioEngine {
    /// Creates an engine with no adopted runtime, plus its control-side
    /// [`RuntimePublisher`].
    ///
    /// `block_size` is the largest quantum the backend will ask for; it sizes
    /// the preallocated scratch and master buffers.
    pub fn new(
        sample_rate: u32,
        tpb: u32,
        block_size: usize,
        queue: CommandReceiver,
        midi: Box<dyn MidiPort>,
        faults: Arc<Faults>,
    ) -> (AudioEngine, RuntimePublisher) {
        let block_size = block_size.max(1);
        let timeline = SampleTimeline::new(
            sample_rate,
            tpb,
            TempoMap::new(Bpm::DEFAULT.micros_per_quarter()),
        )
        .expect("a valid sample timeline");
        let (inbox, inbox_rx) = rtrb::RingBuffer::new(HANDOFF_CAPACITY);
        let (retire, retire_rx) = rtrb::RingBuffer::new(HANDOFF_CAPACITY);
        let engine = AudioEngine {
            states: Vec::new(),
            pending_retire: Vec::new(),
            inbox: inbox_rx,
            retire,
            queue,
            midi,
            mixer: Mixer::default(),
            timeline,
            sample_rate,
            block_size,
            block_start: AudioFrame(0),
            faults,
            clock: None,
        };
        let publisher = RuntimePublisher {
            block_size,
            inbox,
            retire: retire_rx,
        };
        (engine, publisher)
    }

    /// Publishes each processed quantum to `clock`.
    pub fn set_clock(&mut self, clock: Arc<SharedClock>) {
        self.clock = Some(clock);
    }

    /// The negotiated sample rate.
    pub fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    /// The largest supported quantum.
    pub fn block_size(&self) -> usize {
        self.block_size
    }

    /// The frame at which the next quantum begins.
    pub fn block_start(&self) -> AudioFrame {
        self.block_start
    }

    /// The current (newest) runtime version, if any.
    pub fn runtime_version(&self) -> Option<u32> {
        self.states.last().map(|state| state.version())
    }

    /// The number of runtime versions still rendering.
    pub fn live_versions(&self) -> usize {
        self.states.len()
    }

    /// The most urgent pending fault.
    pub fn fault(&self) -> Option<Fault> {
        self.faults.peek()
    }

    /// The shared real-time fault record.
    pub fn faults(&self) -> &Faults {
        &self.faults
    }

    /// Renders one quantum and applies every command due within it.
    ///
    /// This is the real-time path: it must not allocate.
    pub fn process(&mut self, nframes: usize, left: &mut [f32], right: &mut [f32]) {
        self.adopt_pending();
        let nframes = nframes
            .min(self.block_size)
            .min(left.len())
            .min(right.len());
        left[..nframes].fill(0.0);
        right[..nframes].fill(0.0);

        let block_start = self.block_start.value();
        let block_end = block_start.saturating_add(nframes as u64);
        while let Some(at) = self.queue.peek().map(|command| command.at.value()) {
            if at >= block_end {
                break;
            }
            let command = self.queue.pop().expect("peeked command");
            let offset = (at.saturating_sub(block_start) as usize).min(nframes.saturating_sub(1));
            self.apply(command.command, offset);
        }

        self.render_states(nframes, left, right);
        self.collect_drained();
        self.mixer
            .clamp(&mut left[..nframes], &mut right[..nframes]);
        self.block_start = AudioFrame(block_end);
        if let Some(clock) = self.clock.as_ref() {
            clock.set_quantum(nframes);
            clock.publish_peak(block_peak(&left[..nframes], &right[..nframes]));
            clock.publish(self.block_start);
        }
    }

    fn render_states(&mut self, nframes: usize, left: &mut [f32], right: &mut [f32]) {
        let sample_rate = f64::from(self.sample_rate);
        let mixer = self.mixer;
        for state in &mut self.states {
            let PreparedState { pools, scratch, .. } = state;
            for pool in pools.iter_mut() {
                pool.render_quantum(scratch, sample_rate, nframes, &mixer, left, right);
            }
        }
    }

    /// Adopts every pending version at a quantum boundary.
    fn adopt_pending(&mut self) {
        while let Ok(pending) = self.inbox.pop() {
            for state in &mut self.states {
                state.draining = true;
            }
            self.states.push(pending);
        }
    }

    /// Hands drained, superseded versions back to the control side.
    fn collect_drained(&mut self) {
        let mut index = 0;
        while index + 1 < self.states.len() {
            if self.states[index].draining && self.states[index].active() == 0 {
                let state = self.states.remove(index);
                self.pending_retire.push(state);
            } else {
                index += 1;
            }
        }
        self.flush_pending_retire();
    }

    fn flush_pending_retire(&mut self) {
        while let Some(state) = self.pending_retire.pop() {
            match self.retire.push(state) {
                Ok(()) => {}
                Err(rtrb::PushError::Full(state)) => {
                    self.pending_retire.push(state);
                    break;
                }
            }
        }
    }

    fn apply(&mut self, command: Command, offset: usize) {
        match command {
            Command::Voice(voice) => self.start_voice(voice, offset),
            Command::Midi(midi) => {
                if let Err(error) = self.midi.send(midi.as_bytes(), offset) {
                    let fault = match error {
                        MidiError::Overflow | MidiError::BufferTooSmall => Fault::MidiOverflow,
                        MidiError::Send(_) | MidiError::TooLong(_) => Fault::MidiOutput,
                    };
                    self.faults.raise(fault);
                }
            }
        }
    }

    fn start_voice(&mut self, voice: VoiceCommand, offset: usize) {
        let current = self.states.last().map(|state| state.version());
        let Some(current) = current else {
            return;
        };
        let Some(index) = self
            .states
            .iter()
            .position(|state| state.version() == voice.graph.version)
        else {
            // A command for a version that was already retired is stale, not an
            // error; only an unknown current/future version is a misuse.
            if voice.graph.version >= current {
                self.faults.raise(Fault::UnknownGraph);
            }
            return;
        };
        if self.states[index].runtime.graph(voice.graph.id).is_none() {
            self.faults.raise(Fault::UnknownGraph);
            return;
        }
        // Retune to the activation tempo so beats/ticks durations are captured
        // against the tempo the playback thread scheduled the voice with.
        self.timeline.set_single_tempo(voice.tempo_micros);
        let inputs = &voice.inputs[..voice.input_count as usize];
        if let Some(pool) = self.states[index].pools.get_mut(voice.graph.id as usize) {
            pool.start(inputs, &self.timeline, offset);
        }
    }
}

/// The largest absolute sample across both channels of a rendered block.
///
/// Used to publish a level meter from the real-time callback without a lock.
fn block_peak(left: &[f32], right: &[f32]) -> f32 {
    left.iter()
        .chain(right.iter())
        .fold(0.0f32, |peak, sample| peak.max(sample.abs()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::midi::{NullMidi, RecordingMidi};
    use mtrak_dsp::{
        command_queue, compile, CommandSender, GraphBuilder, GraphHandle, GraphRuntime,
        MidiCommand, TimedCommand,
    };

    const QUANTUM: usize = 64;

    fn sine_runtime(version: u32) -> Arc<Runtime> {
        let mut builder = GraphBuilder::standard();
        let freq = builder.input("freq");
        let out = builder.sine(freq).unwrap();
        let compiled = Arc::new(compile(&builder.finish(out).unwrap()).unwrap());
        Arc::new(Runtime::new(version, vec![GraphRuntime::single(compiled)]))
    }

    fn voice(version: u32, id: u32, at: u64, freq: f64) -> TimedCommand {
        TimedCommand::new(
            AudioFrame(at),
            Command::Voice(
                VoiceCommand::new(GraphHandle::new(version, id), &[freq], 500_000).unwrap(),
            ),
        )
    }

    fn midi(at: u64, bytes: &[u8]) -> TimedCommand {
        TimedCommand::new(
            AudioFrame(at),
            Command::Midi(MidiCommand::new(bytes).unwrap()),
        )
    }

    fn engine(
        midi: Box<dyn MidiPort>,
        faults: Arc<Faults>,
    ) -> (AudioEngine, RuntimePublisher, CommandSender) {
        let (sender, receiver) = command_queue(16);
        let (engine, publisher) = AudioEngine::new(48_000, 24, QUANTUM, receiver, midi, faults);
        (engine, publisher, sender)
    }

    #[test]
    fn applies_a_voice_at_its_frame_offset() {
        let (mut engine, mut publisher, mut sender) =
            engine(Box::new(NullMidi), Arc::new(Faults::new()));
        publisher.send(sine_runtime(0)).unwrap();
        sender.push(voice(0, 0, 8, 440.0)).unwrap();

        let mut left = vec![0.0; QUANTUM];
        let mut right = vec![0.0; QUANTUM];
        engine.process(QUANTUM, &mut left, &mut right);

        // Silent before the activation frame, sounding after.
        assert!(left[..8].iter().all(|sample| *sample == 0.0));
        assert!(left[8..].iter().any(|sample| *sample != 0.0));
        assert_eq!(left, right);
        assert_eq!(engine.runtime_version(), Some(0));
    }

    #[test]
    fn publishes_the_rendered_block_peak() {
        let clock = Arc::new(SharedClock::new(48_000, QUANTUM));
        let (mut engine, mut publisher, mut sender) =
            engine(Box::new(NullMidi), Arc::new(Faults::new()));
        engine.set_clock(clock.clone());
        publisher.send(sine_runtime(0)).unwrap();

        let mut left = vec![0.0; QUANTUM];
        let mut right = vec![0.0; QUANTUM];
        // Silence before any voice has started.
        engine.process(QUANTUM, &mut left, &mut right);
        assert_eq!(clock.peak(), 0.0);

        sender.push(voice(0, 0, 0, 440.0)).unwrap();
        engine.process(QUANTUM, &mut left, &mut right);
        assert!(clock.peak() > 0.0);
        assert!(clock.peak() <= 1.0);
    }

    #[test]
    fn writes_midi_at_its_frame_offset() {
        let midi_port = RecordingMidi::new();
        let handle = midi_port.clone();
        let (mut engine, mut publisher, mut sender) =
            engine(Box::new(midi_port), Arc::new(Faults::new()));
        publisher.send(sine_runtime(0)).unwrap();
        sender.push(midi(3, &[0x90, 60, 100])).unwrap();

        let mut left = vec![0.0; QUANTUM];
        let mut right = vec![0.0; QUANTUM];
        engine.process(QUANTUM, &mut left, &mut right);
        assert_eq!(handle.sent(), vec![(3, vec![0x90, 60, 100])]);
    }

    #[test]
    fn command_beyond_the_quantum_is_deferred() {
        let midi_port = RecordingMidi::new();
        let handle = midi_port.clone();
        let (mut engine, mut publisher, mut sender) =
            engine(Box::new(midi_port), Arc::new(Faults::new()));
        publisher.send(sine_runtime(0)).unwrap();
        sender
            .push(midi(QUANTUM as u64 + 4, &[0x90, 60, 100]))
            .unwrap();

        let mut left = vec![0.0; QUANTUM];
        let mut right = vec![0.0; QUANTUM];
        engine.process(QUANTUM, &mut left, &mut right);
        assert!(handle.sent().is_empty());
        engine.process(QUANTUM, &mut left, &mut right);
        // It lands 4 frames into the next quantum.
        assert_eq!(handle.sent(), vec![(4, vec![0x90, 60, 100])]);
        assert_eq!(engine.block_start(), AudioFrame((2 * QUANTUM) as u64));
    }

    #[test]
    fn mono_output_is_duplicated_and_bounded() {
        let (mut engine, mut publisher, mut sender) =
            engine(Box::new(NullMidi), Arc::new(Faults::new()));
        publisher.send(sine_runtime(0)).unwrap();
        sender.push(voice(0, 0, 0, 440.0)).unwrap();

        let mut left = vec![0.0; QUANTUM];
        let mut right = vec![0.0; QUANTUM];
        engine.process(QUANTUM, &mut left, &mut right);
        assert_eq!(left, right);
        assert!(left.iter().all(|sample| sample.abs() <= 1.0));
        // The fixed headroom is applied before summing.
        assert!(left.iter().all(|sample| sample.abs() <= 0.25 + 1e-6));
    }

    #[test]
    fn an_unknown_graph_raises_a_fault() {
        let faults = Arc::new(Faults::new());
        let (mut engine, mut publisher, mut sender) = engine(Box::new(NullMidi), faults.clone());
        publisher.send(sine_runtime(0)).unwrap();
        // A command for version 1, which the adopted version-0 runtime lacks.
        sender.push(voice(1, 0, 0, 440.0)).unwrap();
        let mut left = vec![0.0; QUANTUM];
        let mut right = vec![0.0; QUANTUM];
        engine.process(QUANTUM, &mut left, &mut right);
        assert_eq!(faults.peek(), Some(Fault::UnknownGraph));
    }

    #[test]
    fn a_midi_overflow_raises_a_fault() {
        use crate::midi::FailingMidi;
        let faults = Arc::new(Faults::new());
        let (mut engine, mut publisher, mut sender) =
            engine(Box::new(FailingMidi::overflow()), faults.clone());
        publisher.send(sine_runtime(0)).unwrap();
        sender.push(midi(0, &[0x90, 60, 100])).unwrap();
        let mut left = vec![0.0; QUANTUM];
        let mut right = vec![0.0; QUANTUM];
        engine.process(QUANTUM, &mut left, &mut right);
        assert_eq!(faults.peek(), Some(Fault::MidiOverflow));
    }

    #[test]
    fn an_active_voice_survives_a_reload() {
        let faults = Arc::new(Faults::new());
        let (mut engine, mut publisher, mut sender) = engine(Box::new(NullMidi), faults.clone());
        publisher.send(sine_runtime(0)).unwrap();
        // Start a long, still-sounding voice on version 0.
        sender.push(voice(0, 0, 0, 440.0)).unwrap();
        let mut left = vec![0.0; QUANTUM];
        let mut right = vec![0.0; QUANTUM];
        engine.process(QUANTUM, &mut left, &mut right);
        assert!(left.iter().any(|sample| *sample != 0.0));

        // Adopt version 1: the old version keeps rendering its voice.
        publisher.send(sine_runtime(1)).unwrap();
        engine.process(QUANTUM, &mut left, &mut right);
        assert_eq!(engine.runtime_version(), Some(1));
        assert_eq!(engine.live_versions(), 2);
        assert!(left.iter().any(|sample| *sample != 0.0));
        assert!(!faults.is_set());
        // The drained version is only reclaimed once its voice finishes.
        assert_eq!(publisher.collect(), 0);
    }

    #[test]
    fn a_stale_voice_command_is_ignored_after_reload() {
        let faults = Arc::new(Faults::new());
        let (mut engine, mut publisher, mut sender) = engine(Box::new(NullMidi), faults.clone());
        publisher.send(sine_runtime(1)).unwrap();
        let mut left = vec![0.0; QUANTUM];
        let mut right = vec![0.0; QUANTUM];
        engine.process(QUANTUM, &mut left, &mut right);
        assert_eq!(engine.runtime_version(), Some(1));

        // A version-0 command arrives after version 1 is current: stale, so it
        // is dropped rather than faulting.
        sender.push(voice(0, 0, 0, 440.0)).unwrap();
        engine.process(QUANTUM, &mut left, &mut right);
        assert!(!faults.is_set());
        assert!(left.iter().all(|sample| *sample == 0.0));
    }

    #[test]
    fn process_does_not_allocate() {
        let (mut engine, mut publisher, mut sender) =
            engine(Box::new(NullMidi), Arc::new(Faults::new()));
        publisher.send(sine_runtime(0)).unwrap();
        let mut left = vec![0.0; QUANTUM];
        let mut right = vec![0.0; QUANTUM];
        // Warm up any lazy initialization before measuring.
        sender.push(voice(0, 0, 0, 440.0)).unwrap();
        engine.process(QUANTUM, &mut left, &mut right);
        engine.process(QUANTUM, &mut left, &mut right);

        // A reload queued mid-stream must not allocate on the audio thread.
        publisher.send(sine_runtime(1)).unwrap();
        sender.push(voice(1, 0, 4, 330.0)).unwrap();
        let info = allocation_counter::measure(|| {
            engine.process(QUANTUM, &mut left, &mut right);
        });
        assert_eq!(info.count_total, 0, "the audio path allocated: {info:?}");
    }
}
