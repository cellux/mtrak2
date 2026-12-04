//! Abstract clock and incremental lookahead rendering.
//!
//! Live playback renders against the PipeWire sample clock; offline MIDI export
//! renders against a deterministic virtual clock (decision D9). The whole-song
//! prerender is replaced by an incremental renderer that preserves the
//! scheduler's coroutine and instance state, fills a future horizon, and
//! extends it as the clock advances. Every logical tick is processed; missing an
//! audio deadline is a fail-stop scheduling-underrun diagnostic.

use mtrak_core::audio::{AudioFrame, ResourceExhausted, SampleTimeline};
use mtrak_core::timing::Ticks;

use crate::scheduler::{Engine, TimedEvent, TimedVoice};

/// The sample rate assumed when a renderer is not told otherwise.
pub const DEFAULT_SAMPLE_RATE: u32 = 48_000;

/// The audio clock the renderer advances against.
pub trait Clock {
    /// The current absolute audio frame.
    fn now_frames(&self) -> AudioFrame;

    /// The quantum size in frames.
    fn quantum(&self) -> usize;
}

/// A deterministic virtual clock for offline rendering and tests.
#[derive(Clone, Copy, Debug)]
pub struct VirtualClock {
    frame: AudioFrame,
    quantum: usize,
}

impl VirtualClock {
    /// Creates a clock at frame zero with the given quantum.
    pub fn new(quantum: usize) -> VirtualClock {
        VirtualClock {
            frame: AudioFrame(0),
            quantum: quantum.max(1),
        }
    }

    /// Advances by one quantum and returns the new frame.
    pub fn advance(&mut self) -> AudioFrame {
        self.frame = AudioFrame(self.frame.value() + self.quantum as u64);
        self.frame
    }

    /// Sets the current frame.
    pub fn set(&mut self, frame: AudioFrame) {
        self.frame = frame;
    }
}

impl Clock for VirtualClock {
    fn now_frames(&self) -> AudioFrame {
        self.frame
    }

    fn quantum(&self) -> usize {
        self.quantum
    }
}

/// The effective lookahead in frames: `lookahead_ms` rounded up to a whole
/// quantum, and never less than one quantum.
pub fn effective_lookahead(lookahead_ms: u32, sample_rate: u32, quantum: usize) -> AudioFrame {
    let quantum = quantum.max(1) as u64;
    let frames = (u64::from(lookahead_ms) * u64::from(sample_rate)).div_ceil(1_000);
    AudioFrame((frames.div_ceil(quantum) * quantum).max(quantum))
}

/// Errors from incremental rendering.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RenderError {
    /// The audio clock advanced past the rendered horizon.
    #[error(
        "scheduling underrun: the audio clock is at frame {now} but only frame \
         {horizon} has been rendered"
    )]
    Underrun {
        /// The clock's current frame.
        now: u64,
        /// The last frame rendered.
        horizon: u64,
    },
    /// A bounded real-time resource was exhausted while feeding the sink.
    #[error("{0}")]
    Resource(ResourceExhausted),
    /// The sink failed for some other reason.
    #[error("render sink error: {0}")]
    Sink(String),
}

/// The sink a rendered stream is fed to.
///
/// Playback and export share one pipeline; they differ only in the sink. The
/// export sink keeps external MIDI events and ignores internal voice commands;
/// the playback sink converts both into timestamped commands (decision D12).
pub trait Sink {
    /// Accepts an external MIDI event.
    fn event(&mut self, event: TimedEvent) -> Result<(), RenderError>;
    /// Accepts an internal voice command.
    fn voice(&mut self, voice: TimedVoice) -> Result<(), RenderError>;
}

/// A sink for the playback path, where each item carries its absolute frame.
pub trait FrameSink {
    /// Accepts an external MIDI event at `at`.
    fn event(&mut self, at: AudioFrame, event: TimedEvent) -> Result<(), RenderError>;
    /// Accepts an internal voice command at `at`.
    fn voice(&mut self, at: AudioFrame, voice: TimedVoice) -> Result<(), RenderError>;
}

/// An incremental renderer over the scheduler.
///
/// `render_all` renders a whole composition (used by MIDI export); `advance`
/// fills a lookahead window ahead of an audio clock (used by playback).
pub struct Renderer {
    engine: Engine,
    sample_rate: u32,
    events: Vec<TimedEvent>,
    voices: Vec<TimedVoice>,
    horizon: AudioFrame,
    underrun: bool,
    last_event_tick: Ticks,
}

impl Renderer {
    /// Creates a renderer over `engine` at `sample_rate`.
    pub fn new(engine: Engine, sample_rate: u32) -> Renderer {
        Renderer {
            engine,
            sample_rate,
            events: Vec::new(),
            voices: Vec::new(),
            horizon: AudioFrame(0),
            underrun: false,
            last_event_tick: 0,
        }
    }

