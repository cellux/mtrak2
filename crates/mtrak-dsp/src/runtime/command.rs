//! Timestamped commands and the bounded single-producer/single-consumer queue.
//!
//! Internal voice starts and external MIDI events share one timestamp-ordered,
//! bounded, lock-free queue (decision D7). The playback thread is the sole
//! producer and the audio thread the sole consumer. Commands at the same sample
//! preserve producer emission order, because the ring buffer is FIFO and the
//! producer emits in timestamp order. A full queue is a fail-stop diagnostic
//! naming the `--audio-queue` limit.

use mtrak_core::audio::{AudioFrame, AudioResource, ResourceExhausted};

/// The maximum number of fixed input slots a voice command carries.
pub const MAX_INPUTS: usize = 16;

/// The maximum number of bytes a live MIDI command carries.
pub const MAX_MIDI_BYTES: usize = 16;

/// An opaque handle to a graph in a runtime version.
///
/// A handle identifies its runtime version and graph id; it is not a
/// transferable Lua object (decision D10). Existing voices retain their old
/// handle after a reload, while new invocations use the new version.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct GraphHandle {
    /// The runtime version the graph belongs to.
    pub version: u32,
    /// The graph's id within that version.
    pub id: u32,
}

impl GraphHandle {
    /// Creates a handle for `id` in `version`.
    pub fn new(version: u32, id: u32) -> GraphHandle {
        GraphHandle { version, id }
    }
}

/// A fixed-slot internal voice-start command.
///
/// The playback thread validates a macro's dynamic input table and maps it to
/// these slots; the audio thread never sees Fennel tables or graph objects.
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct VoiceCommand {
    /// The graph to instantiate.
    pub graph: GraphHandle,
    /// The tempo at the voice's activation tick, in microseconds per quarter
    /// note, so beats/ticks durations are captured against the right tempo.
    pub tempo_micros: u32,
    /// The number of valid slots in `inputs`.
    pub input_count: u8,
    /// The resolved input values, in slot order.
    pub inputs: [f64; MAX_INPUTS],
}

/// Errors from building a command.
#[derive(Clone, Copy, PartialEq, Eq, Debug, thiserror::Error)]
pub enum CommandError {
    /// More inputs were supplied than the command can carry.
    #[error("a voice command carries at most {MAX_INPUTS} inputs, got {0}")]
    TooManyInputs(usize),
    /// A MIDI message is longer than the command can carry.
    #[error("a live MIDI command carries at most {MAX_MIDI_BYTES} bytes, got {0}")]
    MidiTooLong(usize),
}

impl VoiceCommand {
    /// Builds a command with `inputs` in slot order.
    pub fn new(
        graph: GraphHandle,
        inputs: &[f64],
        tempo_micros: u32,
    ) -> Result<VoiceCommand, CommandError> {
        if inputs.len() > MAX_INPUTS {
            return Err(CommandError::TooManyInputs(inputs.len()));
        }
        let mut slots = [0.0; MAX_INPUTS];
        slots[..inputs.len()].copy_from_slice(inputs);
        Ok(VoiceCommand {
            graph,
            tempo_micros,
            input_count: inputs.len() as u8,
            inputs: slots,
        })
    }

    /// The value of input slot `slot`, if it is in range.
    pub fn get(&self, slot: usize) -> Option<f64> {
        if slot < self.input_count as usize {
            Some(self.inputs[slot])
        } else {
            None
        }
    }
}

/// An external MIDI message to write at a frame offset.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct MidiCommand {
    /// The number of valid bytes.
    pub len: u8,
    /// The raw MIDI bytes.
    pub bytes: [u8; MAX_MIDI_BYTES],
}

impl MidiCommand {
    /// Builds a MIDI command from raw bytes.
    pub fn new(bytes: &[u8]) -> Result<MidiCommand, CommandError> {
        if bytes.len() > MAX_MIDI_BYTES {
            return Err(CommandError::MidiTooLong(bytes.len()));
        }
        let mut buffer = [0u8; MAX_MIDI_BYTES];
        buffer[..bytes.len()].copy_from_slice(bytes);
        Ok(MidiCommand {
            len: bytes.len() as u8,
            bytes: buffer,
        })
    }

    /// The raw bytes.
    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes[..self.len as usize]
    }
}

/// A command for the audio thread.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Command {
    /// Start an internal voice.
    Voice(VoiceCommand),
    /// Write an external MIDI message.
    Midi(MidiCommand),
}

/// A command with its absolute audio-frame timestamp.
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct TimedCommand {
    /// The absolute frame at which the command is applied.
    pub at: AudioFrame,
    /// The command itself.
    pub command: Command,
}

impl TimedCommand {
    /// Creates a timestamped command.
    pub fn new(at: AudioFrame, command: Command) -> TimedCommand {
        TimedCommand { at, command }
    }
}

