//! The control-side handle to a running audio output.
//!
//! [`AudioControl`] bundles everything the playback/control thread needs to
//! drive the audio thread: the bounded command queue producer, the shared audio
//! clock, the real-time fault record, and the runtime-version handoff. The
//! matching [`AudioEngine`] is moved onto the audio thread.

use std::sync::Arc;

use mtrak_core::audio::{AudioFrame, ResourceExhausted};
use mtrak_core::event::Event;
use mtrak_dsp::{
    command_queue, Command, CommandReceiver, CommandSender, MidiCommand, Runtime, RuntimeError,
    RuntimeManager, TimedCommand,
};

use crate::backend::OutputNode;
use crate::clock::SharedClock;
use crate::engine::{AudioEngine, RuntimePublisher};
use crate::fault::{Fault, Faults};
use crate::midi::MidiPort;

/// The control/playback side of the audio output boundary.
pub struct AudioControl {
    manager: RuntimeManager,
    publisher: RuntimePublisher,
    sender: CommandSender,
    clock: Arc<SharedClock>,
    faults: Arc<Faults>,
}

impl AudioControl {
    /// The shared audio clock, as a fresh reference.
    pub fn clock(&self) -> Arc<SharedClock> {
        self.clock.clone()
    }

    /// The shared real-time fault record.
    pub fn faults(&self) -> &Faults {
        &self.faults
    }

    /// The shared real-time fault record, as a fresh handle.
    pub fn faults_handle(&self) -> Arc<Faults> {
        self.faults.clone()
    }

    /// The command-queue capacity in commands.
    pub fn queue_capacity(&self) -> usize {
        self.sender.capacity()
    }

    /// The runtime version the audio thread is currently using.
    ///
    /// This is the authoritative answer to "which graphs can a trigger name?":
    /// the host may hold a newer build that has not been handed over yet.
    pub fn current_runtime(&self) -> Option<Arc<Runtime>> {
        self.manager.current()
    }

    /// Queues a timestamped command for the audio thread.
    pub fn push(&mut self, command: TimedCommand) -> Result<(), ResourceExhausted> {
        self.sender.push(command)
    }

    /// Queues an external MIDI event at the current audio frame.
    ///
    /// Audition and panic events use this; rendered playback events use
    /// [`AudioControl::push_midi`] with their own frame.
    pub fn send_midi(&mut self, event: &Event) {
        self.push_midi(event, self.clock.now_frames());
    }

    /// Queues an external MIDI event at `at`.
    ///
    /// Events that have no faithful live representation are dropped.
    pub fn push_midi(&mut self, event: &Event, at: AudioFrame) {
        let Ok(bytes) = event.to_midi_bytes() else {
            return;
        };
        let Ok(command) = MidiCommand::new(&bytes) else {
            return;
        };
        let _ = self
            .sender
            .push(TimedCommand::new(at, Command::Midi(command)));
    }

    /// Publishes a new runtime version to the audio thread.
    ///
    /// The buffer budget is enforced first, so a rejected publication leaves the
    /// active runtime untouched.
    pub fn publish(&mut self, runtime: Runtime) -> Result<(), RuntimeError> {
        let runtime = self.manager.publish(runtime)?;
        self.publisher.send(runtime)
    }

    /// The buffers currently reserved by published and retired versions.
    pub fn buffers_used(&self) -> usize {
        self.manager.used()
    }

    /// Changes the live buffer budget (`:audio-buffers`).
    pub fn set_buffer_budget(&mut self, budget: usize) -> Result<(), RuntimeError> {
        self.manager.set_budget(budget)
    }

    /// The number of retired runtime versions still retained.
    pub fn retired_versions(&self) -> usize {
        self.manager.retired_count()
    }

    /// Drops retired versions the audio thread has released.
    pub fn collect(&mut self) {
        self.publisher.collect();
        self.manager.collect();
    }

    /// Removes and returns the most urgent pending fault, if any.
    pub fn take_fault(&self) -> Option<Fault> {
        self.faults.take()
    }

    /// Whether any fault is currently set.
    pub fn has_fault(&self) -> bool {
        self.faults.is_set()
    }
}

/// Creates a connected control-side handle and audio-thread engine.
///
/// The caller moves the [`AudioEngine`] onto the audio thread (the native
/// PipeWire callback or the fake backend) and keeps the [`AudioControl`].
pub fn audio_channels(
    sample_rate: u32,
    tpb: u32,
    block_size: usize,
    queue_capacity: usize,
    buffer_budget: usize,
    midi: Box<dyn MidiPort>,
) -> (AudioControl, AudioEngine) {
    let (sender, receiver) = command_queue(queue_capacity);
    let clock = Arc::new(SharedClock::new(sample_rate, block_size));
    let faults = Arc::new(Faults::new());
    let (mut engine, publisher) =
        AudioEngine::new(sample_rate, tpb, block_size, receiver, midi, faults.clone());
    engine.set_clock(clock.clone());
    let control = AudioControl {
        manager: RuntimeManager::new(buffer_budget),
        publisher,
        sender,
        clock,
        faults,
    };
    (control, engine)
}