    /// The wrapped engine.
    pub fn engine(&self) -> &Engine {
        &self.engine
    }

    /// The wrapped engine, mutably.
    pub fn engine_mut(&mut self) -> &mut Engine {
        &mut self.engine
    }

    /// The frame through which rendering has been extended.
    pub fn horizon(&self) -> AudioFrame {
        self.horizon
    }

    /// Sets the rendered horizon without rendering anything.
    ///
    /// Live playback uses this to place the composition's tick-zero frame on
    /// the audio clock when it starts mid-session, so the first `advance` does
    /// not see a spurious underrun.
    pub fn seek(&mut self, horizon: AudioFrame) {
        self.horizon = horizon;
        self.underrun = false;
        self.last_event_tick = 0;
    }

    /// The latest tick at which an event or voice command was rendered.
    ///
    /// Playback uses it to tell whether a macro-spawned child still has events
    /// beyond the main pattern (decision: a child may outlive its parent).
    pub fn last_event_tick(&self) -> Ticks {
        self.last_event_tick
    }

    /// Whether an underrun has been detected.
    pub fn underrun(&self) -> bool {
        self.underrun
    }

    /// Renders the whole composition, reusing the engine's safety bound.
    pub fn render_all(&mut self) {
        self.engine.run();
        for event in self.engine.take_output() {
            self.last_event_tick = self.last_event_tick.max(event.tick);
            self.events.push(event);
        }
        for voice in self.engine.take_voices() {
            self.last_event_tick = self.last_event_tick.max(voice.tick);
            self.voices.push(voice);
        }
    }

    /// Extends the render window to `now + lookahead`.
    ///
    /// Returns [`RenderError::Underrun`] when the clock has already advanced
    /// past the rendered horizon; rendering stops and the fault is latched.
    pub fn advance(&mut self, clock: &dyn Clock, lookahead: AudioFrame) -> Result<(), RenderError> {
        let now = clock.now_frames();
        if now > self.horizon {
            self.underrun = true;
            return Err(RenderError::Underrun {
                now: now.value(),
                horizon: self.horizon.value(),
            });
        }
        let target = AudioFrame(now.value().saturating_add(lookahead.value()));
        self.render_to(target);
        self.horizon = AudioFrame(self.horizon.value().max(target.value()));
        Ok(())
    }

    fn render_to(&mut self, horizon: AudioFrame) {
        while !self.engine.is_idle() {
            let frame = self.tick_frame();
            if frame > horizon {
                break;
            }
            self.engine.step();
            for event in self.engine.take_output() {
                self.last_event_tick = self.last_event_tick.max(event.tick);
                self.events.push(event);
            }
            for voice in self.engine.take_voices() {
                self.last_event_tick = self.last_event_tick.max(voice.tick);
                self.voices.push(voice);
            }
        }
    }

    fn tick_frame(&self) -> AudioFrame {
        self.frame_at(self.engine.tick())
    }

    /// The absolute audio frame of a musical tick under the current tempo map.
    pub fn frame_at(&self, tick: Ticks) -> AudioFrame {
        let tpb = self.engine.composition().tpb();
        match SampleTimeline::new(self.sample_rate, tpb, self.engine.tempo_map().clone()) {
            Ok(timeline) => timeline.frame_at(tick),
            Err(_) => AudioFrame(0),
        }
    }

    /// Removes and returns the events rendered so far.
    pub fn drain_events(&mut self) -> Vec<TimedEvent> {
        std::mem::take(&mut self.events)
    }

    /// Removes and returns the voice commands rendered so far.
    pub fn drain_voices(&mut self) -> Vec<TimedVoice> {
        std::mem::take(&mut self.voices)
    }

    /// Consumes the renderer, returning every rendered event.
    pub fn into_events(self) -> Vec<TimedEvent> {
        self.events
    }

    /// Consumes the renderer, returning every rendered voice command.
    pub fn into_voices(self) -> Vec<TimedVoice> {
        self.voices
    }

    /// Feeds every rendered item to `sink` in deterministic emission order.
    ///
    /// Events and voices are merged by their shared sequence so a voice and an
    /// event at the same tick keep the order the macro produced them.
    pub fn drive(&mut self, sink: &mut dyn Sink) -> Result<(), RenderError> {
        let mut events = std::mem::take(&mut self.events).into_iter().peekable();
        let mut voices = std::mem::take(&mut self.voices).into_iter().peekable();
        loop {
            let take_event = match (events.peek(), voices.peek()) {
                (Some(event), Some(voice)) => event.seq <= voice.seq,
                (Some(_), None) => true,
                (None, Some(_)) => false,
                (None, None) => break,
            };
            if take_event {
                let event = events.next().expect("peeked");
                sink.event(event)?;
            } else {
                let voice = voices.next().expect("peeked");
                sink.voice(voice)?;
            }
        }
        Ok(())
    }