/// The producing half of the command queue (the playback thread).
pub struct CommandSender {
    producer: rtrb::Producer<TimedCommand>,
}

impl CommandSender {
    /// The queue capacity in commands.
    pub fn capacity(&self) -> usize {
        self.producer.buffer().capacity()
    }

    /// Whether the queue is full.
    pub fn is_full(&self) -> bool {
        self.producer.is_full()
    }

    /// Pushes a command, or reports queue exhaustion.
    pub fn push(&mut self, command: TimedCommand) -> Result<(), ResourceExhausted> {
        self.producer
            .push(command)
            .map_err(|_| AudioResource::Queue.exhausted(self.producer.buffer().capacity() as u64))
    }
}

/// The consuming half of the command queue (the audio thread).
pub struct CommandReceiver {
    consumer: rtrb::Consumer<TimedCommand>,
}

impl CommandReceiver {
    /// The queue capacity in commands.
    pub fn capacity(&self) -> usize {
        self.consumer.buffer().capacity()
    }

    /// Whether the queue is empty.
    pub fn is_empty(&self) -> bool {
        self.consumer.is_empty()
    }

    /// Pops the next command, if any.
    pub fn pop(&mut self) -> Option<TimedCommand> {
        self.consumer.pop().ok()
    }

    /// Looks at the next command without removing it.
    pub fn peek(&self) -> Option<&TimedCommand> {
        self.consumer.peek().ok()
    }
}

/// Creates a bounded command queue with the given capacity.
pub fn command_queue(capacity: usize) -> (CommandSender, CommandReceiver) {
    let (producer, consumer) = rtrb::RingBuffer::new(capacity.max(1));
    (CommandSender { producer }, CommandReceiver { consumer })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn voice_commands_map_inputs_to_fixed_slots() {
        let handle = GraphHandle::new(1, 7);
        let command = VoiceCommand::new(handle, &[440.0, 0.5], 500_000).unwrap();
        assert_eq!(command.graph, handle);
        assert_eq!(command.tempo_micros, 500_000);
        assert_eq!(command.input_count, 2);
        assert_eq!(command.get(0), Some(440.0));
        assert_eq!(command.get(1), Some(0.5));
        assert_eq!(command.get(2), None);
    }

    #[test]
    fn voice_commands_reject_too_many_inputs() {
        let handle = GraphHandle::new(1, 7);
        let inputs = vec![0.0; MAX_INPUTS + 1];
        assert_eq!(
            VoiceCommand::new(handle, &inputs, 0),
            Err(CommandError::TooManyInputs(MAX_INPUTS + 1))
        );
    }

    #[test]
    fn midi_commands_round_trip_bytes() {
        let command = MidiCommand::new(&[0x90, 60, 100]).unwrap();
        assert_eq!(command.as_bytes(), &[0x90, 60, 100]);
        let long = vec![0u8; MAX_MIDI_BYTES + 1];
        assert_eq!(
            MidiCommand::new(&long),
            Err(CommandError::MidiTooLong(MAX_MIDI_BYTES + 1))
        );
    }

    #[test]
    fn queue_preserves_fifo_order() {
        let (mut sender, mut receiver) = command_queue(8);
        for tick in 0..4 {
            let command = Command::Midi(MidiCommand::new(&[0x90, tick, 0]).unwrap());
            sender
                .push(TimedCommand::new(AudioFrame(tick as u64), command))
                .unwrap();
        }
        let mut seen = Vec::new();
        while let Some(timed) = receiver.pop() {
            seen.push(timed.at.value());
        }
        assert_eq!(seen, vec![0, 1, 2, 3]);
    }

    #[test]
    fn full_queue_reports_the_limit() {
        let (mut sender, _receiver) = command_queue(2);
        let command = || {
            TimedCommand::new(
                AudioFrame(0),
                Command::Midi(MidiCommand::new(&[0x90, 60, 0]).unwrap()),
            )
        };
        sender.push(command()).unwrap();
        sender.push(command()).unwrap();
        assert!(sender.is_full());
        let error = sender.push(command()).unwrap_err();
        assert_eq!(error.resource, AudioResource::Queue);
        assert!(error.to_string().contains(":audio-queue"));
    }

    #[test]
    fn peek_does_not_consume() {
        let (mut sender, mut receiver) = command_queue(4);
        sender
            .push(TimedCommand::new(
                AudioFrame(5),
                Command::Midi(MidiCommand::new(&[0x90, 1, 2]).unwrap()),
            ))
            .unwrap();
        assert_eq!(receiver.peek().map(|c| c.at.value()), Some(5));
        assert_eq!(receiver.pop().map(|c| c.at.value()), Some(5));
        assert!(receiver.peek().is_none());
    }
}