/// A convenience alias for the receiving half of the command queue.
pub type ControlReceiver = CommandReceiver;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::OutputNode;
    use crate::midi::NullMidi;
    use mtrak_dsp::{compile, GraphBuilder, GraphRuntime};

    fn runtime(version: u32) -> Runtime {
        let mut builder = GraphBuilder::standard();
        let freq = builder.input("freq");
        let out = builder.sine(freq).unwrap();
        let compiled = Arc::new(compile(&builder.finish(out).unwrap()).unwrap());
        Runtime::new(version, vec![GraphRuntime::single(compiled)])
    }

    #[test]
    fn publishing_within_budget_reaches_the_audio_thread() {
        let (mut control, mut engine) = audio_channels(48_000, 24, 64, 16, 8, Box::new(NullMidi));
        control.publish(runtime(0)).unwrap();
        let mut left = vec![0.0; 64];
        let mut right = vec![0.0; 64];
        engine.process(64, &mut left, &mut right);
        assert_eq!(engine.runtime_version(), Some(0));
        assert!(control.buffers_used() > 0);
    }

    #[test]
    fn a_second_version_is_retired_after_it_is_adopted() {
        let (mut control, mut engine) = audio_channels(48_000, 24, 64, 16, 16, Box::new(NullMidi));
        control.publish(runtime(0)).unwrap();
        let mut left = vec![0.0; 64];
        let mut right = vec![0.0; 64];
        engine.process(64, &mut left, &mut right);
        control.publish(runtime(1)).unwrap();
        engine.process(64, &mut left, &mut right);
        assert_eq!(engine.runtime_version(), Some(1));
        assert_eq!(control.retired_versions(), 1);
        control.collect();
        assert_eq!(control.retired_versions(), 0);
    }

    #[test]
    fn live_midi_presses_between_cycles_share_one_frame() {
        use crate::midi::RecordingMidi;
        use mtrak_core::event::{ChannelKind, ChannelMessage, Event};

        let port = RecordingMidi::new();
        let handle = port.clone();
        let (mut control, mut engine) = audio_channels(48_000, 24, 64, 64, 8, Box::new(port));
        let mut left = vec![0.0; 64];
        let mut right = vec![0.0; 64];
        // One cycle, so the shared clock has a frame to report.
        engine.process(64, &mut left, &mut right);

        // Four key presses arrive before the next audio callback. `now_frames()`
        // has not changed, so they all collapse onto the same frame — this is
        // the quantisation the user hears in PLAY mode.
        for note in 60..64u8 {
            control.send_midi(&Event::Channel(ChannelMessage::with_data(
                ChannelKind::NoteOn,
                0,
                note,
                Some(100),
            )));
        }
        engine.process(64, &mut left, &mut right);

        let sent = handle.sent();
        assert_eq!(sent.len(), 4);
        assert!(
            sent.iter().all(|(offset, _)| *offset == 0),
            "all presses land at the start of one cycle: {sent:?}"
        );
    }

    #[test]
    fn the_buffer_budget_can_be_raised_but_not_under_used() {
        let (mut control, mut engine) = audio_channels(48_000, 24, 64, 16, 8, Box::new(NullMidi));
        control.publish(runtime(0)).unwrap();
        let mut left = vec![0.0; 64];
        let mut right = vec![0.0; 64];
        engine.process(64, &mut left, &mut right);
        let used = control.buffers_used();
        assert!(used > 0);
        assert!(control.set_buffer_budget(used + 4).is_ok());
        let error = control.set_buffer_budget(0).unwrap_err();
        assert!(error.to_string().contains(":audio-buffers"));
    }

    #[test]
    fn the_clock_follows_the_rendered_quanta() {
        let (control, mut engine) = audio_channels(48_000, 24, 64, 16, 8, Box::new(NullMidi));
        let clock = control.clock();
        assert_eq!(clock.now_frames().value(), 0);
        let mut left = vec![0.0; 64];
        let mut right = vec![0.0; 64];
        engine.process(64, &mut left, &mut right);
        assert_eq!(clock.now_frames().value(), 64);
        engine.process(64, &mut left, &mut right);
        assert_eq!(clock.now_frames().value(), 128);
        assert_eq!(clock.quantum(), 64);
        assert_eq!(clock.sample_rate(), 48_000);
    }
}