    /// Extends the render window to `now + lookahead` without the underrun
    /// guard, then feeds `sink`.
    ///
    /// The wall-clock playback path uses this instead of [`Renderer::advance`]
    /// so a UI stall renders the backlog rather than stopping as an audio
    /// underrun; a live audio clock keeps the guarded path.
    pub fn advance_unguarded(
        &mut self,
        now: AudioFrame,
        lookahead: AudioFrame,
        sink: &mut dyn FrameSink,
    ) -> Result<(), RenderError> {
        let target = AudioFrame(now.value().saturating_add(lookahead.value()));
        self.render_to(target);
        self.horizon = AudioFrame(self.horizon.value().max(target.value()));
        self.drive_framed(sink)
    }

    /// Like [`Renderer::drive`] but converts each item's tick to a frame first.
    ///
    /// This is the playback path: the sink receives absolute audio frames, so
    /// the command queue stays timestamp-ordered.
    pub fn drive_framed(&mut self, sink: &mut dyn FrameSink) -> Result<(), RenderError> {
        let mut events = std::mem::take(&mut self.events).into_iter().peekable();
        let mut voices = std::mem::take(&mut self.voices).into_iter().peekable();
        loop {
            let take_event = match (events.peek(), voices.peek()) {
                (Some(event), Some(voice)) => event.seq <= voice.seq,
                (Some(_), None) => true,
                (None, Some(_)) => false,
                (None, None) => break,
            };
            if take_event {
                let event = events.next().expect("peeked");
                let at = self.frame_at(event.tick);
                sink.event(at, event)?;
            } else {
                let voice = voices.next().expect("peeked");
                let at = self.frame_at(voice.tick);
                sink.voice(at, voice)?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::rc::Rc;

    use mtrak_core::composition::{Composition, PatternId};
    use mtrak_core::event::{ChannelKind, ChannelMessage, Event, MacroCall};
    use mtrak_core::timing::Ticks;
    use mtrak_dsp::{GraphHandle, VoiceCommand};

    use super::*;
    use crate::macros::{Macro, MacroCtx, MacroFactory};

    #[test]
    fn effective_lookahead_rounds_up_to_a_quantum() {
        // 20 ms at 48 kHz is 960 frames; rounded up to 1024.
        assert_eq!(effective_lookahead(20, 48_000, 512), AudioFrame(1024));
        // Already a whole quantum.
        assert_eq!(effective_lookahead(20, 48_000, 1024), AudioFrame(1024));
        // Zero lookahead is still one whole quantum.
        assert_eq!(effective_lookahead(0, 48_000, 512), AudioFrame(512));
    }

    fn composition_with_call() -> Composition {
        let mut composition = Composition::new();
        {
            let pattern = composition.pattern_mut(PatternId(0)).unwrap();
            pattern.resize_rows(2).unwrap();
            pattern.set_value(0, 0, Some(MacroCall::new(0x40, 0, 0, 0)));
        }
        composition
    }

    fn renderer(composition: Composition, factory: Box<dyn MacroFactory>) -> Renderer {
        let mut engine = Engine::new(composition);
        engine.set_macro_factory(factory);
        engine.start(PatternId(0));
        Renderer::new(engine, DEFAULT_SAMPLE_RATE)
    }

    /// A macro that records every tick it is resumed at and never finishes.
    struct TickCounter {
        ticks: Rc<RefCell<Vec<Ticks>>>,
    }

    struct CountMacro {
        ticks: Rc<RefCell<Vec<Ticks>>>,
    }

    impl MacroFactory for TickCounter {
        fn create(&mut self, _call: MacroCall) -> Option<Box<dyn Macro>> {
            Some(Box::new(CountMacro {
                ticks: self.ticks.clone(),
            }))
        }
    }

    impl Macro for CountMacro {
        fn resume(&mut self, ctx: &mut MacroCtx) -> Option<Ticks> {
            self.ticks.borrow_mut().push(ctx.tick);
            Some(1)
        }
    }

    #[test]
    fn advance_processes_every_tick_without_skipping() {
        let ticks = Rc::new(RefCell::new(Vec::new()));
        let mut renderer = renderer(
            composition_with_call(),
            Box::new(TickCounter {
                ticks: ticks.clone(),
            }),
        );
        let mut clock = VirtualClock::new(256);
        let lookahead = effective_lookahead(20, DEFAULT_SAMPLE_RATE, 256);
        for _ in 0..4 {
            renderer.advance(&clock, lookahead).unwrap();
            clock.advance();
        }
        let recorded = ticks.borrow();
        assert!(!recorded.is_empty());
        // The resumed ticks are contiguous: no tick was skipped.
        for window in recorded.windows(2) {
            assert_eq!(window[1], window[0] + 1, "ticks were skipped: {recorded:?}");
        }
    }

    #[test]
    fn advance_detects_an_underrun() {
        let mut renderer = renderer(
            composition_with_call(),
            Box::new(TickCounter {
                ticks: Rc::new(RefCell::new(Vec::new())),
            }),
        );
        let mut clock = VirtualClock::new(256);
        renderer.advance(&clock, AudioFrame(100)).unwrap();
        // Jump the clock past the rendered horizon.
        clock.set(AudioFrame(1000));
        let error = renderer.advance(&clock, AudioFrame(100)).unwrap_err();
        assert!(matches!(error, RenderError::Underrun { .. }));
        assert!(renderer.underrun());
        assert!(error.to_string().contains("underrun"));
    }

    #[test]
    fn render_all_matches_a_whole_song_run() {
        let mut composition = Composition::new();
        {
            let pattern = composition.pattern_mut(PatternId(0)).unwrap();
            pattern.resize_rows(4).unwrap();
            for row in 0..4 {
                pattern.set_value(row, 0, Some(MacroCall::new(0x00, 0x90, 60, row as u8)));
            }
        }
        let mut renderer = Renderer::new(Engine::new(composition.clone()), DEFAULT_SAMPLE_RATE);
        renderer.engine_mut().start(PatternId(0));
        renderer.render_all();
        let events = renderer.into_events();

        // The same run through the engine directly produces the same events.
        let mut engine = Engine::new(composition);
        engine.start(PatternId(0));
        engine.run();
        assert_eq!(events, engine.into_output());
    }

    /// A macro that emits an external event and an internal voice, in order.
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
            ctx.emit(Event::Channel(ChannelMessage::with_data(
                ChannelKind::NoteOn,
                0,
                60,
                Some(100),
            )));
            ctx.voice(VoiceCommand::new(GraphHandle::new(0, 0), &[1.0], 500_000).unwrap());
            None
        }
    }

    #[derive(Default)]
    struct RecordingSink {
        items: Vec<String>,
    }

    impl Sink for RecordingSink {
        fn event(&mut self, event: TimedEvent) -> Result<(), RenderError> {
            self.items.push(format!("event@{}", event.tick));
            Ok(())
        }
        fn voice(&mut self, voice: TimedVoice) -> Result<(), RenderError> {
            self.items.push(format!("voice@{}", voice.tick));
            Ok(())
        }
    }

    /// An export sink: keeps events, silently ignores voices.
    #[derive(Default)]
    struct ExportSink {
        events: Vec<TimedEvent>,
    }

    impl Sink for ExportSink {
        fn event(&mut self, event: TimedEvent) -> Result<(), RenderError> {
            self.events.push(event);
            Ok(())
        }
        fn voice(&mut self, _voice: TimedVoice) -> Result<(), RenderError> {
            Ok(())
        }
    }

    #[test]
    fn sink_receives_the_merged_emission_order() {
        let mut renderer = renderer(composition_with_call(), Box::new(MixedFactory));
        renderer.render_all();
        let mut sink = RecordingSink::default();
        renderer.drive(&mut sink).unwrap();
        // The macro emitted the event before the voice at the same tick.
        assert_eq!(sink.items, vec!["event@0", "voice@0"]);
    }

    #[test]
    fn export_sink_ignores_voice_commands() {
        let mut renderer = renderer(composition_with_call(), Box::new(MixedFactory));
        renderer.render_all();
        let mut sink = ExportSink::default();
        renderer.drive(&mut sink).unwrap();
        assert_eq!(sink.events.len(), 1);
        assert!(matches!(sink.events[0].event, Event::Channel(_)));
    }

    #[test]
    fn incremental_events_are_drained_once() {
        let mut composition = Composition::new();
        {
            let pattern = composition.pattern_mut(PatternId(0)).unwrap();
            pattern.resize_rows(4).unwrap();
            for row in 0..4 {
                pattern.set_value(row, 0, Some(MacroCall::new(0x00, 0x90, 60, row as u8)));
            }
        }
        let mut renderer = Renderer::new(Engine::new(composition), DEFAULT_SAMPLE_RATE);
        renderer.engine_mut().start(PatternId(0));
        let mut clock = VirtualClock::new(512);
        let lookahead = effective_lookahead(20, DEFAULT_SAMPLE_RATE, 512);
        let mut seen = 0;
        while seen < 4 {
            renderer.advance(&clock, lookahead).unwrap();
            seen += renderer.drain_events().len();
            clock.advance();
        }
        assert_eq!(seen, 4);
        assert!(renderer.drain_events().is_empty());
    }
}
