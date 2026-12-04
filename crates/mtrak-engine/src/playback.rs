//! The playback thread's render-and-fill loop.
//!
//! The playback thread owns macro coroutine execution. It renders ahead of the
//! audio clock by a lookahead window, converts each rendered item's musical
//! tick to an absolute audio frame, and fills the command queue (decisions D7,
//! D9). It never touches the audio thread's state directly.

use mtrak_core::audio::AudioFrame;
use mtrak_core::event::Event;
use mtrak_dsp::{Command, CommandSender, MidiCommand, TimedCommand};

use crate::render::{Clock, FrameSink, RenderError, Renderer};
use crate::scheduler::{TimedEvent, TimedVoice};

/// Renders ahead of an audio clock and fills the command queue.
pub struct Playback {
    renderer: Renderer,
}

impl Playback {
    /// Wraps a renderer.
    pub fn new(renderer: Renderer) -> Playback {
        Playback { renderer }
    }

    /// The wrapped renderer.
    pub fn renderer(&self) -> &Renderer {
        &self.renderer
    }

    /// The wrapped renderer, mutably.
    pub fn renderer_mut(&mut self) -> &mut Renderer {
        &mut self.renderer
    }

    /// Extends the lookahead window and feeds every newly rendered command to
    /// `sink` with its absolute audio frame.
    ///
    /// Returns [`RenderError::Underrun`] if the clock outran the rendered
    /// horizon; a queue-full sink returns [`RenderError::Resource`]. Both are
    /// fail-stop.
    pub fn advance(
        &mut self,
        clock: &dyn Clock,
        lookahead: AudioFrame,
        sink: &mut dyn FrameSink,
    ) -> Result<(), RenderError> {
        self.renderer.advance(clock, lookahead)?;
        self.renderer.drive_framed(sink)
    }

    /// Like [`Playback::advance`] but without the underrun guard.
    ///
    /// The wall-clock playback path uses this so a UI stall renders the
    /// backlog instead of stopping as an audio underrun.
    pub fn advance_virtual(
        &mut self,
        now: AudioFrame,
        lookahead: AudioFrame,
        sink: &mut dyn FrameSink,
    ) -> Result<(), RenderError> {
        self.renderer.advance_unguarded(now, lookahead, sink)
    }
}

/// A [`FrameSink`] that pushes frame-timestamped commands into the queue.
///
/// This is the whole-queue sink: both external MIDI and internal voice commands
/// go to the audio thread. A caller that wants external MIDI elsewhere wraps
/// this or writes its own sink.
pub struct CommandSink<'a> {
    sender: &'a mut CommandSender,
}

impl<'a> CommandSink<'a> {
    /// Wraps a command queue producer.
    pub fn new(sender: &'a mut CommandSender) -> CommandSink<'a> {
        CommandSink { sender }
    }
}

impl FrameSink for CommandSink<'_> {
    fn event(&mut self, at: AudioFrame, event: TimedEvent) -> Result<(), RenderError> {
        if let Some(command) = midi_command(&event.event) {
            self.sender
                .push(TimedCommand::new(at, Command::Midi(command)))
                .map_err(RenderError::Resource)?;
        }
        Ok(())
    }

    fn voice(&mut self, at: AudioFrame, voice: TimedVoice) -> Result<(), RenderError> {
        self.sender
            .push(TimedCommand::new(at, Command::Voice(voice.command)))
            .map_err(RenderError::Resource)?;
        Ok(())
    }
}

/// Converts an event to a compact live MIDI command, if it has a faithful one.
fn midi_command(event: &Event) -> Option<MidiCommand> {
    let bytes = event.to_midi_bytes().ok()?;
    MidiCommand::new(&bytes).ok()
}

#[cfg(test)]
mod tests {
    use mtrak_core::composition::{Composition, PatternId};
    use mtrak_core::event::MacroCall;
    use mtrak_core::timing::Ticks;
    use mtrak_dsp::command_queue;

    use super::*;
    use crate::macros::{Macro, MacroCtx, MacroFactory};
    use crate::render::{effective_lookahead, VirtualClock};
    use crate::scheduler::Engine;

    struct MixedMacro {
        done: bool,
    }

    struct MixedFactory;

    impl MacroFactory for MixedFactory {
        fn create(&mut self, _call: MacroCall) -> Option<Box<dyn Macro>> {
            Some(Box::new(MixedMacro { done: false }))
        }
    }

    impl Macro for MixedMacro {
        fn resume(&mut self, ctx: &mut MacroCtx) -> Option<Ticks> {
            if self.done {
                return None;
            }
            self.done = true;
            ctx.emit(Event::Channel(
                mtrak_core::event::ChannelMessage::with_data(
                    mtrak_core::event::ChannelKind::NoteOn,
                    0,
                    60,
                    Some(100),
                ),
            ));
            ctx.voice(
                mtrak_dsp::VoiceCommand::new(mtrak_dsp::GraphHandle::new(0, 0), &[1.0], 500_000)
                    .unwrap(),
            );
            None
        }
    }

    #[test]
    fn advance_queues_frame_timestamped_commands_in_order() {
        let mut composition = Composition::new();
        {
            let pattern = composition.pattern_mut(PatternId(0)).unwrap();
            pattern.resize_rows(2).unwrap();
            pattern.set_value(0, 0, Some(MacroCall::new(0x40, 0, 0, 0)));
        }
        let mut engine = Engine::new(composition);
        engine.set_macro_factory(Box::new(MixedFactory));
        engine.start(PatternId(0));

        let mut playback = Playback::new(Renderer::new(engine, 48_000));
        let (mut sender, mut receiver) = command_queue(16);
        let clock = VirtualClock::new(512);
        let lookahead = effective_lookahead(20, 48_000, 512);
        playback
            .advance(&clock, lookahead, &mut CommandSink::new(&mut sender))
            .unwrap();

        let first = receiver.pop().unwrap();
        assert_eq!(first.at, AudioFrame(0));
        assert!(matches!(first.command, Command::Midi(_)));
        let second = receiver.pop().unwrap();
        assert_eq!(second.at, AudioFrame(0));
        assert!(matches!(second.command, Command::Voice(_)));
    }
}
