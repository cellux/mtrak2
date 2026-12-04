//! Application state: screens, the pattern grid, the Code editor, the
//! chooser, the command layer, and playback. This is terminal-independent so it
//! can be fully unit-tested; [`crate::ui`] only draws it and feeds it keys.

use std::cell::Cell;
use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::time::Duration;

use mtrak_core::audio::AudioFrame;
use mtrak_core::composition::{Composition, Pattern, PatternId, Slot};
use mtrak_core::event::{ChannelKind, ChannelMessage, Event, MacroCall};
use mtrak_core::macros::{builtin_source, is_builtin, MODULE_TEMPLATE, USER_MODULE_TEMPLATE};
use mtrak_core::settings::Settings;
use mtrak_core::timing::{row_ticks, Bpm};
use mtrak_engine::macros::MacroFactory;
use mtrak_engine::playback::Playback;
use mtrak_engine::render::{
    effective_lookahead, Clock, FrameSink, RenderError, Renderer, DEFAULT_SAMPLE_RATE,
};
use mtrak_engine::runtime::{DisplayCtx, DisplayResult};
use mtrak_engine::scheduler::{Engine, TimedEvent, TimedVoice};
use mtrak_output::{AudioControl, Command as AudioCommand, OutputNode, TimedCommand};

use crate::audio_status::{AudioStatus, FaultInfo, GraphStatus};

use crate::browser::Browser;
use crate::chooser::{Chooser, ChooserKind};
use crate::clipboard::{destination_edit, NibbleClipboard};
use crate::code::CodeEditor;
use crate::command::{self, Command, ScaleArgs, SeedArg};
use crate::edit::{CellEdit, OFFSET_NIBBLES, VALUE_NIBBLES};
use crate::key::{self, Action, Key, KeyCode};
use crate::line::LineEditor;
use crate::undo::UndoStack;

/// A top-level screen.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Screen {
    /// `F1` — the help placeholder.
    Help,
    /// `F2` — the filesystem browser.
    Browser,
    /// `F3` — the pattern grid.
    Pattern,
    /// `F4` — the Fennel code editor.
    Code,
}

/// The mode the editor is in.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Mode {
    /// Play notes without changing pattern data.
    Play,
    /// Play notes and record them into the selected track.
    Rec,
    /// Edit pattern cells nibble by nibble.
    Edit,
    /// The colon command prompt.
    Command,
    /// The pattern/module chooser.
    Chooser,
}

impl Mode {
    /// Whether this musical mode follows the playhead.
    pub fn follows_playback(self) -> bool {
        matches!(self, Mode::Play | Mode::Rec)
    }

    /// Whether this musical mode allows pattern editing.
    pub fn is_editing(self) -> bool {
        self == Mode::Edit
    }

    /// Whether this is a musical (not transient UI) mode.
    pub fn is_musical(self) -> bool {
        matches!(self, Mode::Play | Mode::Rec | Mode::Edit)
    }
}

/// Playback position captured while command mode pauses the transport.
#[derive(Clone, Debug)]
struct PlaybackPause {
    tick: u64,
    micros: f64,
    start_row: usize,
    current_row: usize,
}

/// A single-line status message.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Message {
    /// The message text.
    pub text: String,
    /// Whether it reports an error.
    pub is_error: bool,
}

/// How many candidates PgUp/PgDn move the completion highlight.
const COMPLETION_PAGE: isize = 10;
/// Range of the session-local keyboard transpose in semitones.
pub const MIN_TRANSPOSE: i32 = -127;
/// Range of the session-local keyboard transpose in semitones.
pub const MAX_TRANSPOSE: i32 = 127;
/// Octave step used by the transpose keys.
const TRANSPOSE_OCTAVE: i32 = 12;

/// The open Tab-completion list of a path argument on the command line.
#[derive(Clone, Debug, PartialEq, Eq)]
struct PathCompletion {
    /// Character index where the path argument starts.
    start: usize,
    /// Character index one past the path argument.
    end: usize,
    /// Directory part of the path when the menu opened, including its `/`.
    /// The menu closes once the typed path no longer starts with it.
    dir_prefix: String,
    /// Every candidate for that directory, sorted.
    all: Vec<String>,
    /// Indices into `all` that match the typed path.
    matches: Vec<usize>,
    /// Highlighted index into `matches`.
    selected: usize,
}

pub use mtrak_engine::runtime::ProjectCommand;

/// How the brush width cycles (measured in nibbles).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum BrushWidth {
    /// One nibble.
    One,
    /// Two nibbles.
    Two,
    /// Eight nibbles (one four-byte macro call).
    Eight,
    /// Twelve nibbles (one call plus its offset; offsets visible only).
    Twelve,
    /// The full pattern width.
    Full,
}

impl BrushWidth {
    /// The next wider setting, given whether offsets are visible.
    pub fn grow(self, offsets_visible: bool) -> Self {
        match self {
            BrushWidth::One => BrushWidth::Two,
            BrushWidth::Two if offsets_visible => BrushWidth::Twelve,
            BrushWidth::Two => BrushWidth::Eight,
            BrushWidth::Eight if offsets_visible => BrushWidth::Twelve,
            BrushWidth::Eight => BrushWidth::Full,
            BrushWidth::Twelve => BrushWidth::Full,
            BrushWidth::Full => BrushWidth::Full,
        }
    }

    /// The next narrower setting, given whether offsets are visible.
    pub fn shrink(self, offsets_visible: bool) -> Self {
        match self {
            BrushWidth::One => BrushWidth::One,
            BrushWidth::Two => BrushWidth::One,
            BrushWidth::Eight => BrushWidth::Two,
            BrushWidth::Twelve => BrushWidth::Two,
            BrushWidth::Full if offsets_visible => BrushWidth::Twelve,
            BrushWidth::Full => BrushWidth::Eight,
        }
    }

    /// Converts a preset that is no longer valid when offsets are hidden.
    pub fn hide_offsets(self) -> Self {
        match self {
            BrushWidth::Twelve => BrushWidth::Eight,
            other => other,
        }
    }

    /// The number of nibbles across, given the cell width and track count.
    pub fn nibbles(self, nibbles_per_cell: usize, tracks: usize) -> usize {
        match self {
            BrushWidth::One => 1,
            BrushWidth::Two => 2,
            BrushWidth::Eight => 8,
            BrushWidth::Twelve => 12,
            BrushWidth::Full => nibbles_per_cell.saturating_mul(tracks),
        }
        .max(1)
    }
}

/// How the brush height cycles.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum BrushHeight {
    /// One row.
    One,
    /// The current pattern's LPB.
    Lpb,
    /// The full pattern height.
    Full,
}

impl BrushHeight {
    /// The next taller setting.
    pub fn grow(self) -> Self {
        match self {
            BrushHeight::One => BrushHeight::Lpb,
            BrushHeight::Lpb => BrushHeight::Full,
            BrushHeight::Full => BrushHeight::Full,
        }
    }

    /// The next shorter setting.
    pub fn shrink(self) -> Self {
        match self {
            BrushHeight::One => BrushHeight::One,
            BrushHeight::Lpb => BrushHeight::One,
            BrushHeight::Full => BrushHeight::Lpb,
        }
    }

    /// The number of rows, given LPB and the pattern height.
    pub fn cells(self, lpb: usize, height: usize) -> usize {
        match self {
            BrushHeight::One => 1,
            BrushHeight::Lpb => lpb.max(1),
            BrushHeight::Full => height,
        }
        .min(height.max(1))
    }
}

/// An inclusive rectangular region. `left`/`right` are absolute nibble columns.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Rect {
    /// First row.
    pub top: usize,
    /// Last row (inclusive).
    pub bottom: usize,
    /// First nibble column.
    pub left: usize,
    /// Last nibble column (inclusive).
    pub right: usize,
}

impl Rect {
    /// The number of rows.
    pub fn height(&self) -> usize {
        self.bottom.saturating_sub(self.top) + 1
    }

    /// The number of nibble columns.
    pub fn width(&self) -> usize {
        self.right.saturating_sub(self.left) + 1
    }

    /// The inclusive track range covered by the column range.
    pub fn tracks(&self, nibbles_per_cell: usize) -> (usize, usize) {
        (self.left / nibbles_per_cell, self.right / nibbles_per_cell)
    }

    /// Whether the rectangle contains the given row and nibble column.
    pub fn contains(&self, row: usize, column: usize) -> bool {
        row >= self.top && row <= self.bottom && column >= self.left && column <= self.right
    }
}

/// A rectangular nibble selection anchored at a point.
///
/// The anchor is fixed; the logical head follows the far edge of the current
/// extension. The operation bounds are derived from the anchor and head but
/// are rounded outward to complete bytes horizontally and snapped to whole
/// event cells once the head leaves the anchor cell.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Selection {
    /// The fixed anchor `(row, column)`.
    pub anchor: (usize, usize),
    /// The logical head `(row, column)` the cursor follows.
    pub head: (usize, usize),
    /// The byte-aligned operation rectangle.
    pub bounds: Rect,
    /// Brush width in nibbles captured when the selection started.
    pub brush_width: usize,
    /// Brush height in rows captured when the selection started.
    pub brush_height: usize,
    /// Top row of the aligned brush block captured when the selection started.
    pub brush_top: usize,
    /// Bottom row of the aligned brush block captured when the selection started.
    pub brush_bottom: usize,
    /// Nibbles per event cell captured when the selection started.
    pub cell_nibbles: usize,
    /// The current horizontal growth direction (`-1`, `0`, or `1`).
    pub hdir: isize,
    /// The current vertical growth direction (`-1`, `0`, or `1`).
    pub vdir: isize,
}

impl Selection {
    /// The byte-aligned operation rectangle.
    pub fn rect(&self) -> Rect {
        self.bounds
    }
}

/// What the chooser clipboard holds.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ChooserClipboard {
    /// A copied pattern.
    Pattern(Pattern),
    /// A copied module source.
    Module {
        /// The source module ID (for diagnostics).
        id: u8,
        /// The module source.
        source: String,
    },
}

/// Provides a fresh macro factory for rendering (e.g. a Fennel runtime).
pub trait MacroHost {
    /// Builds a macro factory, or `None` when there are no macros.
    fn factory(&self) -> Option<Box<dyn MacroFactory>>;
    /// Rebuilds the runtime from `modules`, returning registered commands.
    fn reload(&mut self, modules: &BTreeMap<u8, String>) -> Result<Vec<ProjectCommand>, String>;
    /// Returns the display text for a macro call, or `NoDisplay` when the
    /// module defines no display and the grid should show raw bytes.
    fn display(&self, _call: MacroCall, _ctx: DisplayCtx) -> DisplayResult {
        DisplayResult::NoDisplay
    }
    /// Builds a publishable runtime version for the current graphs.
    ///
    /// The version is stamped into graph handles, so commands generated after
    /// this carry it while existing coroutines keep their earlier handles.
    fn runtime(&self, _version: u32) -> Option<mtrak_dsp::Runtime> {
        None
    }
}

/// A control-side sink for outbound MIDI (audition and panic events).
///
/// The production path does not use one: MIDI is queued to the audio engine and
/// written by the native PipeWire MIDI stream. It exists so tests and alternate
/// front ends can observe outbound MIDI without a running audio backend.
pub trait MidiSink {
    /// Emits one event.
    fn send_event(&mut self, event: &Event);
}

/// A render clock that reports one fixed audio frame for the current call.
///
/// `Playback::advance` reads the clock once, so the playback thread can compute
/// the frame up front and hand over an immutable clock.
struct FixedClock {
    frame: AudioFrame,
    quantum: usize,
}

impl Clock for FixedClock {
    fn now_frames(&self) -> AudioFrame {
        self.frame
    }

    fn quantum(&self) -> usize {
        self.quantum
    }
}

/// The playback sink: internal voices go to the audio queue, external MIDI to
/// the MIDI output manager. Frames below the start position are dropped.
struct PlaybackSink<'a> {
    audio: Option<&'a mut AudioControl>,
    midi: Option<&'a mut Box<dyn MidiSink>>,
    origin: AudioFrame,
    min_frame: AudioFrame,
}

impl PlaybackSink<'_> {
    fn absolute(&self, relative: AudioFrame) -> AudioFrame {
        AudioFrame(self.origin.value().saturating_add(relative.value()))
    }
}

impl FrameSink for PlaybackSink<'_> {
    fn event(&mut self, at: AudioFrame, event: TimedEvent) -> Result<(), RenderError> {
        let at = self.absolute(at);
        if at.value() < self.min_frame.value() {
            return Ok(());
        }
        if let Some(midi) = self.midi.as_mut() {
            midi.send_event(&event.event);
        } else if let Some(audio) = self.audio.as_deref_mut() {
            audio.push_midi(&event.event, at);
        }
        Ok(())
    }

    fn voice(&mut self, at: AudioFrame, voice: TimedVoice) -> Result<(), RenderError> {
        let at = self.absolute(at);
        if at.value() < self.min_frame.value() {
            return Ok(());
        }
        if let Some(audio) = self.audio.as_deref_mut() {
            audio
                .push(TimedCommand::new(at, AudioCommand::Voice(voice.command)))
                .map_err(RenderError::Resource)?;
        }
        Ok(())
    }
}

/// The whole application state.
pub struct App {
    project: mtrak_midi_io::Project,
    screen: Screen,
    mode: Mode,
    previous_mode: Mode,
    message: Option<Message>,
    input: LineEditor,
    command_failed: bool,
    path_completion: Option<PathCompletion>,

    // Pattern screen.
    current: PatternId,
    row: usize,
    track: usize,
    nibble: usize,
    /// Horizontal track viewport origin retained between renders.
    track_view: Cell<usize>,
    brush_width: BrushWidth,
    brush_height: BrushHeight,
    selection: Option<Selection>,
    edit: Option<CellEdit>,
    edit_recorded: bool,
    clipboard: NibbleClipboard,
    offsets_visible: bool,
    record_step: u8,
    /// Session-local keyboard/input transpose in semitones.
    transpose: i32,
    pattern_undo: HashMap<PatternId, UndoStack<Pattern>>,
    pattern_struct_undo: UndoStack<Composition>,

    // Code screen.
    module_id: u8,
    code: CodeEditor,
    code_scroll: usize,
    module_undo: HashMap<u8, UndoStack<String>>,
    code_struct_undo: UndoStack<BTreeMap<u8, String>>,

    // Chooser.
    chooser: Option<Chooser>,
    chooser_clipboard: Option<ChooserClipboard>,

    // File browser (created lazily on the first F2).
    browser: Option<Browser>,

    // External services.
    midi: Option<Box<dyn MidiSink>>,
    macro_host: Option<Box<dyn MacroHost>>,
    project_commands: Vec<ProjectCommand>,
    macros_dirty: bool,
    /// The bounded real-time audio limits (`--audio-*` / `:audio-*`).
    audio_config: mtrak_core::audio::AudioConfig,
    /// The control-side handle to the running audio output, once connected.
    audio: Option<AudioControl>,
    /// The next runtime version to publish.
    dsp_version: u32,

    // Session.
    path: Option<PathBuf>,
    quit: bool,
    dirty: bool,
    project_revision: u64,

    // Playback.
    playing: bool,
    /// The incremental render-ahead pipeline, armed while playing.
    playback: Option<Playback>,
    /// Maps the renderer's composition-relative frames to absolute audio frames.
    play_origin: AudioFrame,
    /// Items mapped before this absolute frame are dropped (playback start row).
    play_min_frame: AudioFrame,
    /// The playback wall/audio clock in absolute frames, driving the horizon.
    play_frame: u64,
    play_tick: u64,
    play_micros: f64,
    play_start_row: usize,
    playhead: usize,
    /// Absolute tick where the pattern ends; playback stops there even if the
    /// last rows contain no events.
    play_end_tick: u64,
    /// Why the last playback stop happened, for diagnostics (the REPL). Most
    /// paths also set the status message; this also covers the silent ones.
    stop_reason: Option<String>,
    /// Playback captured while command mode pauses the transport.
    command_pause: Option<PlaybackPause>,
}

impl App {
    /// Creates an app around a project.
    pub fn new(project: mtrak_midi_io::Project) -> Self {
        let current = project.composition.selected_main();
        let module_id = 0u8;
        let code = CodeEditor::from_text(&module_source(&project, module_id).unwrap_or_default());
        App {
            project,
            screen: Screen::Pattern,
            mode: Mode::Play,
            previous_mode: Mode::Play,
            message: None,
            input: LineEditor::new(),
            command_failed: false,
            path_completion: None,
            current,
            row: 0,
            track: 0,
            nibble: 0,
            track_view: Cell::new(0),
            brush_width: BrushWidth::One,
            brush_height: BrushHeight::One,
            selection: None,
            edit: None,
            edit_recorded: false,
            clipboard: NibbleClipboard::default(),
            offsets_visible: false,
            record_step: 1,
            transpose: 0,
            pattern_undo: HashMap::new(),
            pattern_struct_undo: UndoStack::new(64),
            module_id,
            code,
            code_scroll: 0,
            module_undo: HashMap::new(),
            code_struct_undo: UndoStack::new(64),
            chooser: None,
            chooser_clipboard: None,
            browser: None,
            midi: None,
            macro_host: None,
            project_commands: Vec::new(),
            macros_dirty: true,
            audio_config: mtrak_core::audio::AudioConfig::default(),
            audio: None,
            dsp_version: 0,
            path: None,
            quit: false,
            dirty: false,
            project_revision: 0,
            playing: false,
            playback: None,
            play_origin: AudioFrame(0),
            play_min_frame: AudioFrame(0),
            play_frame: 0,
            play_tick: 0,
            play_micros: 0.0,
            play_start_row: 0,
            playhead: 0,
            play_end_tick: 0,
            stop_reason: None,
            command_pause: None,
        }
    }

    /// The current project.
    pub fn project(&self) -> &mtrak_midi_io::Project {
        &self.project
    }

    /// The configured bounded audio limits.
    pub fn audio_config(&self) -> &mtrak_core::audio::AudioConfig {
        &self.audio_config
    }

    /// Replaces the bounded audio limits (from the command line).
    pub fn set_audio_config(&mut self, config: mtrak_core::audio::AudioConfig) {
        self.audio_config = config;
    }

    /// A revision counter bumped whenever the loaded project is replaced.
    pub fn project_revision(&self) -> u64 {
        self.project_revision
    }

    /// The active screen.
    pub fn screen(&self) -> Screen {
        self.screen
    }

    /// The current mode.
    pub fn mode(&self) -> Mode {
        self.mode
    }

    /// The current command line / editor buffer.
    pub fn input_text(&self) -> String {
        self.input.text()
    }

    /// The command cursor position.
    pub fn input_cursor(&self) -> usize {
        self.input.cursor()
    }

    /// The open path-completion menu as `(all candidates, matching indices,
    /// highlighted match)`.
    pub fn path_completions(&self) -> Option<(&[String], &[usize], usize)> {
        self.path_completion.as_ref().map(|completion| {
            (
                completion.all.as_slice(),
                completion.matches.as_slice(),
                completion.selected,
            )
        })
    }

    /// Whether the current command is in the failed (red) state.
    pub fn command_failed(&self) -> bool {
        self.command_failed
    }

    /// The current status message.
    pub fn message(&self) -> Option<&Message> {
        self.message.as_ref()
    }

    /// Whether the app should exit.
    pub fn should_quit(&self) -> bool {
        self.quit
    }

    /// Whether the project has unsaved changes.
    pub fn is_dirty(&self) -> bool {
        self.dirty
    }

    /// Whether playback is running.
    pub fn is_playing(&self) -> bool {
        self.playing
    }

    /// The highlighted playback row.
    pub fn playhead_row(&self) -> usize {
        self.playhead
    }

    /// The playback start row.
    pub fn start_row(&self) -> usize {
        self.play_start_row
    }

    /// The current pattern ID.
    pub fn current_pattern(&self) -> PatternId {
        self.current
    }

    /// The current pattern.
    pub fn pattern(&self) -> &Pattern {
        self.project
            .composition
            .pattern(self.current)
            .expect("current pattern always exists")
    }

    /// The commands registered by the project setup module.
    pub fn project_commands(&self) -> &[ProjectCommand] {
        &self.project_commands
    }

    /// Sets the project-defined commands (TUI-only).
    pub fn set_project_commands(&mut self, commands: Vec<ProjectCommand>) {
        self.project_commands = commands;
    }

    /// Installs a control-side MIDI sink.
    pub fn set_midi(&mut self, midi: Box<dyn MidiSink>) {
        self.midi = Some(midi);
    }

    /// Installs the control-side audio output handle.
    pub fn set_audio(&mut self, audio: AudioControl) {
        self.audio = Some(audio);
    }

    /// Publishes `runtime` as the next audio runtime version.
    pub fn publish_runtime(&mut self, runtime: mtrak_dsp::Runtime) -> Result<(), String> {
        let Some(audio) = self.audio.as_mut() else {
            return Ok(());
        };
        audio.publish(runtime).map_err(|error| error.to_string())?;
        self.dsp_version = self.dsp_version.saturating_add(1);
        Ok(())
    }

    /// The DSP runtime the playback side is currently driving, if any.
    ///
    /// Rebuilt from the installed macro host, so a diagnostic sees exactly the
    /// graphs a trigger can name.
    pub fn dsp_runtime(&self) -> Option<mtrak_dsp::Runtime> {
        self.macro_host.as_ref()?.runtime(self.dsp_version)
    }

    /// A snapshot of the audio runtime and DSP graphs for diagnostics.
    pub fn audio_status(&self) -> AudioStatus {
        let mut status = AudioStatus {
            runtime_version: self.dsp_version,
            ..AudioStatus::default()
        };
        if let Some(audio) = self.audio.as_ref() {
            let clock = audio.clock();
            status.connected = true;
            status.frames = clock.now_frames().value();
            status.quantum = clock.quantum();
            status.rate = clock.sample_rate();
            status.peak = clock.peak();
            status.queue_capacity = audio.queue_capacity();
            status.queue_used = audio.buffers_used();
            status.retired_versions = audio.retired_versions();
            status.faults = audio
                .faults()
                .raised()
                .into_iter()
                .map(|fault| FaultInfo {
                    kind: fault.kind(),
                    message: fault.message(),
                })
                .collect();
        }
        // Prefer the runtime the audio thread actually has. The host may hold a
        // newer build (or none at all), and a trigger can only name a graph the
        // published version carries.
        let published = self
            .audio
            .as_ref()
            .and_then(|audio| audio.current_runtime());
        let hosted = self.dsp_runtime();
        let runtime = published.as_deref().or(hosted.as_ref());
        if let Some(runtime) = runtime {
            status.runtime_version = runtime.version();
            status.graphs = runtime
                .graphs()
                .iter()
                .enumerate()
                .map(|(id, graph)| GraphStatus {
                    id: id as u32,
                    voices: graph.voices(),
                    mode: graph.mode().name(),
                    polyphonic: graph.is_polyphonic(),
                    inputs: graph.compiled().inputs.clone(),
                    operations: graph.compiled().instructions.len(),
                    mono_buffers: graph.compiled().mono_buffers,
                    state_words: graph.compiled().state_words,
                })
                .collect();
        }
        status
    }

    /// Clears every raised audio fault (a diagnostic reset).
    pub fn clear_audio_faults(&self) {
        if let Some(audio) = self.audio.as_ref() {
            audio.faults().clear();
        }
    }

    /// Installs the macro source used for rendering.
    pub fn set_macro_host(&mut self, source: Box<dyn MacroHost>) {
        self.macro_host = Some(source);
        self.macros_dirty = true;
    }

    /// Sets the current file path.
    pub fn set_path(&mut self, path: PathBuf) {
        self.path = Some(path);
    }

    /// The current file path, if any.
    pub fn path(&self) -> Option<&std::path::Path> {
        self.path.as_deref()
    }

    /// The filesystem browser, once the F2 screen has been opened.
    pub fn browser(&self) -> Option<&Browser> {
        self.browser.as_ref()
    }

    /// The composition-global settings.
    pub fn settings(&self) -> Settings {
        *self.project.composition.global_settings()
    }

    // --- Geometry -------------------------------------------------------------

    /// The number of nibbles in one cell (event, plus offset when visible).
    pub fn nibbles_per_cell(&self) -> usize {
        if self.offsets_visible {
            VALUE_NIBBLES + OFFSET_NIBBLES
        } else {
            VALUE_NIBBLES
        }
    }

    /// Whether offsets are visible.
    pub fn offsets_visible(&self) -> bool {
        self.offsets_visible
    }

    /// Whether the current musical mode follows the playhead.
    pub fn follows_playhead(&self) -> bool {
        self.mode.follows_playback()
    }

    /// The session-local recording step in rows.
    pub fn recording_step(&self) -> u8 {
        self.record_step
    }

    /// The session-local keyboard/input transpose in semitones.
    pub fn transpose(&self) -> i32 {
        self.transpose
    }

    /// Sets the keyboard transpose, clamped to the supported range.
    pub fn set_transpose(&mut self, semitones: i32) {
        self.transpose = semitones.clamp(MIN_TRANSPOSE, MAX_TRANSPOSE);
    }

    /// Changes the keyboard transpose by one octave.
    pub fn transpose_octave(&mut self, direction: i32) {
        let value = self
            .transpose
            .saturating_add(direction.signum() * TRANSPOSE_OCTAVE);
        self.set_transpose(value);
        self.set_message(format!("transpose {:+}", self.transpose), false);
    }

    /// The grid cursor as `(row, track, nibble)`.
    pub fn cursor(&self) -> (usize, usize, usize) {
        (self.row, self.track, self.nibble)
    }

    /// The brush width setting.
    pub fn brush_width(&self) -> BrushWidth {
        self.brush_width
    }

    /// The brush height setting.
    pub fn brush_height(&self) -> BrushHeight {
        self.brush_height
    }

    /// The selection, if any.
    pub fn selection(&self) -> Option<Selection> {
        self.selection
    }

    fn pattern_geometry(&self) -> (usize, usize) {
        (self.pattern().row_count(), self.pattern().track_count())
    }

    /// Returns and updates the horizontal track viewport origin while keeping
    /// the cursor visible. The origin is intentionally retained so moving back
    /// through a viewport does not make it follow the cursor unnecessarily.
    pub(crate) fn track_view_offset(&self, visible: usize) -> usize {
        let (_, tracks) = self.pattern_geometry();
        if tracks <= visible {
            self.track_view.set(0);
            return 0;
        }
        let visible = visible.max(1);
        let max = tracks - visible;
        let current = self.track_view.get().min(max);
        let offset = if self.track < current {
            self.track
        } else if self.track >= current + visible {
            (self.track + 1 - visible).min(max)
        } else {
            current
        };
        self.track_view.set(offset);
        offset
    }

    fn column_of(&self, track: usize, nibble: usize) -> usize {
        track * self.nibbles_per_cell() + nibble
    }

    fn cursor_column(&self) -> usize {
        self.column_of(self.track, self.nibble)
    }

    fn set_cursor_column(&mut self, column: usize) {
        let npc = self.nibbles_per_cell();
        let (_, tracks) = self.pattern_geometry();
        let max = tracks.saturating_mul(npc).saturating_sub(1);
        let column = column.min(max);
        self.track = column / npc;
        self.nibble = column % npc;
    }

    /// The inclusive brush rectangle derived from the logical cursor.
    ///
    /// Horizontal stages are cursor-aligned: one nibble, the byte containing
    /// the cursor, the event cell containing the cursor (or the whole cell with
    /// offsets when they are visible), and the entire row. The LPB height stage
    /// spans the LPB block that starts at the last multiple of LPB at or before
    /// the cursor row; the full height stage spans the whole pattern.
    pub fn brush_rect(&self) -> Rect {
        let npc = self.nibbles_per_cell().max(1);
        let (rows, tracks) = self.pattern_geometry();
        let rows = rows.max(1);
        let tracks = tracks.max(1);
        let total_cols = tracks * npc;
        let cursor_col = self.cursor_column().min(total_cols - 1);
        let cursor_row = self.row.min(rows - 1);
        let (left, right) = match self.brush_width {
            BrushWidth::One => (cursor_col, cursor_col),
            BrushWidth::Two => {
                let left = cursor_col & !1;
                (left, (left + 1).min(total_cols - 1))
            }
            BrushWidth::Eight => {
                let left = (cursor_col / npc) * npc;
                (left, (left + 7).min(total_cols - 1))
            }
            BrushWidth::Twelve => {
                let left = (cursor_col / npc) * npc;
                let span = if self.offsets_visible { 12 } else { 8 };
                (left, (left + span - 1).min(total_cols - 1))
            }
            BrushWidth::Full => (0, total_cols - 1),
        };
        let lpb = (self.pattern().lpb() as usize).max(1);
        let (top, bottom) = match self.brush_height {
            BrushHeight::One => (cursor_row, cursor_row),
            BrushHeight::Lpb => {
                let top = (cursor_row / lpb) * lpb;
                (top, (top + lpb - 1).min(rows - 1))
            }
            BrushHeight::Full => (0, rows - 1),
        };
        Rect {
            top,
            bottom,
            left,
            right,
        }
    }

    /// The exact byte-aligned selection bounds, if a selection is active.
    pub fn selection_bounds(&self) -> Option<Rect> {
        self.selection.map(|selection| selection.rect())
    }

    /// The byte-aligned rectangle Copy, Cut, and Clear act on.
    ///
    /// With an active selection this is the selection bounds; otherwise it is
    /// the brush rectangle rounded outward to complete bytes.
    pub fn operation_rect(&self) -> Rect {
        match self.selection_bounds() {
            Some(rect) => rect,
            None => {
                let rect = self.brush_rect();
                let (rows, tracks) = self.pattern_geometry();
                let max_col = tracks.max(1) * self.nibbles_per_cell().max(1);
                Rect {
                    top: rect.top.min(rows.saturating_sub(1)),
                    bottom: rect.bottom.min(rows.saturating_sub(1)),
                    left: rect.left & !1,
                    right: (rect.right | 1).min(max_col.saturating_sub(1)),
                }
            }
        }
    }

    /// The whole-cell rectangle Insert, Delete, and Backspace act on.
    pub fn cell_rect(&self) -> Rect {
        let npc = self.nibbles_per_cell().max(1);
        let base = match self.selection_bounds() {
            Some(rect) => rect,
            None => self.brush_rect(),
        };
        let (left, right) = base.tracks(npc);
        Rect {
            top: base.top,
            bottom: base.bottom,
            left: left * npc,
            right: right * npc + npc - 1,
        }
    }

    /// The whole-cell rectangle containing the logical cursor.
    fn cursor_cell_rect(&self) -> Rect {
        let npc = self.nibbles_per_cell().max(1);
        let (rows, _) = self.pattern_geometry();
        let row = self.row.min(rows.saturating_sub(1));
        let left = self.track * npc;
        Rect {
            top: row,
            bottom: row,
            left,
            right: left + npc - 1,
        }
    }

    /// Whether the active edit buffer's offset is out of range.
    pub fn offset_invalid(&self) -> bool {
        self.edit
            .as_ref()
            .map(|edit| edit.offset_invalid)
            .unwrap_or(false)
    }

    /// Renders a cell, including the active edit buffer and offset column.
    ///
    /// A committed cell always shows two raw macro-ID characters followed by
    /// six argument cells: the module's `display` result, the raw argument
    /// bytes when it has no display, or a fire-marker sentinel when the result
    /// is invalid. The active edit buffer is rendered from its nibbles so
    /// editing stays responsive and distinguishes blank from zero nibbles.
    pub fn cell_text(&self, row: usize, track: usize) -> String {
        if let Some(edit) = &self.edit {
            if edit.row == row && edit.track == track {
                return render_cell(
                    &edit.value_text(),
                    Some(&edit.offset_text()),
                    self.offsets_visible,
                );
            }
        }
        let Some(slot) = self.pattern().slot(row, track) else {
            return render_cell("········", Some("0000"), self.offsets_visible);
        };
        let field = match slot.value {
            None => "········".to_string(),
            Some(call) => self.render_call(row, track, call),
        };
        let offset = format!("{:04X}", slot.offset);
        render_cell(&field, Some(&offset), self.offsets_visible)
    }

    /// The eight-cell event field for one committed macro call.
    fn render_call(&self, row: usize, track: usize, call: MacroCall) -> String {
        let id = format!("{:02X}", call.id);
        let args = match self.macro_host.as_ref() {
            Some(source) => {
                let tick = self
                    .pattern()
                    .slot_tick(row, track, self.project.composition.tpb())
                    .unwrap_or(0);
                let ctx = DisplayCtx {
                    track,
                    tick,
                    seed: self.project.composition.seed(),
                    settings: *self.project.composition.global_settings(),
                };
                match source.display(call, ctx) {
                    DisplayResult::Text(text) => text,
                    DisplayResult::NoDisplay => raw_args(call),
                    DisplayResult::Error => return format!("{id}🔥🔥🔥"),
                }
            }
            None => raw_args(call),
        };
        let width = ratatui::text::Span::raw(&args).width();
        if width > 6 {
            return format!("{id}🔥🔥🔥");
        }
        let mut out = id;
        out.push_str(&args);
        for _ in width..6 {
            out.push('·');
        }
        out
    }

    // --- Navigation -----------------------------------------------------------

    fn clamp_cursor(&mut self) {
        let (rows, tracks) = self.pattern_geometry();
        self.row = self.row.min(rows.saturating_sub(1));
        self.track = self.track.min(tracks.saturating_sub(1));
        self.nibble = self.nibble.min(self.nibbles_per_cell().saturating_sub(1));
    }

    fn move_left(&mut self) {
        if self.nibble > 0 {
            self.nibble -= 1;
        } else if self.track > 0 {
            self.track -= 1;
            self.nibble = self.nibbles_per_cell() - 1;
        }
    }

    fn move_right(&mut self) {
        let (_, tracks) = self.pattern_geometry();
        if self.nibble + 1 < self.nibbles_per_cell() {
            self.nibble += 1;
        } else if self.track + 1 < tracks {
            self.track += 1;
            self.nibble = 0;
        }
    }

    /// Moves the logical cursor horizontally by the current brush width.
    fn move_horizontal_brush(&mut self, direction: isize) {
        let npc = self.nibbles_per_cell().max(1);
        let (_, tracks) = self.pattern_geometry();
        let total = tracks.saturating_mul(npc).max(1);
        let width = self.brush_width.nibbles(npc, tracks).max(1);
        let current = self.cursor_column().min(total - 1);
        let target = if direction < 0 {
            current.saturating_sub(width)
        } else {
            current.saturating_add(width).min(total - 1)
        };
        self.set_cursor_column(target);
    }

    /// Moves the logical cursor vertically by the current brush height.
    fn move_vertical_brush(&mut self, direction: isize) {
        let (rows, _) = self.pattern_geometry();
        let rows = rows.max(1);
        let height = self
            .brush_height
            .cells(self.pattern().lpb() as usize, rows)
            .max(1);
        if direction < 0 {
            self.row = self.row.saturating_sub(height);
        } else {
            self.row = self.row.saturating_add(height).min(rows - 1);
        }
    }

    /// Applies a navigation or editing action.
    pub fn apply(&mut self, action: Action) {
        // Screen-independent actions.
        match action {
            Action::HelpScreen => return self.switch_screen(Screen::Help),
            Action::FileBrowserScreen => return self.switch_screen(Screen::Browser),
            Action::PatternScreen => return self.switch_screen(Screen::Pattern),
            Action::CodeScreen => return self.switch_screen(Screen::Code),
            Action::OpenChooser => return self.open_chooser(),
            Action::ReloadMacros => return self.reload_macros(),
            Action::Quit => {
                // Quitting is a user-initiated stop: do not leave notes
                // ringing behind us.
                self.stop_playback_and_release();
                self.quit = true;
                return;
            }
            Action::Save => {
                let _ = self.save(None);
                return;
            }
            Action::AllNotesOff => {
                self.all_notes_off();
                return;
            }
            _ => {}
        }
        if self.screen != Screen::Pattern {
            return;
        }
        // Page size is navigation geometry, not selection geometry. Including
        // the active selection here makes repeated Shift+PgUp/PgDn grow by an
        // ever larger number of rows.
        let page = (self.pattern().lpb() as usize)
            .max(self.brush_rect().height())
            .max(1);
        let (rows, tracks) = self.pattern_geometry();
        let editing = self.mode.is_editing();
        match action {
            Action::MoveLeft => {
                self.cancel_selection();
                if self.mode.follows_playback() {
                    // PLAY/REC navigate whole tracks and keep the nibble.
                    self.track = self.track.saturating_sub(1);
                } else if editing {
                    self.move_horizontal_brush(-1);
                } else {
                    self.move_left();
                }
                self.sync_edit();
            }
            Action::MoveRight => {
                self.cancel_selection();
                if self.mode.follows_playback() {
                    self.track = (self.track + 1).min(tracks.saturating_sub(1));
                } else if editing {
                    self.move_horizontal_brush(1);
                } else {
                    self.move_right();
                }
                self.sync_edit();
            }
            Action::MoveUp => {
                self.cancel_selection();
                if editing {
                    self.move_vertical_brush(-1);
                } else {
                    self.row = self.row.saturating_sub(1);
                }
                self.sync_edit();
            }
            Action::MoveDown => {
                self.cancel_selection();
                if editing {
                    self.move_vertical_brush(1);
                } else {
                    self.row = (self.row + 1).min(rows.saturating_sub(1));
                }
                self.sync_edit();
            }
            Action::SelectPageUp => {
                if editing {
                    self.extend_selection_by_steps(-1, page);
                }
            }
            Action::SelectPageDown => {
                if editing {
                    self.extend_selection_by_steps(1, page);
                }
            }
            Action::SelectHome => {
                if editing {
                    self.extend_selection_to_row(-1, 0);
                }
            }
            Action::SelectEnd => {
                if editing {
                    self.extend_selection_to_row(1, rows.saturating_sub(1));
                }
            }
            Action::PageUp => {
                self.cancel_selection();
                self.row = self.row.saturating_sub(page);
                self.sync_edit();
            }
            Action::PageDown => {
                self.cancel_selection();
                self.row = (self.row + page).min(rows.saturating_sub(1));
                self.sync_edit();
            }
            Action::Home => {
                self.cancel_selection();
                self.row = 0;
                self.sync_edit();
            }
            Action::End => {
                self.cancel_selection();
                self.row = rows.saturating_sub(1);
                self.sync_edit();
            }
            Action::TopLeft => {
                self.cancel_selection();
                self.row = 0;
                self.track = 0;
                self.nibble = 0;
                self.sync_edit();
            }
            Action::BottomRight => {
                self.cancel_selection();
                self.row = rows.saturating_sub(1);
                self.track = tracks.saturating_sub(1);
                self.nibble = self.nibbles_per_cell() - 1;
                self.sync_edit();
            }
            Action::NextTrack => {
                self.cancel_selection();
                self.track = (self.track + 1).min(tracks.saturating_sub(1));
                self.sync_edit();
            }
            Action::PrevTrack => {
                self.cancel_selection();
                self.track = self.track.saturating_sub(1);
                self.sync_edit();
            }
            Action::TrackInsert => {
                if editing {
                    self.insert_track();
                }
            }
            Action::TrackDelete => {
                if editing {
                    self.delete_track();
                }
            }
            Action::BrushWider => {
                if editing {
                    self.cancel_selection();
                    self.brush_width = self.brush_width.grow(self.offsets_visible);
                }
            }
            Action::BrushNarrower => {
                if editing {
                    self.cancel_selection();
                    self.brush_width = self.brush_width.shrink(self.offsets_visible);
                }
            }
            Action::BrushTaller => {
                if editing {
                    self.cancel_selection();
                    self.brush_height = self.brush_height.grow();
                }
            }
            Action::BrushShorter => {
                if editing {
                    self.cancel_selection();
                    self.brush_height = self.brush_height.shrink();
                }
            }
            Action::SelectLeft | Action::SelectRight | Action::SelectUp | Action::SelectDown => {
                if editing {
                    match action {
                        Action::SelectLeft => self.extend_selection(-1, 0),
                        Action::SelectRight => self.extend_selection(1, 0),
                        Action::SelectUp => self.extend_selection(0, -1),
                        _ => self.extend_selection(0, 1),
                    }
                }
            }
            Action::InsertBlock => {
                if editing {
                    self.insert_block();
                }
            }
            Action::DeleteBlock => {
                if editing {
                    self.delete_block();
                }
            }
            Action::BackspaceBlock => {
                if editing {
                    self.backspace_block();
                }
            }
            Action::ClearBlock => self.clear_block(),
            Action::CancelSelection => {
                self.cancel_selection();
                self.brush_width = BrushWidth::One;
                self.brush_height = BrushHeight::One;
            }
            Action::Cut => {
                if editing {
                    self.cut();
                }
            }
            Action::Copy => {
                if editing {
                    self.copy();
                }
            }
            Action::Paste => {
                if editing {
                    self.paste();
                }
            }
            Action::ToggleOffsets => {
                if editing {
                    self.toggle_offsets();
                }
            }
            Action::TogglePlay => self.toggle_playback(),
            Action::SetStartRow => self.play_start_row = self.row,
            Action::SetRecordStep(step) => self.record_step = step,
            Action::TransposeDown => self.transpose_octave(-1),
            Action::TransposeUp => self.transpose_octave(1),
            Action::CommandMode => self.enter_command_mode(),
            Action::PlayMode => self.set_mode(Mode::Play),
            Action::RecMode => self.set_mode(Mode::Rec),
            Action::EditMode => self.set_mode(Mode::Edit),
            Action::Undo => self.undo(),
            Action::Redo => self.redo(),
            Action::HelpScreen
            | Action::FileBrowserScreen
            | Action::PatternScreen
            | Action::CodeScreen
            | Action::OpenChooser
            | Action::ReloadMacros
            | Action::Quit
            | Action::Save
            | Action::AllNotesOff => {}
        }
        if self.mode.follows_playback() && self.playing {
            self.row = self.playhead.min(rows.saturating_sub(1));
            self.selection = None;
        }
    }

    /// Creates a fresh selection at the cursor with the current brush size.
    ///
    /// The first Shift+Arrow only starts the selection; later presses extend
    /// it. The initial horizontal bounds are rounded outward to complete
    /// bytes. A one-nibble brush whose anchor sits on the second nibble of a
    /// byte includes the following byte, matching the documented examples.
    fn create_selection(&mut self, dcol: isize, drow: isize) {
        let npc = self.nibbles_per_cell().max(1);
        let (rows, tracks) = self.pattern_geometry();
        let rows = rows.max(1);
        let total_cols = tracks.max(1) * npc;
        let anchor_row = self.row.min(rows - 1);
        let anchor_col = self.cursor_column().min(total_cols - 1);
        let brush_width = self.brush_width.nibbles(npc, tracks).max(1);
        let brush_height = self
            .brush_height
            .cells(self.pattern().lpb() as usize, rows)
            .max(1);
        // Cell-wide brushes start on the whole cell containing the anchor so
        // that growing left and right moves by whole cells symmetrically. The
        // narrower stages keep the byte-aligned behavior.
        let (left, right) = match self.brush_width {
            BrushWidth::Full => (0, total_cols - 1),
            BrushWidth::Eight | BrushWidth::Twelve => {
                let left = (anchor_col / npc) * npc;
                (left, (left + brush_width - 1).min(total_cols - 1))
            }
            _ => {
                let left = anchor_col & !1;
                // Growing right from the second nibble of a one-nibble brush
                // includes the following byte, matching the documented
                // examples. Growing left keeps the anchor's own byte. Other
                // brushes round the brush block itself outward, which is not
                // the same as rounding `anchor_col + width` when the anchor
                // sits on the second nibble of a byte.
                let right = if dcol > 0 && brush_width == 1 && anchor_col % 2 == 1 {
                    (anchor_col + 1) | 1
                } else {
                    (left + brush_width - 1) | 1
                };
                (left, right.min(total_cols - 1))
            }
        };
        // Match the vertical origin used by `brush_rect()`: LPB brushes are
        // aligned to their LPB block and full-height brushes cover the whole
        // pattern. The cursor/anchor remains at the original logical row.
        let (brush_top, brush_bottom) = match self.brush_height {
            BrushHeight::One => (anchor_row, anchor_row),
            BrushHeight::Lpb => {
                let lpb = (self.pattern().lpb() as usize).max(1);
                let top = (anchor_row / lpb) * lpb;
                (top, (top + brush_height - 1).min(rows - 1))
            }
            BrushHeight::Full => (0, rows - 1),
        };
        let hdir = dcol.signum();
        let vdir = drow.signum();
        let head = (
            match vdir {
                1 => brush_bottom,
                -1 => brush_top,
                _ => anchor_row,
            },
            match hdir {
                1 => right,
                -1 => left,
                _ => anchor_col,
            },
        );
        self.selection = Some(Selection {
            anchor: (anchor_row, anchor_col),
            head,
            bounds: Rect {
                top: brush_top,
                bottom: brush_bottom,
                left,
                right,
            },
            brush_width,
            brush_height,
            brush_top,
            brush_bottom,
            cell_nibbles: npc,
            hdir,
            vdir,
        });
        self.row = head.0;
        self.set_cursor_column(head.1);
        self.sync_edit();
    }

    fn extend_selection(&mut self, dcol: isize, drow: isize) {
        if self.selection.is_none() {
            self.create_selection(dcol, drow);
            return;
        }
        let mut selection = self.selection.expect("selection exists");
        let npc = selection.cell_nibbles.max(1);
        let (rows, tracks) = self.pattern_geometry();
        let rows = rows.max(1);
        let total_cols = tracks.max(1) * npc;

        if dcol != 0 {
            let dir = dcol.signum();
            if selection.hdir == 0 {
                selection.hdir = dir;
                grow_horizontal(&mut selection, dir, npc, total_cols);
            } else if selection.hdir == dir {
                grow_horizontal(&mut selection, dir, npc, total_cols);
            } else if !shrink_horizontal(&mut selection) {
                selection.hdir = 0;
            }
        }

        if drow != 0 {
            let dir = drow.signum();
            if selection.vdir == 0 {
                selection.vdir = dir;
                grow_vertical(&mut selection, dir, rows);
            } else if selection.vdir == dir {
                grow_vertical(&mut selection, dir, rows);
            } else if !shrink_vertical(&mut selection) {
                selection.vdir = 0;
            }
        }

        selection.head = (
            match selection.vdir {
                1 => selection.bounds.bottom,
                -1 => selection.bounds.top,
                _ => selection.anchor.0,
            },
            match selection.hdir {
                1 => selection.bounds.right,
                -1 => selection.bounds.left,
                _ => selection.anchor.1,
            },
        );
        self.selection = Some(selection);
        let head = selection.head;
        self.row = head.0.min(rows - 1);
        self.set_cursor_column(head.1);
        self.sync_edit();
    }

    /// Extends a selection by `steps` vertical brush increments.
    fn extend_selection_by_steps(&mut self, drow: isize, steps: usize) {
        if self.selection.is_none() {
            self.create_selection(0, drow);
        }
        for _ in 0..steps {
            let before = self.selection;
            self.extend_selection(0, drow);
            if self.selection == before {
                break;
            }
        }
    }

    /// Extends or shrinks a selection until its logical head reaches a row
    /// boundary. This intentionally keeps the selection active even when the
    /// head is already at the boundary.
    fn extend_selection_to_row(&mut self, drow: isize, target: usize) {
        if self.selection.is_none() {
            self.create_selection(0, drow);
        }
        loop {
            let Some(selection) = self.selection else {
                break;
            };
            if selection.head.0 == target {
                break;
            }
            let before = selection;
            self.extend_selection(0, drow);
            if self.selection == Some(before) {
                break;
            }
        }
    }

    // --- Edit buffers ---------------------------------------------------------

    /// Finalizes the active cell buffer and opens one for the new cursor cell.
    fn sync_edit(&mut self) {
        if let Some(edit) = self.edit.take() {
            self.commit_edit(edit);
        }
        self.edit_recorded = false;
        if !self.mode.is_editing() {
            return;
        }
        let (row, track) = (self.row, self.track);
        let Some(slot) = self.pattern().slot(row, track) else {
            return;
        };
        self.edit = Some(CellEdit::from_slot(row, track, slot, self.offsets_visible));
    }

    fn commit_edit(&mut self, edit: CellEdit) {
        let event = edit.finalize_value();
        let row_ticks =
            row_ticks(self.project.composition.tpb(), self.pattern().lpb()).unwrap_or(1);
        let existing_offset = self
            .pattern()
            .slot(edit.row, edit.track)
            .map(|slot| slot.offset)
            .unwrap_or(0);
        let offset = if self.offsets_visible {
            edit.finalize_offset(row_ticks)
        } else {
            existing_offset
        };
        if let Some(slot) = self
            .project
            .composition
            .pattern_mut(self.current)
            .and_then(|pattern| pattern.slot_mut(edit.row, edit.track))
        {
            slot.value = event;
            slot.offset = if slot.value.is_none() { 0 } else { offset };
        }
    }

    fn record_edit_session(&mut self) {
        if !self.edit_recorded {
            self.record_pattern();
            self.edit_recorded = true;
        }
    }

    /// Types one hexadecimal nibble at the cursor.
    pub fn type_nibble(&mut self, value: u8) {
        if self.edit.is_none() {
            self.sync_edit();
        }
        if self.edit.is_none() {
            return;
        }
        self.record_edit_session();
        let (row, track, offset_visible, nibble) = {
            let edit = self.edit.as_mut().expect("edit buffer exists");
            edit.set_nibble(self.nibble, value);
            (edit.row, edit.track, edit.offset_visible, self.nibble)
        };
        // Attempt immediate conversion into the committed slot.
        if let Some(event) = self.edit.as_ref().and_then(|edit| edit.try_value()) {
            if let Some(slot) = self
                .project
                .composition
                .pattern_mut(self.current)
                .and_then(|pattern| pattern.slot_mut(row, track))
            {
                slot.value = Some(event);
            }
        }
        if offset_visible && nibble >= VALUE_NIBBLES {
            let row_ticks =
                row_ticks(self.project.composition.tpb(), self.pattern().lpb()).unwrap_or(1);
            let valid = self
                .edit
                .as_ref()
                .and_then(|edit| edit.try_offset(row_ticks));
            if let Some(edit) = self.edit.as_mut() {
                edit.offset_invalid = valid.is_none();
            }
            if let Some(value) = valid {
                if let Some(slot) = self
                    .project
                    .composition
                    .pattern_mut(self.current)
                    .and_then(|pattern| pattern.slot_mut(row, track))
                {
                    slot.offset = value;
                }
            }
        }
        self.dirty = true;
        // Advance the nibble cursor, wrapping to the next track.
        self.move_right();
        if (self.row, self.track) != (row, track) {
            self.sync_edit();
        }
    }

    fn cancel_selection(&mut self) {
        self.selection = None;
    }

    fn toggle_offsets(&mut self) {
        self.sync_edit();
        self.offsets_visible = !self.offsets_visible;
        if !self.offsets_visible {
            self.brush_width = self.brush_width.hide_offsets();
        }
        self.selection = None;
        self.nibble = 0;
        self.sync_edit();
    }

    // --- Blocks ---------------------------------------------------------------

    fn record_pattern(&mut self) {
        if let Some(pattern) = self.project.composition.pattern(self.current).cloned() {
            self.pattern_undo
                .entry(self.current)
                .or_insert_with(|| UndoStack::new(64))
                .record(pattern);
        }
        self.dirty = true;
    }

    /// Grows an active selection's visible bounds to the operation rectangle.
    fn expand_visible_selection(&mut self, rect: Rect) {
        if let Some(mut selection) = self.selection {
            selection.bounds = rect;
            self.selection = Some(selection);
        }
    }

    fn insert_block(&mut self) {
        let rect = self.cell_rect();
        self.expand_visible_selection(rect);
        let (left, right) = rect.tracks(self.nibbles_per_cell());
        let height = rect.height();
        self.sync_edit();
        self.record_pattern();
        let rows = self.pattern().row_count();
        let pattern = self
            .project
            .composition
            .pattern_mut(self.current)
            .expect("current pattern");
        for track in left..=right {
            for row in (rect.top + height..rows).rev() {
                let moved = pattern
                    .slot(row - height, track)
                    .cloned()
                    .unwrap_or_default();
                if let Some(slot) = pattern.slot_mut(row, track) {
                    *slot = moved;
                }
            }
            for row in rect.top..(rect.top + height).min(rows) {
                if let Some(slot) = pattern.slot_mut(row, track) {
                    *slot = Slot::empty();
                }
            }
        }
        self.after_pattern_change_keep_selection();
    }

    fn delete_block(&mut self) {
        let rect = self.cell_rect();
        self.expand_visible_selection(rect);
        let (left, right) = rect.tracks(self.nibbles_per_cell());
        self.delete_rows(rect.top, rect.height(), left, right, true);
    }

    /// Deletes the nibble left of the cursor and steps the cursor back.
    ///
    /// Returns `false` at the first nibble (or when the cell cannot be edited
    /// nibble by nibble), so block Backspace can take over.
    fn backspace_nibble(&mut self) -> bool {
        if self.selection_bounds().is_some() {
            return false;
        }
        if self.nibble == 0 {
            // Nothing is left of the cursor. A cell modified in this session
            // swallows Backspace; untouched cells keep the structural delete.
            return self.edit_recorded;
        }
        if self.edit.is_none() {
            self.sync_edit();
        }
        if self.edit.is_none() {
            return false;
        }
        let (row, track, offset_visible) = {
            let edit = self.edit.as_ref().expect("edit buffer exists");
            (edit.row, edit.track, edit.offset_visible)
        };
        self.record_edit_session();
        let index = self.nibble - 1;
        if let Some(edit) = self.edit.as_mut() {
            edit.clear_nibble(index);
        }
        if let Some(event) = self.edit.as_ref().and_then(|edit| edit.try_value()) {
            if let Some(slot) = self
                .project
                .composition
                .pattern_mut(self.current)
                .and_then(|pattern| pattern.slot_mut(row, track))
            {
                slot.value = Some(event);
            }
        }
        if offset_visible && index >= VALUE_NIBBLES {
            let row_ticks =
                row_ticks(self.project.composition.tpb(), self.pattern().lpb()).unwrap_or(1);
            let valid = self
                .edit
                .as_ref()
                .and_then(|edit| edit.try_offset(row_ticks));
            if let Some(edit) = self.edit.as_mut() {
                edit.offset_invalid = valid.is_none();
            }
            if let Some(value) = valid {
                if let Some(slot) = self
                    .project
                    .composition
                    .pattern_mut(self.current)
                    .and_then(|pattern| pattern.slot_mut(row, track))
                {
                    slot.offset = value;
                }
            }
        }
        self.nibble = index;
        self.dirty = true;
        true
    }

    fn backspace_block(&mut self) {
        let rect = self.cell_rect();
        self.expand_visible_selection(rect);
        let (left, right) = rect.tracks(self.nibbles_per_cell());
        let height = rect.height();
        let start = rect.top.saturating_sub(height);
        // The cells at and below the cursor shift up, so the cursor steps up
        // with them. A selection keeps its anchor and leaves the cursor alone.
        if self.selection.is_none() {
            self.row = self.row.saturating_sub(height);
        }
        self.delete_rows(start, height, left, right, true);
    }

    fn delete_rows(
        &mut self,
        start: usize,
        height: usize,
        left: usize,
        right: usize,
        keep_selection: bool,
    ) {
        self.sync_edit();
        self.record_pattern();
        let rows = self.pattern().row_count();
        let pattern = self
            .project
            .composition
            .pattern_mut(self.current)
            .expect("current pattern");
        for track in left..=right {
            for row in start..rows.saturating_sub(height) {
                let moved = pattern
                    .slot(row + height, track)
                    .cloned()
                    .unwrap_or_default();
                if let Some(slot) = pattern.slot_mut(row, track) {
                    *slot = moved;
                }
            }
            for row in rows.saturating_sub(height)..rows {
                if let Some(slot) = pattern.slot_mut(row, track) {
                    *slot = Slot::empty();
                }
            }
        }
        if keep_selection {
            self.after_pattern_change_keep_selection();
        } else {
            self.after_pattern_change();
        }
    }

    /// Clears the byte-aligned rectangle, preserving unselected bytes.
    fn clear_rect(&mut self, rect: Rect) {
        let npc = self.nibbles_per_cell().max(1);
        let offsets_visible = self.offsets_visible;
        let row_ticks =
            row_ticks(self.project.composition.tpb(), self.pattern().lpb()).unwrap_or(1);
        let (left_track, right_track) = rect.tracks(npc);
        let pattern = self
            .project
            .composition
            .pattern_mut(self.current)
            .expect("current pattern");
        for row in rect.top..=rect.bottom {
            for track in left_track..=right_track {
                let cell_start = track * npc;
                let cell_end = cell_start + npc - 1;
                let sel_left = rect.left.max(cell_start);
                let sel_right = rect.right.min(cell_end);
                if sel_left > sel_right {
                    continue;
                }
                let Some(slot) = pattern.slot_mut(row, track) else {
                    continue;
                };
                let full_cell = sel_left == cell_start && sel_right == cell_end;
                let status_selected = sel_left <= cell_start + 1;
                if full_cell || status_selected {
                    *slot = Slot::empty();
                    continue;
                }
                let mut edit = CellEdit::from_slot(row, track, slot, offsets_visible);
                for col in sel_left..=sel_right {
                    let nibble = col - cell_start;
                    if nibble < VALUE_NIBBLES {
                        edit.value[nibble] = Some(0);
                    } else if offsets_visible {
                        edit.offset[nibble - VALUE_NIBBLES] = Some(0);
                    }
                }
                let event = edit.finalize_value();
                let offset = if offsets_visible {
                    edit.finalize_offset(row_ticks)
                } else {
                    slot.offset
                };
                slot.value = event;
                slot.offset = if slot.value.is_none() { 0 } else { offset };
            }
        }
    }

    fn clear_block(&mut self) {
        // PLAY/REC have no brush or selection, so `.` means the cursor cell.
        let rect = if self.mode.is_editing() {
            self.operation_rect()
        } else {
            self.cursor_cell_rect()
        };
        self.sync_edit();
        self.record_pattern();
        self.clear_rect(rect);
        self.after_pattern_change();
        if self.playing {
            self.rebuild_future_stream();
        }
    }

    fn copy(&mut self) {
        let rect = self.operation_rect();
        self.clipboard = NibbleClipboard::from_pattern(
            self.pattern(),
            rect.top,
            rect.bottom,
            rect.left,
            rect.right,
            self.offsets_visible,
        );
        self.set_message(
            format!(
                "copied {}x{} nibbles",
                self.clipboard.height(),
                self.clipboard.width()
            ),
            false,
        );
    }

    fn cut(&mut self) {
        let rect = self.operation_rect();
        self.clipboard = NibbleClipboard::from_pattern(
            self.pattern(),
            rect.top,
            rect.bottom,
            rect.left,
            rect.right,
            self.offsets_visible,
        );
        self.sync_edit();
        self.record_pattern();
        self.clear_rect(rect);
        self.after_pattern_change();
    }

    fn paste(&mut self) {
        if self.clipboard.is_empty() {
            return;
        }
        self.sync_edit();
        let npc = self.nibbles_per_cell().max(1);
        let offsets_visible = self.offsets_visible;
        let (rows, tracks) = self.pattern_geometry();
        let clip = self.selection_bounds();
        let (origin_row, origin_col) = match clip {
            Some(rect) => (rect.top, rect.left),
            None => (self.row, self.cursor_column()),
        };
        let mut writes: BTreeMap<(usize, usize), CellEdit> = BTreeMap::new();
        for (dr, dest_col, value) in self
            .clipboard
            .mapped_columns(origin_col, npc, offsets_visible)
        {
            let row = origin_row + dr;
            let track = dest_col / npc;
            let dest_nib = dest_col % npc;
            if row >= rows || track >= tracks {
                continue;
            }
            if let Some(rect) = clip {
                if row < rect.top
                    || row > rect.bottom
                    || dest_col < rect.left
                    || dest_col > rect.right
                {
                    continue;
                }
            }
            let entry = writes
                .entry((row, track))
                .or_insert_with(|| destination_edit(self.pattern(), row, track, offsets_visible));
            entry.set_nibble(dest_nib, value);
        }
        if writes.is_empty() {
            return;
        }
        self.record_pattern();
        let row_ticks =
            row_ticks(self.project.composition.tpb(), self.pattern().lpb()).unwrap_or(1);
        let offsets_included = self.clipboard.offsets_included;
        let pattern = self
            .project
            .composition
            .pattern_mut(self.current)
            .expect("current pattern");
        for ((row, track), edit) in writes {
            let event = edit.finalize_value();
            let existing = pattern
                .slot(row, track)
                .map(|slot| slot.offset)
                .unwrap_or(0);
            let offset = if offsets_included && offsets_visible {
                edit.finalize_offset(row_ticks)
            } else {
                existing
            };
            if let Some(slot) = pattern.slot_mut(row, track) {
                slot.value = event;
                slot.offset = if slot.value.is_none() { 0 } else { offset };
            }
        }
        self.after_pattern_change();
    }

    fn insert_track(&mut self) {
        let tracks = self.pattern().track_count();
        self.sync_edit();
        self.record_pattern();
        self.cancel_selection();
        let pattern = self
            .project
            .composition
            .pattern_mut(self.current)
            .expect("current pattern");
        let _ = pattern.resize_tracks(tracks + 1);
        self.clamp_cursor();
    }

    fn delete_track(&mut self) {
        let tracks = self.pattern().track_count();
        if tracks <= 1 {
            return;
        }
        self.sync_edit();
        self.record_pattern();
        self.cancel_selection();
        let pattern = self
            .project
            .composition
            .pattern_mut(self.current)
            .expect("current pattern");
        let _ = pattern.resize_tracks(tracks - 1);
        self.clamp_cursor();
        self.sync_edit();
    }

    fn after_pattern_change(&mut self) {
        self.finish_pattern_change(false);
    }

    fn after_pattern_change_keep_selection(&mut self) {
        self.finish_pattern_change(true);
    }

    fn finish_pattern_change(&mut self, keep_selection: bool) {
        self.clamp_cursor();
        if !keep_selection {
            self.selection = None;
        }
        self.edit = None;
        self.edit_recorded = false;
        self.sync_edit();
        self.dirty = true;
    }

    // --- Note entry -----------------------------------------------------------

    /// Handles a note key in PLAY or REC, returning whether it was consumed.
    pub fn note_key(&mut self, c: char) -> bool {
        match self.mode {
            Mode::Play => {
                let Some(note) = self.note_for_key(c) else {
                    return false;
                };
                let (channel, velocity) = self.note_defaults();
                self.audition(note, channel, velocity);
                true
            }
            Mode::Rec => {
                let Some(note) = self.note_for_key(c) else {
                    return false;
                };
                let (channel, velocity) = self.note_defaults();
                // Send first so live recording cannot be delayed by the
                // future-stream rebuild.
                self.audition(note, channel, velocity);
                if self.playing {
                    self.record_live(note, channel, velocity);
                } else {
                    self.record_step(note, channel, velocity);
                }
                true
            }
            _ => false,
        }
    }

    /// Resolves a keyboard character to a MIDI note in the selected scale.
    fn note_for_key(&self, c: char) -> Option<u8> {
        let settings = self.settings();
        let mapping = if settings.is_chromatic() {
            chromatic_map()
        } else {
            scale_map()
        };
        mapping
            .iter()
            .find(|(key, _)| *key == c)
            .map(|(_, degree)| settings.degree_to_note(*degree))
            .map(|note| (i32::from(note) + self.transpose).clamp(0, 127) as u8)
    }

    /// Writes one stopped-REC note and advances by the recording step.
    fn record_step(&mut self, note: u8, channel: u8, velocity: u8) {
        let (rows, _) = self.pattern_geometry();
        self.record_pattern();
        self.edit = None;
        self.edit_recorded = false;
        let call = MacroCall::new(0x00, 0x90 | (channel & 0x0F), note, velocity);
        if let Some(slot) = self
            .project
            .composition
            .pattern_mut(self.current)
            .and_then(|pattern| pattern.slot_mut(self.row, self.track))
        {
            slot.value = Some(call);
            slot.offset = 0;
        }
        self.dirty = true;
        self.row = self
            .row
            .saturating_add(usize::from(self.record_step))
            .min(rows.saturating_sub(1));
    }

    /// Writes one live-REC note at the current playhead position.
    fn record_live(&mut self, note: u8, channel: u8, velocity: u8) {
        let (rows, _) = self.pattern_geometry();
        let row = self.playhead.min(rows.saturating_sub(1));
        let row_len = row_ticks(self.project.composition.tpb(), self.pattern().lpb()).unwrap_or(1);
        let row_start = row as u64 * row_len as u64;
        let offset = self.play_tick.saturating_sub(row_start).min(row_len as u64) as u32;
        self.row = row;
        self.record_pattern();
        self.edit = None;
        self.edit_recorded = false;
        let call = MacroCall::new(0x00, 0x90 | (channel & 0x0F), note, velocity);
        if let Some(slot) = self
            .project
            .composition
            .pattern_mut(self.current)
            .and_then(|pattern| pattern.slot_mut(row, self.track))
        {
            slot.value = Some(call);
            slot.offset = offset;
        }
        self.dirty = true;
        self.rebuild_future_stream();
    }

    /// Discards the not-yet-emitted tail and re-renders from the current tick.
    ///
    /// Every event at or before `play_tick` has already been sent, so the
    /// rebuilt stream starts strictly after it. This removes replaced pending
    /// events and macro-generated descendants, and never resends the note that
    /// live recording just auditioned.
    fn rebuild_future_stream(&mut self) {
        if !self.playing {
            return;
        }
        // Discard the un-emitted tail and re-arm the renderer from the current
        // row; anything mapped before the playback clock is dropped.
        self.arm_playback(self.playhead);
    }

    /// The channel and velocity a new note inherits.
    ///
    /// Each value is found independently by scanning the selected track from
    /// the current row toward earlier rows. A channel-voice event supplies its
    /// channel; a note-on/note-off also supplies its velocity. Missing parts
    /// fall back to channel 0 and velocity 100.
    fn note_defaults(&self) -> (u8, u8) {
        let mut channel = 0;
        let mut velocity = 100;
        let mut channel_found = false;
        let mut velocity_found = false;
        for row in (0..=self.row).rev() {
            let Some(slot) = self.pattern().slot(row, self.track) else {
                continue;
            };
            // Only module-`00` raw-MIDI calls supply note defaults.
            let Some(call) = slot.value else {
                continue;
            };
            if call.id != 0x00 || !(0x80..=0xEF).contains(&call.arg1) {
                continue;
            }
            if !channel_found {
                channel = call.arg1 & 0x0F;
                channel_found = true;
            }
            let kind = call.arg1 >> 4;
            if !velocity_found && matches!(kind, 0x8 | 0x9) {
                velocity = call.arg3;
                velocity_found = true;
            }
            if channel_found && velocity_found {
                break;
            }
        }
        (channel, velocity)
    }

    /// Plays a note while entering it.
    ///
    /// Only the note-on is sent: a note-off right behind it would cut the note
    /// off before it is heard. A note that keeps ringing can be silenced with
    /// Alt+. (All Notes Off).
    fn audition(&mut self, note: u8, channel: u8, velocity: u8) {
        let on = Event::Channel(ChannelMessage::with_data(
            ChannelKind::NoteOn,
            channel,
            note,
            Some(velocity),
        ));
        self.send(&on);
    }

    fn send(&mut self, event: &Event) {
        if let Some(midi) = self.midi.as_deref_mut() {
            midi.send_event(event);
        } else if let Some(audio) = self.audio.as_mut() {
            audio.send_midi(event);
        }
    }

    /// Sends an All Notes Off control change on every MIDI channel.
    pub fn all_notes_off(&mut self) {
        for channel in 0..16u8 {
            let event = Event::Channel(ChannelMessage::with_data(
                ChannelKind::ControlChange,
                channel,
                123,
                Some(0),
            ));
            self.send(&event);
        }
    }

    // --- Undo -----------------------------------------------------------------

    fn undo(&mut self) {
        match self.screen {
            Screen::Pattern => self.undo_pattern(),
            Screen::Code => self.undo_module(),
            Screen::Browser | Screen::Help => {}
        }
    }

    fn redo(&mut self) {
        match self.screen {
            Screen::Pattern => self.redo_pattern(),
            Screen::Code => self.redo_module(),
            Screen::Browser | Screen::Help => {}
        }
    }

    fn undo_pattern(&mut self) {
        let id = self.current;
        let current = self.project.composition.pattern(id).cloned();
        let Some(current) = current else { return };
        let previous = self
            .pattern_undo
            .get_mut(&id)
            .and_then(|stack| stack.undo(current));
        if let Some(previous) = previous {
            if let Some(slot) = self.project.composition.pattern_mut(id) {
                *slot = previous;
            }
            self.after_pattern_change();
            if self.playing {
                self.rebuild_future_stream();
            }
        }
    }

    fn redo_pattern(&mut self) {
        let id = self.current;
        let current = self.project.composition.pattern(id).cloned();
        let Some(current) = current else { return };
        let next = self
            .pattern_undo
            .get_mut(&id)
            .and_then(|stack| stack.redo(current));
        if let Some(next) = next {
            if let Some(slot) = self.project.composition.pattern_mut(id) {
                *slot = next;
            }
            self.after_pattern_change();
            if self.playing {
                self.rebuild_future_stream();
            }
        }
    }

    fn record_module(&mut self, id: u8) {
        if self.module_readonly(id) {
            return;
        }
        if let Some(source) = self.project.modules.get(&id).cloned() {
            self.module_undo
                .entry(id)
                .or_insert_with(|| UndoStack::new(64))
                .record(source);
        }
        self.dirty = true;
    }

    fn undo_module(&mut self) {
        let id = self.module_id;
        let current = self.code.text();
        let previous = self
            .module_undo
            .get_mut(&id)
            .and_then(|stack| stack.undo(current));
        if let Some(previous) = previous {
            self.code = CodeEditor::from_text(&previous);
            self.project.modules.insert(id, previous);
            self.macros_dirty = true;
            self.dirty = true;
        }
    }

    fn redo_module(&mut self) {
        let id = self.module_id;
        let current = self.code.text();
        let next = self
            .module_undo
            .get_mut(&id)
            .and_then(|stack| stack.redo(current));
        if let Some(next) = next {
            self.code = CodeEditor::from_text(&next);
            self.project.modules.insert(id, next);
            self.macros_dirty = true;
            self.dirty = true;
        }
    }

    // --- Command layer --------------------------------------------------------

    // --- Modes and playback pause --------------------------------------------

    /// Switches to a musical or transient mode.
    ///
    /// An active cell edit is finalized exactly once. PLAY/REC drop selection
    /// state they cannot use and snap the cursor row to the playhead while
    /// playback runs; EDIT recreates the edit buffer at the preserved cursor.
    pub fn set_mode(&mut self, mode: Mode) {
        if let Some(edit) = self.edit.take() {
            self.commit_edit(edit);
        }
        self.edit_recorded = false;
        if mode.follows_playback() {
            self.selection = None;
        }
        self.mode = mode;
        if mode.follows_playback() && self.playing {
            let (rows, _) = self.pattern_geometry();
            self.row = self.playhead.min(rows.saturating_sub(1));
        }
    }

    /// Pauses playback for command mode, preserving its exact position.
    fn pause_for_command(&mut self) {
        if !self.playing {
            return;
        }
        self.all_notes_off();
        self.command_pause = Some(PlaybackPause {
            tick: self.play_tick,
            micros: self.play_micros,
            start_row: self.play_start_row,
            current_row: self.playhead,
        });
        self.playing = false;
    }

    /// Restores the paused playback position and rebuilds the future stream.
    fn resume_after_command(&mut self) {
        let Some(paused) = self.command_pause.take() else {
            return;
        };
        self.play_tick = paused.tick;
        self.play_micros = paused.micros;
        self.play_start_row = paused.start_row;
        self.playhead = paused.current_row;
        let tpb = self.project.composition.tpb();
        let row_len = row_ticks(tpb, self.pattern().lpb()).unwrap_or(1) as u64;
        self.play_end_tick = self.pattern().row_count() as u64 * row_len;
        self.play_frame = self.audio_frames_now();
        self.playing = true;
        self.arm_playback(self.playhead);
        if self.mode.follows_playback() {
            let (rows, _) = self.pattern_geometry();
            self.row = self.playhead.min(rows.saturating_sub(1));
        }
    }

    fn enter_command_mode(&mut self) {
        if self.mode.is_musical() {
            self.previous_mode = self.mode;
        }
        self.command_failed = false;
        self.path_completion = None;
        self.input.clear();
        self.set_mode(Mode::Command);
        self.pause_for_command();
    }

    /// Executes a parsed command.
    pub fn execute(&mut self, command: Command) -> Result<(), String> {
        match command {
            Command::Read(path) => return self.load(path),
            Command::Write(path) => return self.save(path),
            Command::Export(path) => return self.export(path),
            Command::Audio { resource, value } => {
                match value {
                    Some(value) => match self.audio_config.set(resource, value) {
                        Ok(()) => {
                            // The lookahead is read every render window and the
                            // buffer budget is applied to the live runtime, so
                            // both take effect immediately. The command-queue
                            // capacity is fixed when the channels are built and
                            // only applies on the next launch, so changing it
                            // stops playback.
                            use mtrak_core::audio::AudioResource;
                            let mut error = None;
                            if resource == AudioResource::Buffers {
                                let budget = usize::try_from(value).unwrap_or(usize::MAX);
                                if let Some(audio) = self.audio.as_mut() {
                                    error = audio.set_buffer_budget(budget).err();
                                }
                            }
                            match error {
                                Some(error) => self.set_message(error.to_string(), true),
                                None => {
                                    let deferred = resource == AudioResource::Queue;
                                    if deferred {
                                        self.stop_playback_and_release();
                                    }
                                    let suffix = if deferred {
                                        " (applies on restart)"
                                    } else {
                                        ""
                                    };
                                    self.set_message(
                                        format!("{} = {}{suffix}", resource.command(), value),
                                        false,
                                    );
                                }
                            }
                        }
                        Err(error) => self.set_message(error.to_string(), true),
                    },
                    None => self.set_message(
                        format!(
                            "{} = {}",
                            resource.command(),
                            self.audio_config.get(resource)
                        ),
                        false,
                    ),
                }
                return Ok(());
            }
            Command::Step(value) => {
                self.record_step = u8::try_from(value)
                    .map_err(|_| format!("recording step is too large: {value}"))?;
                return Ok(());
            }
            Command::Transpose(value) => {
                match value {
                    Some(value) => {
                        if !(MIN_TRANSPOSE..=MAX_TRANSPOSE).contains(&value) {
                            return Err(format!(
                                "transpose out of range [{MIN_TRANSPOSE}, {MAX_TRANSPOSE}]: {value}"
                            ));
                        }
                        self.set_transpose(value);
                        self.set_message(format!("transpose {:+}", self.transpose), false);
                    }
                    None => self.set_message(format!("transpose {:+}", self.transpose), false),
                }
                return Ok(());
            }
            Command::Bpm(value) => {
                let bpm = Bpm::from_int(value).ok_or_else(|| format!("invalid bpm: {value}"))?;
                self.project.composition.set_bpm(bpm);
            }
            Command::Tpb(value) => {
                self.project
                    .composition
                    .raise_tpb(value)
                    .map_err(|e| e.to_string())?;
            }
            Command::Lpb(value) => {
                self.sync_edit();
                self.record_pattern();
                self.project
                    .composition
                    .set_pattern_lpb(self.current, value)
                    .map_err(|e| e.to_string())?;
            }
            Command::Root(note) => {
                let midi = mtrak_core::settings::parse_note(&note)
                    .ok_or_else(|| format!("invalid note: {note}"))?;
                self.project.composition.global_settings_mut().root = midi;
            }
            Command::Scale(args) => return self.execute_scale(args),
            Command::Shift(value) => {
                self.project.composition.global_settings_mut().shift = value as u8;
            }
            Command::Rows(value) => {
                self.sync_edit();
                self.record_pattern();
                self.project
                    .composition
                    .pattern_mut(self.current)
                    .ok_or_else(|| "no pattern".to_string())?
                    .resize_rows(value as usize)
                    .map_err(|e| e.to_string())?;
                self.after_pattern_change();
            }
            Command::Tracks(value) => {
                self.sync_edit();
                self.record_pattern();
                self.project
                    .composition
                    .pattern_mut(self.current)
                    .ok_or_else(|| "no pattern".to_string())?
                    .resize_tracks(value as usize)
                    .map_err(|e| e.to_string())?;
                self.after_pattern_change();
            }
            Command::PatternNew(lpb) => {
                let id = self
                    .project
                    .composition
                    .create_pattern(lpb.unwrap_or(4))
                    .map_err(|e| e.to_string())?;
                self.select_pattern(id);
            }
            Command::PatternSelect(id) => {
                if self.project.composition.pattern(id).is_none() {
                    return Err(format!("pattern {id} does not exist"));
                }
                self.select_pattern(id);
            }
            Command::PatternDelete(id) => {
                self.project
                    .composition
                    .delete_pattern(id)
                    .map_err(|e| e.to_string())?;
                self.pattern_undo.remove(&id);
                if self.current == id {
                    self.current = self.project.composition.selected_main();
                }
                self.sync_edit();
            }
            Command::PatternMain(id) => {
                self.project
                    .composition
                    .select_main(id)
                    .map_err(|e| e.to_string())?;
            }
            Command::Seed(arg) => match arg {
                SeedArg::Show => {
                    self.set_message(
                        format!("seed 0x{:016X}", self.project.composition.seed()),
                        false,
                    );
                    return Ok(());
                }
                SeedArg::Set(value) => {
                    self.project.composition.set_seed(value);
                }
                SeedArg::Random => {
                    let seed = fresh_seed();
                    self.project.composition.set_seed(seed);
                    self.set_message(format!("seed 0x{seed:016X}"), false);
                }
            },
            Command::Help => {
                self.set_message(
                    "read write export bpm tpb lpb root scale shift rows tracks pattern port step transpose seed"
                        .to_string(),
                    false,
                );
            }
        }
        self.dirty = true;
        Ok(())
    }

    fn execute_scale(&mut self, args: ScaleArgs) -> Result<(), String> {
        if let Some((name, mask)) = args.add {
            self.project
                .composition
                .scales_mut()
                .add(&name, mtrak_core::settings::Scale::from_mask(mask));
        }
        if let Some(name) = args.delete {
            self.project.composition.scales_mut().remove(&name);
        }
        if let Some(name) = args.scale {
            let scale = self
                .project
                .composition
                .scales()
                .get(&name)
                .ok_or_else(|| format!("unknown scale: {name}"))?;
            self.project.composition.global_settings_mut().scale = scale;
        }
        if let Some(name) = args.use_name {
            let scale = self
                .project
                .composition
                .scales()
                .get(&name)
                .ok_or_else(|| format!("unknown scale: {name}"))?;
            self.project.composition.global_settings_mut().scale = scale;
        }
        if let Some(note) = args.root {
            let midi = mtrak_core::settings::parse_note(&note)
                .ok_or_else(|| format!("invalid note: {note}"))?;
            self.project.composition.global_settings_mut().root = midi;
        }
        if let Some(shift) = args.shift {
            self.project.composition.global_settings_mut().shift = shift as u8;
        }
        if args.list {
            let mut names: Vec<String> = mtrak_core::settings::BUILTIN_SCALES
                .iter()
                .map(|s| s.name.to_string())
                .collect();
            names.extend(
                self.project
                    .composition
                    .scales()
                    .iter()
                    .map(|(n, _)| n.to_string()),
            );
            self.set_message(names.join(" "), false);
        }
        self.dirty = true;
        Ok(())
    }

    /// Completes the path under the cursor, opening its menu when ambiguous.
    fn complete_input(&mut self) {
        let text = self.input.text();
        let cursor = self.input.cursor();
        let Some(found) = crate::complete::path_candidates(&text, cursor) else {
            return;
        };
        match found.values.len() {
            0 => {}
            1 => {
                self.replace_input_range(found.start, found.end, &found.values[0]);
            }
            _ => {
                let shared = crate::complete::shared_prefix(&found.values);
                let end = if shared.chars().count() > found.fragment.chars().count() {
                    self.replace_input_range(found.start, found.end, &shared)
                } else {
                    found.end
                };
                let dir_prefix = match found.fragment.rfind('/') {
                    Some(index) => found.fragment[..=index].to_string(),
                    None => String::new(),
                };
                self.path_completion = Some(PathCompletion {
                    start: found.start,
                    end,
                    dir_prefix,
                    matches: (0..found.values.len()).collect(),
                    all: found.values,
                    selected: 0,
                });
            }
        }
    }

    /// Replaces characters `start..end` of the command line, returning the new
    /// cursor position.
    fn replace_input_range(&mut self, start: usize, end: usize, value: &str) -> usize {
        let chars: Vec<char> = self.input.text().chars().collect();
        let start = start.min(chars.len());
        let end = end.min(chars.len()).max(start);
        let mut out: Vec<char> = chars[..start].to_vec();
        out.extend(value.chars());
        out.extend(chars[end..].iter());
        let cursor = start + value.chars().count();
        self.input = LineEditor::from_text(&out.into_iter().collect::<String>());
        self.input.set_cursor(cursor);
        cursor
    }

    fn execute_command_line(&mut self) {
        let input = self.input.text();
        match command::parse(&input) {
            Ok(command) => match self.execute(command) {
                Ok(()) => {
                    self.command_failed = false;
                    self.input.clear();
                    self.restore_previous_mode();
                }
                Err(error) => {
                    self.command_failed = true;
                    self.set_message(error, true);
                }
            },
            Err(error) => {
                self.command_failed = true;
                self.set_message(error, true);
            }
        }
    }

    fn set_message(&mut self, text: String, is_error: bool) {
        self.message = Some(Message { text, is_error });
    }

    // --- Screens -----------------------------------------------------------

    fn switch_screen(&mut self, screen: Screen) {
        if self.screen == Screen::Pattern {
            self.sync_edit();
        }
        if self.screen == Screen::Code {
            self.sync_module_text();
        }
        if screen == Screen::Browser {
            self.ensure_browser();
        }
        self.screen = screen;
    }

    /// Creates the browser on first use, anchored at the loaded file's parent
    /// or the process current directory, and keeps the process cwd on the
    /// displayed directory whenever the screen is entered.
    fn ensure_browser(&mut self) {
        if let Some(browser) = self.browser.as_ref() {
            let dir = browser.directory().to_path_buf();
            if let Err(error) = std::env::set_current_dir(&dir) {
                self.set_message(
                    format!("cannot change directory to {}: {error}", dir.display()),
                    true,
                );
            }
            return;
        }
        let loaded_name = self
            .path
            .as_ref()
            .and_then(|path| path.file_name())
            .map(|name| name.to_string_lossy().into_owned());
        let dir = match self.path.as_ref() {
            Some(path) => {
                let canonical = std::fs::canonicalize(path).ok();
                match canonical.as_deref().and_then(std::path::Path::parent) {
                    Some(parent) => parent.to_path_buf(),
                    None => match path.parent() {
                        Some(parent) => parent.to_path_buf(),
                        None => match std::env::current_dir() {
                            Ok(dir) => dir,
                            Err(error) => {
                                self.set_message(
                                    format!("cannot determine the current directory: {error}"),
                                    true,
                                );
                                return;
                            }
                        },
                    },
                }
            }
            None => match std::env::current_dir() {
                Ok(dir) => dir,
                Err(error) => {
                    self.set_message(
                        format!("cannot determine the current directory: {error}"),
                        true,
                    );
                    return;
                }
            },
        };
        match Browser::open(dir) {
            Ok(mut browser) => {
                match loaded_name {
                    Some(name) => browser.select_name(&name),
                    None => browser.select_first_visible(),
                }
                self.browser = Some(browser);
            }
            Err(error) => self.set_message(error, true),
        }
    }

    // --- Chooser --------------------------------------------------------------

    fn open_chooser(&mut self) {
        let kind = match self.screen {
            Screen::Pattern => ChooserKind::Pattern,
            Screen::Code => ChooserKind::Code,
            Screen::Browser | Screen::Help => return,
        };
        if self.screen == Screen::Help {
            return;
        }
        if self.mode.is_musical() {
            self.previous_mode = self.mode;
        }
        let cursor = match kind {
            ChooserKind::Pattern => self.current.value(),
            ChooserKind::Code => self.module_id,
        };
        self.set_mode(Mode::Chooser);
        self.chooser = Some(Chooser::new(kind, cursor));
    }

    /// The open chooser, if any.
    pub fn chooser(&self) -> Option<&Chooser> {
        self.chooser.as_ref()
    }

    /// Whether a pattern with `id` exists.
    pub fn pattern_exists(&self, id: u8) -> bool {
        self.project.composition.pattern(PatternId(id)).is_some()
    }

    /// The source of a module (built-in or stored), if available.
    pub fn module_source(&self, id: u8) -> Option<String> {
        module_source(&self.project, id)
    }

    /// Whether a module is a read-only built-in.
    pub fn module_readonly(&self, id: u8) -> bool {
        is_builtin(id) && builtin_source(id).is_some()
    }

    /// Whether a module cell is selectable (defined built-in, setup, or user).
    pub fn module_available(&self, id: u8) -> bool {
        if id == 0 {
            return true;
        }
        if is_builtin(id) {
            return builtin_source(id).is_some();
        }
        // Every `0x40`–`0xFF` ID is a user module slot.
        true
    }

    /// The current module ID.
    pub fn module_id(&self) -> u8 {
        self.module_id
    }

    /// The Code editor.
    pub fn code_editor(&self) -> &CodeEditor {
        &self.code
    }

    /// The Code viewport scroll offset.
    pub fn code_scroll(&self) -> usize {
        self.code_scroll
    }

    fn accept_chooser(&mut self) {
        let Some(chooser) = self.chooser.take() else {
            return;
        };
        self.set_mode(self.previous_mode);
        let id = chooser.cursor;
        match chooser.kind {
            ChooserKind::Pattern => {
                if self.project.composition.pattern(PatternId(id)).is_none() {
                    self.pattern_struct_undo
                        .record(self.project.composition.clone());
                    if let Err(error) = self.project.composition.create_pattern_at(PatternId(id), 4)
                    {
                        self.set_message(error.to_string(), true);
                        return;
                    }
                }
                self.select_pattern(PatternId(id));
            }
            ChooserKind::Code => {
                if !self.module_available(id) {
                    self.set_message(format!("module {id:02X} is unavailable"), true);
                    return;
                }
                self.select_module(id);
            }
        }
    }

    fn select_pattern(&mut self, id: PatternId) {
        self.sync_edit();
        self.current = id;
        self.offsets_visible = false;
        self.row = 0;
        self.track = 0;
        self.nibble = 0;
        self.selection = None;
        self.sync_edit();
    }

    /// Selects a module for the Code screen, creating user modules lazily.
    pub fn select_module(&mut self, id: u8) {
        if !self.module_available(id) {
            self.set_message(format!("module {id:02X} is unavailable"), true);
            return;
        }
        if !self.module_readonly(id) && !self.project.modules.contains_key(&id) {
            let template = if id == 0 {
                MODULE_TEMPLATE.to_string()
            } else {
                USER_MODULE_TEMPLATE.to_string()
            };
            self.project.modules.insert(id, template);
        }
        let source = self.module_source(id).unwrap_or_default();
        self.module_id = id;
        self.code = CodeEditor::from_text(&source);
        self.code_scroll = 0;
    }

    fn chooser_copy(&mut self) {
        let Some(chooser) = self.chooser.as_ref() else {
            return;
        };
        let id = chooser.cursor;
        match chooser.kind {
            ChooserKind::Pattern => {
                if let Some(pattern) = self.project.composition.pattern(PatternId(id)).cloned() {
                    self.chooser_clipboard = Some(ChooserClipboard::Pattern(pattern));
                    self.set_message(format!("copied pattern {id:02X}"), false);
                }
            }
            ChooserKind::Code => {
                if let Some(source) = self.module_source(id) {
                    self.chooser_clipboard = Some(ChooserClipboard::Module { id, source });
                    self.set_message(format!("copied module {id:02X}"), false);
                }
            }
        }
    }

    fn chooser_cut(&mut self) {
        let Some(chooser) = self.chooser.as_ref() else {
            return;
        };
        let id = chooser.cursor;
        match chooser.kind {
            ChooserKind::Pattern => {
                if PatternId(id) == self.project.composition.selected_main() {
                    self.set_message("the main pattern is protected".to_string(), true);
                    return;
                }
                self.chooser_copy();
                self.pattern_struct_undo
                    .record(self.project.composition.clone());
                if self
                    .project
                    .composition
                    .delete_pattern(PatternId(id))
                    .is_ok()
                {
                    self.pattern_undo.remove(&PatternId(id));
                }
            }
            ChooserKind::Code => {
                if self.module_readonly(id) {
                    self.set_message("built-in modules are read-only".to_string(), true);
                    return;
                }
                self.chooser_copy();
                self.code_struct_undo.record(self.project.modules.clone());
                self.project.modules.remove(&id);
                self.module_undo.remove(&id);
            }
        }
    }

    fn chooser_paste(&mut self) {
        let Some(chooser) = self.chooser.as_ref() else {
            return;
        };
        let dest = chooser.cursor;
        let kind = chooser.kind;
        let Some(clipboard) = self.chooser_clipboard.clone() else {
            return;
        };
        match (kind, clipboard) {
            (ChooserKind::Pattern, ChooserClipboard::Pattern(pattern)) => {
                if PatternId(dest) == self.project.composition.selected_main() {
                    self.set_message("the main pattern is protected".to_string(), true);
                    return;
                }
                self.pattern_struct_undo
                    .record(self.project.composition.clone());
                let replaced = pattern.with_id(PatternId(dest));
                if self.project.composition.replace_pattern(replaced).is_ok() {
                    self.pattern_undo.remove(&PatternId(dest));
                    self.set_message(format!("pasted pattern into {dest:02X}"), false);
                }
            }
            (ChooserKind::Code, ChooserClipboard::Module { source, .. }) => {
                if self.module_readonly(dest) {
                    self.set_message(format!("module {dest:02X} cannot be overwritten"), true);
                    return;
                }
                self.code_struct_undo.record(self.project.modules.clone());
                self.project.modules.insert(dest, source);
                self.module_undo.remove(&dest);
                self.set_message(format!("pasted module into {dest:02X}"), false);
            }
            _ => {
                self.set_message("clipboard type does not match".to_string(), true);
            }
        }
    }

    fn chooser_undo(&mut self) {
        let kind = self.chooser.as_ref().map(|c| c.kind);
        match kind {
            Some(ChooserKind::Pattern) => {
                let current = self.project.composition.clone();
                if let Some(previous) = self.pattern_struct_undo.undo(current) {
                    self.project.composition = previous;
                    if self.project.composition.pattern(self.current).is_none() {
                        self.current = self.project.composition.selected_main();
                    }
                }
            }
            Some(ChooserKind::Code) => {
                let current = self.project.modules.clone();
                if let Some(previous) = self.code_struct_undo.undo(current) {
                    self.project.modules = previous;
                }
            }
            None => {}
        }
    }

    fn chooser_redo(&mut self) {
        let kind = self.chooser.as_ref().map(|c| c.kind);
        match kind {
            Some(ChooserKind::Pattern) => {
                let current = self.project.composition.clone();
                if let Some(next) = self.pattern_struct_undo.redo(current) {
                    self.project.composition = next;
                    if self.project.composition.pattern(self.current).is_none() {
                        self.current = self.project.composition.selected_main();
                    }
                }
            }
            Some(ChooserKind::Code) => {
                let current = self.project.modules.clone();
                if let Some(next) = self.code_struct_undo.redo(current) {
                    self.project.modules = next;
                }
            }
            None => {}
        }
    }

    // --- Code editing ---------------------------------------------------------

    fn sync_module_text(&mut self) {
        if self.module_readonly(self.module_id) {
            return;
        }
        self.project
            .modules
            .insert(self.module_id, self.code.text());
        self.macros_dirty = true;
    }

    fn code_mutate(&mut self, mutate: impl FnOnce(&mut CodeEditor)) {
        if self.module_readonly(self.module_id) {
            self.set_message("built-in modules are read-only".to_string(), true);
            return;
        }
        self.record_module(self.module_id);
        mutate(&mut self.code);
        self.sync_module_text();
        self.dirty = true;
    }

    /// Validates and reloads the project macro runtime.
    pub fn reload_macros(&mut self) {
        self.sync_module_text();
        let result = match self.macro_host.as_mut() {
            Some(source) => source.reload(&self.project.modules),
            None => {
                self.set_message("no macro runtime is available".to_string(), true);
                return;
            }
        };
        match result {
            Ok(commands) => {
                self.project_commands = commands;
                self.macros_dirty = false;
                self.adopt_reloaded_runtime();
                self.set_message("macro runtime reloaded".to_string(), false);
            }
            Err(error) => self.set_message(format!("macro error: {error}"), true),
        }
    }

    fn ensure_macros(&mut self) -> Result<(), String> {
        if !self.macros_dirty {
            return Ok(());
        }
        self.sync_module_text();
        let Some(source) = self.macro_host.as_mut() else {
            self.macros_dirty = false;
            return Ok(());
        };
        let commands = source.reload(&self.project.modules)?;
        self.project_commands = commands;
        self.macros_dirty = false;
        self.adopt_reloaded_runtime();
        Ok(())
    }

    /// Publishes the host's current graphs as the next runtime version and
    /// points any live renderer at the host's fresh macro factory.
    ///
    /// A reload failure leaves the active runtime and playback untouched (the
    /// host only replaces its runtime after a successful rebuild).
    fn adopt_reloaded_runtime(&mut self) {
        let Some((runtime, factory)) = self.macro_host.as_ref().map(|host| {
            (
                host.runtime(self.dsp_version.saturating_add(1)),
                host.factory(),
            )
        }) else {
            return;
        };
        if let Some(playback) = self.playback.as_mut() {
            if let Some(factory) = factory {
                playback
                    .renderer_mut()
                    .engine_mut()
                    .set_macro_factory(factory);
            }
        }
        let Some(runtime) = runtime else {
            return;
        };
        if let Err(error) = self.publish_runtime(runtime) {
            self.set_message(format!("audio reload failed: {error}"), true);
        }
    }

    // --- REPL support --------------------------------------------------------

    /// Mutable access to the project for REPL host operations.
    pub fn repl_project_mut(&mut self) -> &mut mtrak_midi_io::Project {
        &mut self.project
    }

    /// Clears every TUI undo stack. Called after a successful REPL mutation.
    pub fn repl_clear_undo(&mut self) {
        self.pattern_undo.clear();
        self.pattern_struct_undo = UndoStack::new(64);
        self.module_undo.clear();
        self.code_struct_undo = UndoStack::new(64);
    }

    /// Marks the project dirty and bumps the revision after a REPL mutation.
    pub fn repl_mark_mutated(&mut self) {
        self.dirty = true;
        self.project_revision = self.project_revision.wrapping_add(1);
        self.repl_clear_undo();
    }

    /// Starts playback from a requested pattern and row without changing the
    /// selected-main project metadata.
    pub fn repl_play(&mut self, pattern: Option<u8>, row: Option<usize>) -> Result<(), String> {
        let id = pattern
            .map(PatternId)
            .unwrap_or_else(|| self.project.composition.selected_main());
        let row = row.unwrap_or(self.play_start_row);
        let Some(pattern) = self.project.composition.pattern(id) else {
            return Err(format!("pattern {:02X} does not exist", id.value()));
        };
        if row >= pattern.row_count() {
            return Err(format!(
                "row {row} is outside pattern {:02X}'s {} rows",
                id.value(),
                pattern.row_count()
            ));
        }
        self.ensure_macros()?;
        self.stop_playback_and_release();
        self.current = id;
        self.start_playback_at(row);
        Ok(())
    }

    /// Clears transient edit state and clamps the cursor after a pattern
    /// mutation performed outside the TUI.
    pub fn repl_after_pattern_change(&mut self) {
        self.sync_edit();
        self.after_pattern_change();
        self.repl_mark_mutated();
    }

    /// Returns a conflict message when the code editor buffer differs from the
    /// stored module source.
    pub fn repl_editor_conflict(&self, id: u8) -> Option<String> {
        if self.module_id != id || self.module_readonly(id) {
            return None;
        }
        let stored = self.project.modules.get(&id).cloned().unwrap_or_default();
        if self.code.text() != stored {
            Some(format!(
                "module {id:02X} has unsaved code-editor changes; finish or cancel the editor change first"
            ))
        } else {
            None
        }
    }

    /// Replaces the code-editor buffer. Intended for REPL integration tests
    /// that need to simulate an unsaved editor change.
    pub fn repl_set_editor_text(&mut self, text: &str) {
        self.code = CodeEditor::from_text(text);
    }

    /// Applies a module source from the REPL, validating the whole module map
    /// first and refreshing the editor when the module is open.
    pub fn repl_apply_module_source(&mut self, id: u8, source: String) -> Result<(), String> {
        if let Some(conflict) = self.repl_editor_conflict(id) {
            return Err(conflict);
        }
        let mut modules = self.project.modules.clone();
        modules.insert(id, source.clone());
        let commands = match self.macro_host.as_mut() {
            Some(source) => source.reload(&modules)?,
            None => return Err("no macro runtime is available".to_string()),
        };
        self.project.modules.insert(id, source.clone());
        self.project_commands = commands;
        self.macros_dirty = false;
        if self.module_id == id {
            self.code = CodeEditor::from_text(&source);
            self.code_scroll = 0;
        }
        // A REPL module edit must reach the audio thread, or a trigger for the
        // new graph is silently dropped.
        self.adopt_reloaded_runtime();
        self.repl_mark_mutated();
        Ok(())
    }

    /// Republishes the host's current runtime to the audio thread.
    ///
    /// For REPL mutations that reloaded the host themselves (such as a module
    /// deletion validated against a candidate map); without this the audio
    /// thread keeps the old graph set.
    pub fn repl_publish_runtime(&mut self) {
        self.adopt_reloaded_runtime();
    }

    /// Rebuilds and validates the complete macro runtime from the current
    /// module sources. Rejects when the open editor buffer has unsaved changes.
    pub fn repl_reload_all(&mut self) -> Result<(), String> {
        if let Some(conflict) = self.repl_editor_conflict(self.module_id) {
            return Err(conflict);
        }
        let commands = match self.macro_host.as_mut() {
            Some(source) => source.reload(&self.project.modules)?,
            None => return Err("no macro runtime is available".to_string()),
        };
        self.project_commands = commands;
        self.macros_dirty = false;
        self.adopt_reloaded_runtime();
        Ok(())
    }

    /// Validates an alternative module map without changing the active one.
    pub fn repl_validate_modules(
        &mut self,
        modules: &std::collections::BTreeMap<u8, String>,
    ) -> Result<Vec<ProjectCommand>, String> {
        match self.macro_host.as_mut() {
            Some(source) => source.reload(modules),
            None => Err("no macro runtime is available".to_string()),
        }
    }

    // --- File operations ------------------------------------------------------

    fn resolve_path(&self, given: Option<String>) -> Result<PathBuf, String> {
        match given {
            Some(path) => Ok(crate::path::expand_tilde(&path)),
            None => self
                .path
                .clone()
                .ok_or_else(|| "no filename given".to_string()),
        }
    }

    /// Saves the project as a tracker file.
    pub fn save(&mut self, path: Option<String>) -> Result<(), String> {
        let requested = self.resolve_path(path)?;
        let path = self.canonical_output_path(&requested)?;
        self.ensure_macros()?;
        let factory = self.macro_host.as_ref().and_then(|s| s.factory());
        let bytes =
            mtrak_midi_io::smf::save_project(&self.project, factory).map_err(|e| e.to_string())?;
        std::fs::write(&path, bytes).map_err(|e| e.to_string())?;
        self.path = Some(path.clone());
        self.dirty = false;
        self.set_message(format!("wrote {}", path.display()), false);
        Ok(())
    }

    /// Resolves an output path to a canonical absolute path, canonicalizing
    /// its existing parent when the file does not exist yet.
    fn canonical_output_path(&self, path: &std::path::Path) -> Result<PathBuf, String> {
        let absolute = if path.is_absolute() {
            path.to_path_buf()
        } else {
            std::env::current_dir()
                .map_err(|e| format!("cannot determine the current directory: {e}"))?
                .join(path)
        };
        if let Ok(canonical) = std::fs::canonicalize(&absolute) {
            return Ok(canonical);
        }
        let file_name = absolute
            .file_name()
            .ok_or_else(|| format!("invalid output path: {}", absolute.display()))?;
        let parent = absolute
            .parent()
            .ok_or_else(|| format!("invalid output path: {}", absolute.display()))?;
        let parent = std::fs::canonicalize(parent)
            .map_err(|e| format!("cannot access output directory {}: {e}", parent.display()))?;
        Ok(parent.join(file_name))
    }

    /// Exports standard MIDI.
    pub fn export(&mut self, path: Option<String>) -> Result<(), String> {
        let path = self.resolve_path(path)?;
        self.ensure_macros()?;
        let factory = self.macro_host.as_ref().and_then(|s| s.factory());
        let bytes = mtrak_midi_io::smf::export_standard(&self.project.composition, factory)
            .map_err(|e| e.to_string())?;
        std::fs::write(&path, bytes).map_err(|e| e.to_string())?;
        self.set_message(format!("exported {}", path.display()), false);
        Ok(())
    }

    /// Loads a tracker project or standard MIDI file.
    pub fn load(&mut self, path: Option<String>) -> Result<(), String> {
        let path = self.resolve_path(path)?;
        let bytes = std::fs::read(&path).map_err(|e| e.to_string())?;
        let loaded = mtrak_midi_io::smf::load(&bytes).map_err(|e| e.to_string())?;
        let path = std::fs::canonicalize(&path)
            .map_err(|e| format!("cannot resolve {}: {e}", path.display()))?;
        let parent = path
            .parent()
            .ok_or_else(|| format!("cannot find the parent of {}", path.display()))?;
        std::env::set_current_dir(parent)
            .map_err(|e| format!("cannot change directory to {}: {e}", parent.display()))?;
        self.project = loaded.project;
        self.project.ensure_setup_module();
        self.current = self.project.composition.selected_main();
        self.row = 0;
        self.track = 0;
        self.nibble = 0;
        self.selection = None;
        self.offsets_visible = false;
        self.pattern_undo.clear();
        self.module_undo.clear();
        self.module_id = 0;
        self.code =
            CodeEditor::from_text(&self.project.modules.get(&0).cloned().unwrap_or_default());
        self.path = Some(path.clone());
        self.dirty = false;
        self.project_revision += 1;
        self.macros_dirty = true;
        self.project_commands.clear();
        self.edit = None;
        self.screen = Screen::Pattern;
        let _ = self.ensure_macros();
        self.set_message(
            format!(
                "loaded {} ({})",
                path.display(),
                if loaded.was_project {
                    "project"
                } else {
                    "MIDI import"
                }
            ),
            false,
        );
        Ok(())
    }

    // --- Playback -------------------------------------------------------------

    /// Starts or stops playback.
    pub fn toggle_playback(&mut self) {
        if self.playing {
            self.stop_playback_and_release();
        } else {
            self.start_playback();
        }
    }

    /// Starts playback from the configured start row.
    pub fn start_playback(&mut self) {
        self.start_playback_at(self.play_start_row);
    }

    /// Starts playback from an explicit row without changing the configured
    /// start row.
    pub fn start_playback_at(&mut self, start_row: usize) {
        if self.ensure_macros().is_err() {
            return;
        }
        // A fresh start should not keep a stale error from a previous stop.
        self.message = None;
        self.stop_reason = None;
        let tpb = self.project.composition.tpb();
        let row_len = row_ticks(tpb, self.pattern().lpb()).unwrap_or(1) as u64;
        let base = start_row as u64 * row_len;
        self.play_end_tick = self.pattern().row_count() as u64 * row_len;
        self.play_tick = base;
        self.play_micros = 0.0;
        self.playhead = start_row;
        self.play_frame = self.audio_frames_now();
        self.playing = true;
        self.arm_playback(start_row);
        if self.mode.follows_playback() {
            self.row = start_row.min(self.pattern().row_count().saturating_sub(1));
        }
    }

    /// Builds (or rebuilds) the incremental render-ahead pipeline at `start_row`.
    ///
    /// The renderer produces composition-relative frames; `play_origin` maps
    /// them onto the playback clock so series-rendered frames become absolute
    /// audio frames, and `play_min_frame` drops anything mapped before the
    /// start position (so a mid-pattern start never replays earlier rows).
    fn arm_playback(&mut self, start_row: usize) {
        let factory = self.macro_host.as_ref().and_then(|host| host.factory());
        let sample_rate = self
            .audio
            .as_ref()
            .map_or(DEFAULT_SAMPLE_RATE, |audio| audio.clock().sample_rate());
        let mut engine = Engine::new(self.project.composition.clone());
        if let Some(factory) = factory {
            engine.set_macro_factory(factory);
        }
        if !engine.start(self.project.composition.selected_main()) {
            self.playback = None;
            return;
        }
        let mut renderer = Renderer::new(engine, sample_rate);
        let tpb = self.project.composition.tpb();
        let row_len = row_ticks(tpb, self.pattern().lpb()).unwrap_or(1) as u64;
        let base_rel = renderer.frame_at(start_row as u64 * row_len).value();
        // Without a live audio clock, keep the playback clock on the same
        // timeline as the renderer so the first window is not an underrun.
        if self.audio.is_none() && self.play_frame < base_rel {
            self.play_frame = base_rel;
        }
        let origin = if self.audio.is_some() {
            self.play_frame.saturating_sub(base_rel)
        } else {
            0
        };
        let now_rel = self.play_frame.saturating_sub(origin);
        self.play_origin = AudioFrame(origin);
        self.play_min_frame = AudioFrame(origin.saturating_add(base_rel).max(self.play_frame));
        renderer.seek(AudioFrame(now_rel));
        self.playback = Some(Playback::new(renderer));
        // Fill the first window immediately so the next clock step is not an
        // underrun and the first events leave on time.
        self.advance_playback();
    }

    /// Extends the rendered horizon and feeds the audio queue and MIDI output.
    fn advance_playback(&mut self) {
        let sample_rate = self
            .audio
            .as_ref()
            .map_or(DEFAULT_SAMPLE_RATE, |audio| audio.clock().sample_rate());
        let quantum = self
            .audio
            .as_ref()
            .map_or(1024, |audio| audio.clock().quantum());
        let lookahead = effective_lookahead(self.audio_config.lookahead_ms, sample_rate, quantum);
        let now_rel = AudioFrame(self.play_frame.saturating_sub(self.play_origin.value()));
        let clock = FixedClock {
            frame: now_rel,
            quantum,
        };
        let origin = self.play_origin;
        let min_frame = self.play_min_frame;
        let has_audio = self.audio.is_some();
        let Some(playback) = self.playback.as_mut() else {
            return;
        };
        let result = {
            let mut sink = PlaybackSink {
                audio: self.audio.as_mut(),
                midi: self.midi.as_mut(),
                origin,
                min_frame,
            };
            if has_audio {
                playback.advance(&clock, lookahead, &mut sink)
            } else {
                playback.advance_virtual(now_rel, lookahead, &mut sink)
            }
        };
        if let Err(error) = result {
            self.stop_reason = Some(format!("render error: {error}"));
            self.set_message(format!("playback stopped: {error}"), true);
            self.stop_playback();
            return;
        }
        if let Some(fault) = self.audio.as_ref().and_then(|audio| audio.take_fault()) {
            self.stop_reason = Some(format!("fault: {}", fault.message()));
            self.set_message(format!("playback stopped: {}", fault.message()), true);
            self.stop_playback();
            return;
        }
        // A runtime misuse (for example a `graph` built from `run`) surfaces as
        // a scheduler diagnostic; it is a fail-stop, not a warning.
        let diagnostic = self
            .playback
            .as_ref()
            .and_then(|playback| playback.renderer().engine().diagnostics().last().cloned());
        if let Some(message) = diagnostic {
            self.stop_reason = Some(format!("diagnostic: {message}"));
            self.set_message(format!("playback stopped: {message}"), true);
            self.stop_playback();
        }
    }

    /// The current audio frame, or zero without a running audio clock.
    fn audio_frames_now(&self) -> u64 {
        self.audio
            .as_ref()
            .map_or(0, |audio| audio.clock().now_frames().value())
    }

    /// Converts a wall-clock delta to frames at the output sample rate.
    fn frames_for(&self, micros: u64) -> u64 {
        let sample_rate = self
            .audio
            .as_ref()
            .map_or(DEFAULT_SAMPLE_RATE, |audio| audio.clock().sample_rate());
        (u128::from(micros) * u128::from(sample_rate) / 1_000_000) as u64
    }

    /// Clears playback state without touching the synth.
    ///
    /// A stop that only ends a pattern does not panic: a macro can start a
    /// child pattern that keeps sounding. Reaching the end of *everything*
    /// releases notes — see [`Self::tick_playback`] and
    /// [`Self::stop_playback_and_release`].
    pub fn stop_playback(&mut self) {
        let follow = self.mode.follows_playback();
        let (rows, _) = self.pattern_geometry();
        let stopping_row = self.playhead.min(rows.saturating_sub(1));
        self.playing = false;
        self.playback = None;
        self.play_end_tick = 0;
        if follow {
            self.row = stopping_row;
            self.selection = None;
        }
    }

    /// Whether another pattern is still sounding when this one ends.
    ///
    /// A trigger starts a child owned by the triggering track, but since D-032
    /// the parent's last row no longer tears the child down: a child runs to its
    /// own final row, which may be past the parent's. Ownership stays a
    /// back-reference, used for replacement and explicit stops (D-008). Playback
    /// must therefore cover the whole timeline, not just the main pattern's
    /// rows, so the end-of-playback release waits for the engine to go idle.
    pub fn other_patterns_playing(&self) -> bool {
        // Only meaningful once the main pattern's rows are done: a macro may
        // have spawned a child that is still active, in which case the engine
        // has not gone idle yet.
        self.playing
            && self.play_tick >= self.play_end_tick
            && self
                .playback
                .as_ref()
                .is_some_and(|playback| !playback.renderer().engine().is_idle())
    }

    /// The playback cursor in musical ticks (diagnostics).
    pub fn playback_tick(&self) -> u64 {
        self.play_tick
    }

    /// The tick at which the selected main ends (diagnostics).
    pub fn playback_end_tick(&self) -> u64 {
        self.play_end_tick
    }

    /// Whether the render-ahead pipeline is armed (diagnostics).
    pub fn playback_armed(&self) -> bool {
        self.playback.is_some()
    }

    /// Why the last playback stop happened, if it was recorded.
    pub fn stop_reason(&self) -> Option<&str> {
        self.stop_reason.as_deref()
    }

    /// Stops playback and releases every sounding note.
    ///
    /// This is the `Alt+.` panic routine (All Notes Off on every channel),
    /// used when the *user* asks to stop: a stop can land mid-note, and a
    /// pattern may end on a note-on with no room left for its note-off.
    pub fn stop_playback_and_release(&mut self) {
        if !self.playing {
            return;
        }
        self.all_notes_off();
        self.stop_playback();
    }

    /// How long the event loop may sleep before extending the render window.
    ///
    /// Playback must keep the horizon ahead of the audio clock, so while
    /// playing the loop wakes often enough to refill it; when stopped it waits
    /// the caller's frame cap.
    pub fn next_event_in(&self) -> Option<Duration> {
        if self.playing {
            Some(Duration::from_millis(2))
        } else {
            None
        }
    }

    /// Advances playback by a wall-clock delta: the display clock, the render
    /// window, and the stop condition.
    pub fn tick_playback(&mut self, delta_micros: u64) {
        if !self.playing {
            return;
        }
        let tpb = self.project.composition.tpb();
        let micros_per_tick = self.project.composition.bpm().micros_per_tick(tpb);
        if micros_per_tick > 0.0 {
            self.play_micros += delta_micros as f64;
            let whole_ticks = (self.play_micros / micros_per_tick) as u64;
            if whole_ticks > 0 {
                self.play_micros -= whole_ticks as f64 * micros_per_tick;
                self.play_tick += whole_ticks;
            }
        }

        // The playback clock follows the audio clock when connected, and the
        // wall clock otherwise (so playback still works with no backend).
        self.play_frame = match self.audio.as_ref() {
            Some(audio) => audio.clock().now_frames().value(),
            None => self
                .play_frame
                .saturating_add(self.frames_for(delta_micros)),
        };
        self.advance_playback();
        if !self.playing {
            return;
        }

        let row_len = row_ticks(tpb, self.pattern().lpb()).unwrap_or(1) as u64;
        self.playhead = (self.play_tick / row_len) as usize;
        if self.mode.follows_playback() {
            let (rows, _) = self.pattern_geometry();
            self.row = self.playhead.min(rows.saturating_sub(1));
        }
        // Stop at the end of the pattern, not when the last event has been
        // rendered: trailing empty rows still belong to the pattern. A longer
        // child pattern keeps playing past this point, so only release when
        // nothing else is still sounding.
        if self.play_tick >= self.play_end_tick && !self.other_patterns_playing() {
            self.stop_reason = Some(format!(
                "end of pattern: tick {} reached {} (row {})",
                self.play_tick, self.play_end_tick, self.playhead
            ));
            self.all_notes_off();
            self.stop_playback();
        }
    }

    // --- Key dispatch ---------------------------------------------------------

    /// Handles a key press according to the current mode and screen.
    pub fn handle_key(&mut self, key: Key) {
        // Silence is a panic button: available in every screen and mode.
        if key.alt && key.code == KeyCode::Char('.') {
            return self.all_notes_off();
        }
        // Esc stops active playback before any context-sensitive cancel.
        if key.code == KeyCode::Esc && !key.ctrl && !key.alt && !key.shift && self.playing {
            return self.stop_playback_and_release();
        }
        match self.mode {
            Mode::Command => return self.handle_command_key(key),
            Mode::Chooser => return self.handle_chooser_key(key),
            _ => {}
        }
        if let KeyCode::Function(1) = key.code {
            return self.switch_screen(Screen::Help);
        }
        if let KeyCode::Function(2) = key.code {
            return self.switch_screen(Screen::Browser);
        }
        if let KeyCode::Function(3) = key.code {
            return self.switch_screen(Screen::Pattern);
        }
        if let KeyCode::Function(4) = key.code {
            return self.switch_screen(Screen::Code);
        }
        // Quitting is global to every screen.
        if key.ctrl && key.code == KeyCode::Char('q') {
            return self.apply(Action::Quit);
        }
        match self.screen {
            Screen::Browser => self.handle_browser_key(key),
            Screen::Code => self.handle_code_key(key),
            Screen::Pattern => self.handle_pattern_key(key),
            Screen::Help => {}
        }
    }

    fn handle_browser_key(&mut self, key: Key) {
        let plain = !key.ctrl && !key.alt && !key.shift;
        match key.code {
            KeyCode::Esc if plain => {
                if let Some(browser) = self.browser.as_mut() {
                    if browser.filter_is_empty() {
                        return;
                    }
                    browser.clear_filter();
                }
                return;
            }
            KeyCode::Left if plain => return self.browser_go_parent(),
            KeyCode::Right if plain => return self.browser_enter_dir(),
            KeyCode::Enter if !key.ctrl && !key.alt => return self.browser_open_selected(),
            KeyCode::Up if plain => {
                if let Some(browser) = self.browser.as_mut() {
                    browser.move_selection(-1);
                }
                return;
            }
            KeyCode::Down if plain => {
                if let Some(browser) = self.browser.as_mut() {
                    browser.move_selection(1);
                }
                return;
            }
            KeyCode::PageUp if plain => {
                if let Some(browser) = self.browser.as_mut() {
                    browser.move_selection(-10);
                }
                return;
            }
            KeyCode::PageDown if plain => {
                if let Some(browser) = self.browser.as_mut() {
                    browser.move_selection(10);
                }
                return;
            }
            KeyCode::Home if plain => {
                if let Some(browser) = self.browser.as_mut() {
                    browser.select_first_visible();
                }
                return;
            }
            KeyCode::End if plain => {
                if let Some(browser) = self.browser.as_mut() {
                    browser.move_selection(isize::MAX);
                }
                return;
            }
            KeyCode::Backspace if key.alt => {
                if let Some(browser) = self.browser.as_mut() {
                    browser.kill_word_filter();
                }
                return;
            }
            KeyCode::Char('h') if key.ctrl && key.alt => {
                if let Some(browser) = self.browser.as_mut() {
                    browser.kill_word_filter();
                }
                return;
            }
            KeyCode::Backspace if !key.ctrl => {
                if let Some(browser) = self.browser.as_mut() {
                    browser.backspace_filter();
                }
                return;
            }
            KeyCode::Char(':') if plain => {
                if self.browser.as_ref().is_some_and(Browser::filter_is_empty) {
                    return self.enter_command_mode();
                }
                if let Some(browser) = self.browser.as_mut() {
                    browser.push_filter(':');
                }
                return;
            }
            KeyCode::Char(c) if !key.ctrl && !key.alt => {
                if let Some(browser) = self.browser.as_mut() {
                    browser.push_filter(c);
                }
                return;
            }
            _ => {}
        }
        if let Some(action) = key::lookup(key) {
            self.apply(action);
        }
    }

    fn browser_enter_dir(&mut self) {
        let result = match self.browser.as_mut() {
            Some(browser) => browser.enter_selected_dir(),
            None => return,
        };
        if let Err(error) = result {
            self.set_message(error, true);
        }
    }

    fn browser_go_parent(&mut self) {
        let result = match self.browser.as_mut() {
            Some(browser) => browser.go_parent(),
            None => return,
        };
        if let Err(error) = result {
            self.set_message(error, true);
        }
    }

    fn browser_open_selected(&mut self) {
        let is_dir = self
            .browser
            .as_ref()
            .and_then(Browser::selected_entry)
            .is_some_and(|entry| entry.is_dir());
        if is_dir {
            return self.browser_enter_dir();
        }
        let Some(path) = self.browser.as_ref().and_then(Browser::selected_midi) else {
            return;
        };
        let path = path.to_string_lossy().into_owned();
        if let Err(error) = self.load(Some(path)) {
            self.set_message(error, true);
        }
    }

    fn handle_pattern_key(&mut self, key: Key) {
        if matches!(self.mode, Mode::Play | Mode::Rec) {
            if let KeyCode::Char(c) = key.code {
                if !key.ctrl && !key.alt && self.note_key(c) {
                    return;
                }
            }
        }
        // Backspace edits nibbles left of the cursor before falling back to
        // the structural block deletion.
        if self.mode.is_editing() && key == Key::new(KeyCode::Backspace) && self.backspace_nibble()
        {
            return;
        }
        if let Some(action) = key::lookup(key) {
            self.apply(action);
            return;
        }
        if self.mode.is_editing() {
            if let KeyCode::Char(c) = key.code {
                if !key.ctrl && !key.alt {
                    if let Some(value) = c.to_digit(16) {
                        self.type_nibble(value as u8);
                    }
                }
            }
        }
    }

    fn handle_code_key(&mut self, key: Key) {
        match key.code {
            KeyCode::Char('z') if key.ctrl => self.undo_module(),
            KeyCode::Char('y') if key.ctrl => self.redo_module(),
            KeyCode::Char('s') if key.ctrl => self.apply(Action::Save),
            KeyCode::Enter if key.alt => self.open_chooser(),
            KeyCode::Function(5) => self.reload_macros(),
            KeyCode::Left => self.code.move_left(),
            KeyCode::Right => self.code.move_right(),
            KeyCode::Up => self.code.move_up(),
            KeyCode::Down => self.code.move_down(),
            KeyCode::Home => self.code.move_home(),
            KeyCode::End => self.code.move_end(),
            KeyCode::Enter => self.code_mutate(|code| code.newline()),
            KeyCode::Backspace => self.code_mutate(|code| code.backspace()),
            KeyCode::Delete => self.code_mutate(|code| code.delete()),
            KeyCode::Tab => self.code_mutate(|code| code.tab()),
            KeyCode::Char(c) if !key.ctrl && !key.alt => {
                self.code_mutate(|code| code.insert(c));
            }
            _ => {}
        }
    }

    fn handle_command_key(&mut self, key: Key) {
        if self.path_completion.is_some() && self.handle_completion_key(key) {
            return;
        }
        let completes = key.code == KeyCode::Tab && !key.shift && !key.ctrl && !key.alt;
        if !completes {
            // Any other key closes the completion menu.
            self.path_completion = None;
        }
        match key.code {
            KeyCode::Esc => self.cancel_command(),
            KeyCode::Enter => self.execute_command_line(),
            KeyCode::Tab if completes => self.complete_input(),
            // Alt-Backspace (and Alt-Ctrl-H, which some terminals send for it)
            // deletes the word before the cursor.
            KeyCode::Backspace if key.alt => self.input.kill_word_backward(),
            KeyCode::Char('h') if key.ctrl && key.alt => self.input.kill_word_backward(),
            KeyCode::Backspace => self.input.backspace(),
            KeyCode::Delete => self.input.delete(),
            KeyCode::Left if key.alt => self.input.move_word_left(),
            KeyCode::Left => self.input.move_left(),
            KeyCode::Right if key.alt => self.input.move_word_right(),
            KeyCode::Right => self.input.move_right(),
            KeyCode::Home => self.input.move_home(),
            KeyCode::End => self.input.move_end(),
            // Emacs/readline bindings.
            KeyCode::Char('a') if key.ctrl => self.input.move_home(),
            KeyCode::Char('e') if key.ctrl => self.input.move_end(),
            KeyCode::Char('b') if key.ctrl => self.input.move_left(),
            KeyCode::Char('f') if key.ctrl => self.input.move_right(),
            KeyCode::Char('d') if key.ctrl => {
                if self.input.is_empty() {
                    // End of input, like readline's EOF.
                    self.cancel_command();
                } else {
                    self.input.delete();
                }
            }
            KeyCode::Char('h') if key.ctrl => self.input.backspace(),
            KeyCode::Char('k') if key.ctrl => self.input.kill_to_end(),
            KeyCode::Char('u') if key.ctrl => self.input.kill_to_start(),
            KeyCode::Char('w') if key.ctrl => self.input.kill_whitespace_word_backward(),
            KeyCode::Char('y') if key.ctrl => self.input.yank(),
            KeyCode::Char('t') if key.ctrl => self.input.transpose(),
            KeyCode::Char('g') if key.ctrl => self.cancel_command(),
            KeyCode::Char('c') if key.ctrl => self.cancel_command(),
            KeyCode::Char('b') if key.alt => self.input.move_word_left(),
            KeyCode::Char('f') if key.alt => self.input.move_word_right(),
            KeyCode::Char('d') if key.alt => self.input.kill_word_forward(),
            KeyCode::Char(c) if !key.ctrl && !key.alt => self.input.insert(c),
            _ => {}
        }
    }

    /// Handles a key while the completion menu is open, returning whether the
    /// key was consumed by the menu.
    fn handle_completion_key(&mut self, key: Key) -> bool {
        let plain = !key.ctrl && !key.alt && !key.shift;
        match key.code {
            KeyCode::Up => self.move_completion(-1),
            KeyCode::Down => self.move_completion(1),
            KeyCode::PageUp => self.move_completion(-COMPLETION_PAGE),
            KeyCode::PageDown => self.move_completion(COMPLETION_PAGE),
            KeyCode::Home => self.select_completion(0),
            KeyCode::End => self.select_completion(usize::MAX),
            // Emacs-style movement inside the menu.
            KeyCode::Char('p') if key.ctrl => self.move_completion(-1),
            KeyCode::Char('n') if key.ctrl => self.move_completion(1),
            KeyCode::Tab | KeyCode::Enter if plain => self.accept_completion(),
            KeyCode::Esc => self.path_completion = None,
            // Typing narrows the list instead of closing it.
            KeyCode::Char(c) if !key.ctrl && !key.alt => {
                self.input.insert(c);
                self.refilter_completions();
            }
            KeyCode::Backspace if key.alt => {
                let floor = self.completion_floor();
                if self.input.cursor() <= floor {
                    return false;
                }
                self.input.kill_word_backward_from(floor);
                self.refilter_completions();
            }
            KeyCode::Backspace if !key.ctrl && !key.shift => {
                let floor = self.completion_floor();
                if self.input.cursor() <= floor {
                    return false;
                }
                self.input.backspace();
                self.refilter_completions();
            }
            _ => return false,
        }
        true
    }

    /// The path argument's start, or 0 when no menu is open.
    fn completion_floor(&self) -> usize {
        self.path_completion
            .as_ref()
            .map(|completion| completion.start)
            .unwrap_or(0)
    }

    /// Re-filters the menu against the typed path, closing it on no matches.
    fn refilter_completions(&mut self) {
        let Some(completion) = self.path_completion.as_mut() else {
            return;
        };
        let text: Vec<char> = self.input.text().chars().collect();
        let cursor = self.input.cursor().min(text.len());
        let start = completion.start.min(cursor);
        completion.end = text.len();
        let fragment: String = text[start..cursor].iter().collect();
        if !fragment.starts_with(&completion.dir_prefix) {
            self.path_completion = None;
            return;
        }
        completion.matches = completion
            .all
            .iter()
            .enumerate()
            .filter(|(_, value)| value.starts_with(&fragment))
            .map(|(index, _)| index)
            .collect();
        completion.selected = 0;
        if completion.matches.is_empty() {
            self.path_completion = None;
        }
    }

    /// Moves the completion highlight by `delta`, clamped to the menu.
    fn move_completion(&mut self, delta: isize) {
        let Some(completion) = self.path_completion.as_mut() else {
            return;
        };
        let last = completion.matches.len().saturating_sub(1);
        completion.selected = if delta < 0 {
            completion.selected.saturating_sub(delta.unsigned_abs())
        } else {
            completion.selected.saturating_add(delta as usize).min(last)
        };
    }

    /// Highlights one candidate, clamped to the menu.
    fn select_completion(&mut self, index: usize) {
        if let Some(completion) = self.path_completion.as_mut() {
            completion.selected = index.min(completion.matches.len().saturating_sub(1));
        }
    }

    /// Inserts the highlighted candidate and closes the menu.
    fn accept_completion(&mut self) {
        let Some(completion) = self.path_completion.take() else {
            return;
        };
        let Some(index) = completion.matches.get(completion.selected) else {
            return;
        };
        let Some(value) = completion.all.get(*index).cloned() else {
            return;
        };
        self.replace_input_range(completion.start, completion.end, &value);
    }

    /// Restores the musical mode that was active before a transient mode.
    fn restore_previous_mode(&mut self) {
        let previous = self.previous_mode;
        self.set_mode(previous);
        self.resume_after_command();
    }

    /// Abandons the command line and returns to the previous mode.
    fn cancel_command(&mut self) {
        self.input.clear();
        self.path_completion = None;
        self.command_failed = false;
        self.restore_previous_mode();
    }

    fn handle_chooser_key(&mut self, key: Key) {
        if key.ctrl {
            match key.code {
                KeyCode::Char('c') => return self.chooser_copy(),
                KeyCode::Char('x') => return self.chooser_cut(),
                KeyCode::Char('v') => return self.chooser_paste(),
                KeyCode::Char('z') => return self.chooser_undo(),
                KeyCode::Char('y') => return self.chooser_redo(),
                _ => {}
            }
        }
        match key.code {
            KeyCode::Esc => {
                self.chooser = None;
                self.set_mode(self.previous_mode);
            }
            KeyCode::Enter => self.accept_chooser(),
            KeyCode::Left => self.move_chooser(-1, 0),
            KeyCode::Right => self.move_chooser(1, 0),
            KeyCode::Up => self.move_chooser(0, -1),
            KeyCode::Down => self.move_chooser(0, 1),
            KeyCode::Char(c) => {
                if let Some(chooser) = self.chooser.as_mut() {
                    chooser.type_hex(c);
                }
            }
            _ => {}
        }
    }

    fn move_chooser(&mut self, dx: i32, dy: i32) {
        if let Some(chooser) = self.chooser.as_mut() {
            chooser.move_by(dx, dy);
        }
    }
}

/// Grows the selection horizontally by one byte inside the anchor cell, or by
/// a whole cell once the head has left the anchor cell.
fn grow_horizontal(selection: &mut Selection, dir: isize, cell: usize, total_cols: usize) {
    let anchor_col = selection.anchor.1;
    let anchor_cell_start = anchor_col / cell * cell;
    let anchor_cell_end = anchor_cell_start + cell - 1;
    if dir > 0 {
        if selection.bounds.right < anchor_cell_end {
            selection.bounds.right = (selection.bounds.right + 2).min(anchor_cell_end);
        } else {
            let head_cell = selection.bounds.right / cell;
            let next = (head_cell + 1) * cell + cell - 1;
            if next < total_cols {
                selection.bounds.right = next;
            }
            selection.bounds.left = anchor_cell_start;
        }
    } else if selection.bounds.left > anchor_cell_start {
        selection.bounds.left = selection
            .bounds
            .left
            .saturating_sub(2)
            .max(anchor_cell_start);
    } else {
        let head_cell = selection.bounds.left / cell;
        if head_cell > 0 {
            selection.bounds.left = (head_cell - 1) * cell;
        }
        selection.bounds.right = anchor_cell_end;
    }
}

/// Shrinks a horizontally extended selection toward its anchor.
///
/// The anchor block is the smallest selection on the extended side: the anchor
/// cell for cell-wide brushes, otherwise the byte(s) covered by the brush. This
/// mirrors `grow_horizontal` step for step, including restoring the near edge
/// that growth snapped to the anchor cell once the head left the cell.
///
/// Returns whether an extension remains on the extended side.
fn shrink_horizontal(selection: &mut Selection) -> bool {
    let anchor_col = selection.anchor.1;
    let cell = selection.cell_nibbles.max(1);
    let anchor_cell_start = anchor_col / cell * cell;
    let anchor_cell_end = anchor_cell_start + cell - 1;
    // Cell-wide brushes shrink by whole cells; narrower brushes keep the
    // byte-by-byte behavior, but only inside the anchor cell.
    let (block_start, block_end, step) = if selection.brush_width >= cell {
        (anchor_cell_start, anchor_cell_end, cell)
    } else {
        let start = anchor_col & !1;
        (start, (start + selection.brush_width - 1) | 1, 2)
    };
    match selection.hdir.cmp(&0) {
        std::cmp::Ordering::Greater => {
            if selection.bounds.right <= block_end {
                return false;
            }
            if selection.bounds.right > anchor_cell_end {
                // Still in (or entering) the whole-cell phase. Step the far
                // edge by a cell and, once it lands on the anchor cell,
                // restore the near edge that growth had snapped.
                let next = selection.bounds.right.saturating_sub(cell);
                if next > anchor_cell_end {
                    selection.bounds.right = next;
                } else {
                    selection.bounds.right = anchor_cell_end;
                    selection.bounds.left = block_start;
                }
            } else if selection.bounds.left < block_start {
                // The far edge is back inside the anchor cell but the near
                // edge is still snapped to the cell boundary.
                selection.bounds.left = block_start;
            } else {
                selection.bounds.right = selection.bounds.right.saturating_sub(step).max(block_end);
            }
            selection.bounds.right > block_end
        }
        std::cmp::Ordering::Less => {
            if selection.bounds.left >= block_start {
                return false;
            }
            if selection.bounds.left < anchor_cell_start {
                // Still in (or returning from) the whole-cell phase.
                let next = selection.bounds.left.saturating_add(cell);
                if next < anchor_cell_start {
                    selection.bounds.left = next;
                } else {
                    selection.bounds.left = anchor_cell_start;
                    selection.bounds.right = block_end;
                }
            } else if selection.bounds.right > block_end {
                // Back inside the anchor cell: restore the snapped near edge
                // before shrinking the far edge any further.
                selection.bounds.right = block_end;
            } else {
                selection.bounds.left = selection.bounds.left.saturating_add(step).min(block_start);
            }
            selection.bounds.left < block_start
        }
        std::cmp::Ordering::Equal => false,
    }
}

/// Grows the selection vertically by the captured brush height.
fn grow_vertical(selection: &mut Selection, dir: isize, rows: usize) {
    let step = selection.brush_height.max(1);
    if dir > 0 {
        selection.bounds.bottom = (selection.bounds.bottom + step).min(rows - 1);
    } else {
        selection.bounds.top = selection.bounds.top.saturating_sub(step);
    }
}

/// Shrinks a vertically extended selection toward its anchor.
///
/// Returns whether an extension remains on the extended side.
fn shrink_vertical(selection: &mut Selection) -> bool {
    let step = selection.brush_height.max(1);
    let block_end = selection.brush_bottom;
    // Shrinking downward must stop at the far edge of the aligned anchor
    // block so the brush height is preserved, mirroring the upward case.
    match selection.vdir.cmp(&0) {
        std::cmp::Ordering::Greater => {
            if selection.bounds.bottom > block_end {
                selection.bounds.bottom =
                    selection.bounds.bottom.saturating_sub(step).max(block_end);
                selection.bounds.bottom > block_end
            } else {
                false
            }
        }
        std::cmp::Ordering::Less => {
            if selection.bounds.top < selection.brush_top {
                selection.bounds.top = (selection.bounds.top + step).min(selection.brush_top);
                selection.bounds.top < selection.brush_top
            } else {
                false
            }
        }
        std::cmp::Ordering::Equal => false,
    }
}

fn module_source(project: &mtrak_midi_io::Project, id: u8) -> Option<String> {
    if let Some(source) = builtin_source(id) {
        return Some(source.to_string());
    }
    project.modules.get(&id).cloned()
}

/// Draws a fresh seed from system entropy for `:seed random`.
///
/// This is the only place randomness enters the seed, and it runs on an explicit
/// user command, so renders stay a pure function of the saved seed.
fn fresh_seed() -> u64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos() as u64)
        .unwrap_or(0);
    // SplitMix64's finalizer, so seeds taken in the same nanosecond still differ.
    let mut x = nanos ^ 0x9E37_79B9_7F4A_7C15;
    x ^= x >> 30;
    x = x.wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x ^= x >> 27;
    x = x.wrapping_mul(0x94D0_49BB_1331_11EB);
    x ^ (x >> 31)
}

/// The raw three argument bytes of a call, as six uppercase hex characters.
fn raw_args(call: MacroCall) -> String {
    format!("{:02X}{:02X}{:02X}", call.arg1, call.arg2, call.arg3)
}

fn render_cell(event: &str, offset: Option<&str>, offsets_visible: bool) -> String {
    match (offsets_visible, offset) {
        (true, Some(offset)) => format!("{event}+{offset}"),
        _ => event.to_string(),
    }
}

// --- Note-entry maps ---------------------------------------------------------

fn scale_map() -> Vec<(char, u8)> {
    let mut map = vec![
        ('z', 0),
        ('x', 1),
        ('c', 2),
        ('v', 3),
        ('b', 4),
        ('n', 5),
        ('m', 6),
        (',', 7),
    ];
    for (i, key_char) in ['q', 'w', 'e', 'r', 't', 'y', 'u', 'i'].iter().enumerate() {
        map.push((*key_char, 12 + i as u8));
    }
    map
}

fn chromatic_map() -> Vec<(char, u8)> {
    let mut map = vec![
        ('z', 0),
        ('s', 1),
        ('x', 2),
        ('d', 3),
        ('c', 4),
        ('v', 5),
        ('g', 6),
        ('b', 7),
        ('h', 8),
        ('n', 9),
        ('j', 10),
        ('m', 11),
        (',', 12),
    ];
    for (i, key_char) in [
        'q', '2', 'w', '3', 'e', 'r', '5', 't', '6', 'y', '7', 'u', 'i',
    ]
    .iter()
    .enumerate()
    {
        map.push((*key_char, 12 + i as u8));
    }
    map
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{cwd_guard, cwd_lock};
    use mtrak_core::event::MacroCall;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static DIR_COUNTER: AtomicUsize = AtomicUsize::new(0);

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "mtrak-app-browser-{}-{}-{}",
            std::process::id(),
            DIR_COUNTER.fetch_add(1, Ordering::SeqCst),
            name
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write_project_file(dir: &std::path::Path, name: &str) -> PathBuf {
        let project = mtrak_midi_io::Project::new(Composition::new());
        let bytes = mtrak_midi_io::smf::save_project(&project, None).unwrap();
        let path = dir.join(name);
        std::fs::write(&path, bytes).unwrap();
        path
    }

    fn app_with(rows: usize, tracks: usize) -> App {
        let mut project = mtrak_midi_io::Project::new(Composition::new());
        {
            let pattern = project.composition.pattern_mut(PatternId(0)).unwrap();
            pattern.resize_rows(rows).unwrap();
            pattern.resize_tracks(tracks).unwrap();
        }
        let mut app = App::new(project);
        // Most tests exercise the editor; action/mode tests switch explicitly.
        app.set_mode(Mode::Edit);
        app
    }

    /// A module-`00` note-on macro call, or `None` for an empty slot.
    fn note(key: u8, velocity: u8) -> Option<MacroCall> {
        Some(MacroCall::new(0x00, 0x90, key, velocity))
    }

    fn slot_value(app: &App, row: usize, track: usize) -> Option<MacroCall> {
        app.pattern().slot(row, track).unwrap().value
    }

    fn type_hex(app: &mut App, hex: &str) {
        for c in hex.chars() {
            app.handle_key(Key::ch(c));
        }
    }

    #[test]
    fn nibble_cursor_wraps_across_tracks() {
        let mut app = app_with(4, 3);
        // Move right through all eight event nibbles.
        for _ in 0..7 {
            app.apply(Action::MoveRight);
        }
        assert_eq!(app.cursor(), (0, 0, 7));
        app.apply(Action::MoveRight);
        assert_eq!(app.cursor(), (0, 1, 0), "wraps to the next track");
        app.apply(Action::MoveLeft);
        assert_eq!(app.cursor(), (0, 0, 7), "wraps back");
        app.apply(Action::MoveLeft);
        assert_eq!(app.cursor(), (0, 0, 6));
    }

    #[test]
    fn offsets_skip_the_plus_separator() {
        let mut app = app_with(4, 2);
        app.apply(Action::ToggleOffsets);
        assert_eq!(app.nibbles_per_cell(), 12);
        for _ in 0..7 {
            app.apply(Action::MoveRight);
        }
        assert_eq!(app.cursor(), (0, 0, 7));
        app.apply(Action::MoveRight);
        assert_eq!(app.cursor(), (0, 0, 8), "first offset nibble");
        let display = app.cell_text(0, 0);
        assert_eq!(display.chars().nth(8), Some('+'));
        // Four more moves reach the next track's first event nibble.
        for _ in 0..4 {
            app.apply(Action::MoveRight);
        }
        assert_eq!(app.cursor(), (0, 1, 0));
    }

    #[test]
    fn typing_commits_immediately_and_undoes_per_cell_session() {
        let mut app = app_with(4, 2);
        type_hex(&mut app, "00903C64");
        assert_eq!(slot_value(&app, 0, 0), note(60, 100));
        app.apply(Action::Undo);
        assert_eq!(slot_value(&app, 0, 0), None);
        app.apply(Action::Redo);
        assert_eq!(slot_value(&app, 0, 0), note(60, 100));
    }

    #[test]
    fn leaving_a_partial_cell_zero_fills_the_missing_bytes() {
        let mut app = app_with(4, 2);
        // Only the first six nibbles of a note-on are entered.
        type_hex(&mut app, "00903C");
        app.apply(Action::MoveDown);
        assert_eq!(slot_value(&app, 0, 0), note(60, 0));
        // A fully typed call, even one whose ID is zero, is a valid slot.
        app.apply(Action::TopLeft);
        app.apply(Action::MoveDown);
        app.apply(Action::MoveUp);
        type_hex(&mut app, "00000000");
        app.apply(Action::MoveDown);
        assert_eq!(slot_value(&app, 0, 0), Some(MacroCall::new(0, 0, 0, 0)));
    }

    #[test]
    fn invalid_offset_is_reported_before_leaving_the_cell() {
        // One track, so the last offset nibble does not wrap away from the cell.
        let mut app = app_with(4, 1);
        app.apply(Action::ToggleOffsets);
        type_hex(&mut app, "00903C640018");
        assert!(app.offset_invalid());
        app.nibble = 10;
        type_hex(&mut app, "00");
        assert!(!app.offset_invalid());
    }

    #[test]
    fn offsets_validate_and_clamp_on_leave() {
        let mut app = app_with(4, 2);
        app.apply(Action::ToggleOffsets);
        // row_ticks = tpb 24 / lpb 4 = 6, so valid offsets are 0..5.
        type_hex(&mut app, "00903C640018");
        assert_eq!(app.cursor(), (0, 1, 0), "wrapped after the offset nibbles");
        assert_eq!(app.pattern().slot(0, 0).unwrap().offset, 5);
    }

    #[test]
    fn offset_display_is_four_fixed_hex_digits() {
        let mut app = app_with(4, 2);
        app.project
            .composition
            .pattern_mut(PatternId(0))
            .unwrap()
            .set_value(0, 0, note(60, 100));
        app.project
            .composition
            .pattern_mut(PatternId(0))
            .unwrap()
            .slot_mut(0, 0)
            .unwrap()
            .offset = 5;
        app.apply(Action::ToggleOffsets);
        assert!(app.cell_text(0, 0).ends_with("+0005"));
        // A cell with no event still shows a zero offset column.
        assert!(app.cell_text(1, 0).ends_with("+0000"));
    }

    #[test]
    fn offset_visibility_resets_when_a_new_pattern_is_selected() {
        let mut app = app_with(4, 2);
        app.apply(Action::ToggleOffsets);
        assert!(app.offsets_visible());
        app.execute(Command::PatternNew(Some(4))).unwrap();
        assert!(
            !app.offsets_visible(),
            "visibility resets for a newly selected pattern"
        );
    }

    #[test]
    fn clear_block_clears_whole_slots_and_undoes() {
        let mut app = app_with(4, 2);
        app.project
            .composition
            .pattern_mut(PatternId(0))
            .unwrap()
            .set_value(0, 0, note(60, 100));
        app.project
            .composition
            .pattern_mut(PatternId(0))
            .unwrap()
            .set_value(0, 1, note(62, 100));
        // Full-width brush covers both tracks.
        app.apply(Action::BrushWider);
        app.apply(Action::BrushWider);
        app.apply(Action::BrushWider);
        app.apply(Action::ClearBlock);
        assert_eq!(slot_value(&app, 0, 0), None);
        assert_eq!(slot_value(&app, 0, 1), None);
        app.apply(Action::Undo);
        assert_eq!(slot_value(&app, 0, 0), note(60, 100));
        assert_eq!(slot_value(&app, 0, 1), note(62, 100));
    }

    #[test]
    fn clear_block_clears_the_cursor_cell_in_play_and_rec() {
        for mode in [Mode::Play, Mode::Rec] {
            let mut app = app_with(4, 2);
            app.project
                .composition
                .pattern_mut(PatternId(0))
                .unwrap()
                .set_value(0, 0, note(60, 100));
            app.project
                .composition
                .pattern_mut(PatternId(0))
                .unwrap()
                .set_value(0, 1, note(62, 100));
            // A non-zero nibble must not turn `.` into a partial byte clear.
            app.apply(Action::MoveRight);
            app.apply(Action::MoveRight);
            app.set_mode(mode);
            app.apply(Action::ClearBlock);
            assert_eq!(slot_value(&app, 0, 0), None, "{mode:?}");
            assert_eq!(
                slot_value(&app, 0, 1),
                note(62, 100),
                "only the cursor cell is cleared in {mode:?}"
            );
            assert_eq!(app.cursor(), (0, 0, 2), "the cursor is unchanged");
            app.apply(Action::Undo);
            assert_eq!(slot_value(&app, 0, 0), note(60, 100), "{mode:?}");
        }
    }

    #[test]
    fn clear_block_while_playing_drops_pending_events() {
        let mut app = app_with(8, 1);
        {
            let slot = app
                .project
                .composition
                .pattern_mut(PatternId(0))
                .unwrap()
                .slot_mut(0, 0)
                .unwrap();
            slot.value = note(67, 100);
            slot.offset = 3;
        }
        let (midi, sent) = RecordingMidi::new();
        app.set_midi(Box::new(midi));

        app.start_playback();
        app.tick_playback(25_000);
        app.handle_key(Key::ctrl(KeyCode::Char('r')));
        app.apply(Action::ClearBlock);
        assert_eq!(slot_value(&app, 0, 0), None);
        // Keep playing past where the cleared note would have sounded.
        app.tick_playback(300_000);
        assert!(
            !sent.borrow().iter().any(|message| {
                message.len() >= 3 && message[0] & 0xF0 == 0x90 && message[1] == 67
            }),
            "the cleared cell's pending event is not emitted"
        );
    }

    #[test]
    fn esc_cancels_a_selection_and_resets_the_brush_without_mutating() {
        let mut app = app_with(4, 2);
        app.apply(Action::BrushWider);
        app.apply(Action::BrushTaller);
        assert_eq!(app.brush_width(), BrushWidth::Two);
        assert_eq!(app.brush_height(), BrushHeight::Lpb);
        app.apply(Action::SelectDown);
        assert!(app.selection().is_some());
        app.apply(Action::CancelSelection);
        assert!(app.selection().is_none());
        assert_eq!(app.brush_width(), BrushWidth::One);
        assert_eq!(app.brush_height(), BrushHeight::One);
    }

    #[test]
    fn copy_paste_preserves_nibble_alignment() {
        let mut app = app_with(4, 2);
        type_hex(&mut app, "00903C64");
        app.apply(Action::TopLeft);
        app.apply(Action::BrushWider);
        app.apply(Action::BrushWider); // eight nibbles
        app.apply(Action::Copy);
        app.row = 2;
        app.track = 0;
        app.nibble = 0;
        app.apply(Action::Paste);
        assert_eq!(slot_value(&app, 2, 0), note(60, 100));
        // The destination offset is untouched when offsets are hidden.
        assert_eq!(app.pattern().slot(2, 0).unwrap().offset, 0);
    }

    #[test]
    fn cut_clears_the_whole_touched_slots() {
        let mut app = app_with(4, 2);
        type_hex(&mut app, "00903C64");
        app.apply(Action::TopLeft);
        app.apply(Action::BrushWider);
        app.apply(Action::BrushWider);
        app.apply(Action::Cut);
        assert_eq!(slot_value(&app, 0, 0), None);
        assert!(!app.clipboard.is_empty());
    }

    #[test]
    fn structural_shifts_do_not_split_cells() {
        let mut app = app_with(4, 2);
        app.project
            .composition
            .pattern_mut(PatternId(0))
            .unwrap()
            .set_value(0, 0, note(60, 100));
        app.project
            .composition
            .pattern_mut(PatternId(0))
            .unwrap()
            .set_value(0, 1, note(62, 100));
        // A two-nibble brush only touches track 0.
        app.apply(Action::BrushWider);
        app.apply(Action::InsertBlock);
        assert_eq!(slot_value(&app, 1, 0), note(60, 100));
        assert_eq!(slot_value(&app, 0, 1), note(62, 100), "track 1 unmoved");
    }

    #[test]
    fn screens_switch_with_function_keys() {
        let mut app = app_with(4, 2);
        assert_eq!(app.screen(), Screen::Pattern);
        app.handle_key(Key::new(KeyCode::Function(4)));
        assert_eq!(app.screen(), Screen::Code);
        app.handle_key(Key::new(KeyCode::Function(1)));
        assert_eq!(app.screen(), Screen::Help);
        app.handle_key(Key::new(KeyCode::Function(3)));
        assert_eq!(app.screen(), Screen::Pattern);
    }

    #[test]
    fn playback_runs_to_the_end_of_the_pattern() {
        // One note in the first row: playback used to stop as soon as the last
        // event had been sent, i.e. right after the first row.
        let mut app = app_with(8, 1);
        app.project
            .composition
            .pattern_mut(PatternId(0))
            .unwrap()
            .set_value(0, 0, note(60, 100));
        app.start_playback();
        assert!(app.is_playing());
        // 24 TPB / 4 LPB = 6 ticks per row, 8 rows = 48 ticks at 120 BPM.
        app.tick_playback(500_000);
        assert!(app.is_playing(), "plays past the last event");
        app.tick_playback(500_000);
        assert!(!app.is_playing(), "stops at the pattern end");

        // A pattern without events also plays its full length.
        let mut app = app_with(8, 1);
        app.start_playback();
        assert!(app.is_playing());
        app.tick_playback(500_000);
        assert!(app.is_playing());
    }

    #[test]
    fn tab_completes_paths_in_read_and_write_commands() {
        let dir = std::env::temp_dir().join(format!("mtrak-app-complete-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("unique.mid"), b"").unwrap();
        std::fs::write(dir.join("with space.mid"), b"").unwrap();
        let dir = dir.to_string_lossy().into_owned();

        let mut app = app_with(4, 1);
        app.handle_key(Key::ch(':'));
        type_hex(&mut app, &format!("r {dir}/uni"));
        app.handle_key(Key::new(KeyCode::Tab));
        assert_eq!(app.input_text(), format!("r {dir}/unique.mid"));
        assert_eq!(app.input_cursor(), app.input_text().chars().count());
        assert_eq!(app.mode(), Mode::Command, "Tab keeps command mode open");

        // File names with spaces are completed as one argument.
        app.handle_key(Key::new(KeyCode::Esc));
        app.handle_key(Key::ch(':'));
        type_hex(&mut app, &format!("w {dir}/with"));
        app.handle_key(Key::new(KeyCode::Tab));
        assert_eq!(app.input_text(), format!("w {dir}/with space.mid"));

        // Other commands and a Tab on the command name do nothing.
        app.handle_key(Key::new(KeyCode::Esc));
        app.handle_key(Key::ch(':'));
        type_hex(&mut app, "bpm 12");
        app.handle_key(Key::new(KeyCode::Tab));
        assert_eq!(app.input_text(), "bpm 12");
    }

    #[test]
    fn command_line_emacs_shortcuts() {
        let mut app = app_with(4, 1);
        app.handle_key(Key::ch(':'));
        type_hex(&mut app, "r /tmp/song.mid");

        // Alt-Backspace deletes the word before the cursor...
        app.handle_key(Key::alt(KeyCode::Backspace));
        assert_eq!(app.input_text(), "r /tmp/song.");
        // ...and Ctrl-Y puts it back.
        app.handle_key(Key::ctrl(KeyCode::Char('y')));
        assert_eq!(app.input_text(), "r /tmp/song.mid");

        // Ctrl-A/Ctrl-K/Ctrl-Y: home, kill the line, yank it back.
        app.handle_key(Key::ctrl(KeyCode::Char('a')));
        assert_eq!(app.input_cursor(), 0);
        app.handle_key(Key::ctrl(KeyCode::Char('k')));
        assert_eq!(app.input_text(), "");
        app.handle_key(Key::ctrl(KeyCode::Char('y')));
        assert_eq!(app.input_text(), "r /tmp/song.mid");

        // Ctrl-E goes to the end, Ctrl-W kills the whole argument.
        app.handle_key(Key::ctrl(KeyCode::Char('e')));
        assert_eq!(app.input_cursor(), app.input_text().chars().count());
        app.handle_key(Key::ctrl(KeyCode::Char('w')));
        assert_eq!(app.input_text(), "r ");
        assert_eq!(app.input_cursor(), 2);

        // Ctrl-C abandons the command.
        app.handle_key(Key::ctrl(KeyCode::Char('c')));
        assert_eq!(app.mode(), Mode::Edit);
        assert!(app.input_text().is_empty());
    }

    #[test]
    fn ctrl_d_on_an_empty_command_line_closes_it() {
        let mut app = app_with(4, 1);
        app.handle_key(Key::ch(':'));
        assert_eq!(app.mode(), Mode::Command);
        app.handle_key(Key::ctrl(KeyCode::Char('d')));
        assert_eq!(app.mode(), Mode::Edit);

        // With text, Ctrl-D deletes the character at the cursor instead.
        app.handle_key(Key::ch(':'));
        type_hex(&mut app, "abc");
        app.handle_key(Key::ctrl(KeyCode::Char('a')));
        app.handle_key(Key::ctrl(KeyCode::Char('d')));
        assert_eq!(app.input_text(), "bc");
        assert_eq!(app.mode(), Mode::Command);
    }

    #[test]
    fn completion_menu_navigates_and_accepts_with_tab_or_enter() {
        let dir =
            std::env::temp_dir().join(format!("mtrak-app-complete-list-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        for name in ["aa.mid", "bb.mid", "cc.mid"] {
            std::fs::write(dir.join(name), b"").unwrap();
        }
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        let dir = dir.to_string_lossy().into_owned();
        let expected = vec![
            format!("{dir}/aa.mid"),
            format!("{dir}/bb.mid"),
            format!("{dir}/cc.mid"),
            format!("{dir}/sub/"),
        ];

        let mut app = app_with(4, 1);
        let open_menu = |app: &mut App| {
            app.handle_key(Key::new(KeyCode::Esc));
            app.handle_key(Key::ch(':'));
            type_hex(app, &format!("r {dir}/"));
            app.handle_key(Key::new(KeyCode::Tab));
            assert_eq!(app.input_text(), format!("r {dir}/"));
            let (values, matches, selected) = app.path_completions().unwrap();
            assert_eq!(values.to_vec(), expected);
            assert_eq!(matches.len(), 4);
            assert_eq!(selected, 0);
            assert_eq!(app.mode(), Mode::Command);
        };
        let selected = |app: &App| app.path_completions().unwrap().2;

        // Opening the menu leaves the first candidate highlighted.
        open_menu(&mut app);
        assert_eq!(selected(&app), 0);

        // Arrows, Home/End, and PgUp/PgDn move the highlight (clamped).
        app.handle_key(Key::new(KeyCode::Down));
        assert_eq!(selected(&app), 1);
        app.handle_key(Key::new(KeyCode::Down));
        assert_eq!(selected(&app), 2);
        app.handle_key(Key::new(KeyCode::End));
        assert_eq!(selected(&app), 3);
        app.handle_key(Key::new(KeyCode::Down));
        assert_eq!(selected(&app), 3, "clamped at the end");
        app.handle_key(Key::new(KeyCode::PageDown));
        assert_eq!(selected(&app), 3);
        app.handle_key(Key::new(KeyCode::Home));
        assert_eq!(selected(&app), 0);
        app.handle_key(Key::new(KeyCode::PageUp));
        assert_eq!(selected(&app), 0, "clamped at the start");
        app.handle_key(Key::ctrl(KeyCode::Char('n')));
        assert_eq!(selected(&app), 1);
        app.handle_key(Key::ctrl(KeyCode::Char('p')));
        assert_eq!(selected(&app), 0);

        // Tab accepts the highlighted candidate without running the command.
        app.handle_key(Key::new(KeyCode::Down));
        app.handle_key(Key::new(KeyCode::Tab));
        assert_eq!(app.input_text(), format!("r {dir}/bb.mid"));
        assert!(app.path_completions().is_none());
        assert_eq!(app.mode(), Mode::Command);

        // Enter does the same.
        open_menu(&mut app);
        app.handle_key(Key::new(KeyCode::Down));
        app.handle_key(Key::new(KeyCode::Down));
        app.handle_key(Key::new(KeyCode::Enter));
        assert_eq!(app.input_text(), format!("r {dir}/cc.mid"));
        assert!(app.path_completions().is_none());
        assert_eq!(app.mode(), Mode::Command);

        // Esc only closes the menu; it does not abandon the command line.
        open_menu(&mut app);
        app.handle_key(Key::new(KeyCode::Esc));
        assert!(app.path_completions().is_none());
        assert_eq!(app.mode(), Mode::Command);
        assert_eq!(app.input_text(), format!("r {dir}/"));
    }

    #[test]
    fn typing_narrows_the_completion_menu() {
        let dir =
            std::env::temp_dir().join(format!("mtrak-app-complete-narrow-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        for name in ["aa.mid", "bb.mid", "cc.mid"] {
            std::fs::write(dir.join(name), b"").unwrap();
        }
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        let dir = dir.to_string_lossy().into_owned();

        let mut app = app_with(4, 1);
        app.handle_key(Key::ch(':'));
        type_hex(&mut app, &format!("r {dir}/"));
        app.handle_key(Key::new(KeyCode::Tab));
        assert_eq!(app.path_completions().unwrap().1.len(), 4);

        // Typing narrows the match list and keeps the menu open...
        app.handle_key(Key::ch('c'));
        assert_eq!(app.input_text(), format!("r {dir}/c"));
        let (values, matches, selected) = app.path_completions().unwrap();
        assert_eq!(values[matches[selected]], format!("{dir}/cc.mid"));
        assert_eq!(matches.len(), 1);
        // ...and Tab accepts the only match.
        app.handle_key(Key::new(KeyCode::Tab));
        assert_eq!(app.input_text(), format!("r {dir}/cc.mid"));
        assert!(app.path_completions().is_none());

        // Backspace widens the list again.
        app.handle_key(Key::new(KeyCode::Esc));
        app.handle_key(Key::ch(':'));
        type_hex(&mut app, &format!("r {dir}/"));
        app.handle_key(Key::new(KeyCode::Tab));
        app.handle_key(Key::ch('c'));
        assert_eq!(app.path_completions().unwrap().1.len(), 1);
        app.handle_key(Key::new(KeyCode::Backspace));
        assert_eq!(app.input_text(), format!("r {dir}/"));
        assert_eq!(app.path_completions().unwrap().1.len(), 4);

        // Alt-Backspace removes the whole typed word.
        app.handle_key(Key::ch('c'));
        app.handle_key(Key::ch('c'));
        assert_eq!(app.path_completions().unwrap().1.len(), 1);
        app.handle_key(Key::alt(KeyCode::Backspace));
        assert_eq!(app.input_text(), format!("r {dir}/"));
        assert_eq!(app.path_completions().unwrap().1.len(), 4);

        // A prefix with no matches closes the menu but keeps the text.
        for ch in "zzz".chars() {
            app.handle_key(Key::ch(ch));
        }
        assert!(app.path_completions().is_none());
        assert_eq!(app.input_text(), format!("r {dir}/zzz"));
    }

    #[test]
    fn record_step_is_session_local_and_set_by_alt_digits_and_the_command() {
        let mut app = app_with(8, 2);
        assert_eq!(app.recording_step(), 1);
        app.handle_key(Key::alt(KeyCode::Char('3')));
        assert_eq!(app.recording_step(), 3);
        app.handle_key(Key::ch(':'));
        type_hex(&mut app, "step 17");
        app.handle_key(Key::new(KeyCode::Enter));
        assert_eq!(app.recording_step(), 17);
        assert_eq!(app.mode(), Mode::Edit);
    }

    #[test]
    fn transpose_shifts_keyboard_input_and_is_session_local() {
        let mut app = app_with(4, 1);
        assert_eq!(app.transpose(), 0);
        assert!(!app.is_dirty());

        app.handle_key(Key::new(KeyCode::Function(8)));
        assert_eq!(app.transpose(), 12);
        assert!(!app.is_dirty(), "transpose is a session setting");
        app.handle_key(Key::ctrl(KeyCode::Char('r')));
        app.handle_key(Key::ch('z'));
        assert_eq!(slot_value(&app, 0, 0), note(72, 100));

        let mut app = app_with(4, 1);
        app.handle_key(Key::new(KeyCode::Function(7)));
        app.handle_key(Key::new(KeyCode::Function(7)));
        assert_eq!(app.transpose(), -24);
        app.handle_key(Key::ctrl(KeyCode::Char('r')));
        app.handle_key(Key::ch('z'));
        assert_eq!(slot_value(&app, 0, 0), note(36, 100));
    }

    #[test]
    fn transpose_command_sets_reports_and_clamps() {
        let mut app = app_with(4, 1);
        app.handle_key(Key::ch(':'));
        type_hex(&mut app, "transpose -12");
        app.handle_key(Key::new(KeyCode::Enter));
        assert_eq!(app.transpose(), -12);
        assert!(!app.is_dirty());
        app.handle_key(Key::ctrl(KeyCode::Char('r')));
        app.handle_key(Key::ch('z'));
        assert_eq!(slot_value(&app, 0, 0), note(48, 100));

        // No argument reports the current value.
        let mut app = app_with(4, 1);
        app.set_transpose(5);
        app.handle_key(Key::ch(':'));
        type_hex(&mut app, "transpose");
        app.handle_key(Key::new(KeyCode::Enter));
        assert_eq!(app.message().map(|m| m.text.as_str()), Some("transpose +5"));

        // Out-of-range values are rejected and leave the setting unchanged.
        app.handle_key(Key::ch(':'));
        type_hex(&mut app, "transpose 999");
        app.handle_key(Key::new(KeyCode::Enter));
        assert!(app.command_failed());
        assert_eq!(app.transpose(), 5);
        app.handle_key(Key::new(KeyCode::Esc));

        // F7/F8 saturate instead of overflowing.
        app.set_transpose(MAX_TRANSPOSE);
        app.handle_key(Key::new(KeyCode::Function(8)));
        assert_eq!(app.transpose(), MAX_TRANSPOSE);
        app.set_transpose(MIN_TRANSPOSE);
        app.handle_key(Key::new(KeyCode::Function(7)));
        assert_eq!(app.transpose(), MIN_TRANSPOSE);

        // Notes clamp to the MIDI range.
        let mut app = app_with(4, 1);
        app.set_transpose(MAX_TRANSPOSE);
        app.handle_key(Key::ctrl(KeyCode::Char('r')));
        app.handle_key(Key::ch('z'));
        assert_eq!(slot_value(&app, 0, 0), note(127, 100));

        let mut app = app_with(4, 1);
        app.set_transpose(MIN_TRANSPOSE);
        app.handle_key(Key::ctrl(KeyCode::Char('r')));
        app.handle_key(Key::ch('z'));
        assert_eq!(slot_value(&app, 0, 0), note(0, 100));
    }

    #[test]
    fn seed_command_sets_reports_and_rerolls() {
        let mut app = app_with(4, 2);
        assert_eq!(app.project.composition.seed(), 0, "fresh projects seed 0");

        app.execute(Command::Seed(SeedArg::Set(0x1234))).unwrap();
        assert_eq!(app.project.composition.seed(), 0x1234);
        assert!(app.is_dirty(), "changing the seed is a project edit");

        // Showing the seed reports it without mutating the project.
        app.dirty = false;
        app.execute(Command::Seed(SeedArg::Show)).unwrap();
        let text = app.message().map(|m| m.text.clone()).unwrap_or_default();
        assert!(text.contains("0000000000001234"), "{text}");
        assert!(!app.is_dirty(), "showing the seed is not an edit");

        // A fresh seed changes the value and reports it.
        app.execute(Command::Seed(SeedArg::Random)).unwrap();
        assert_ne!(app.project.composition.seed(), 0x1234);
        assert!(app.is_dirty());
    }

    #[test]
    fn ctrl_q_quits_from_every_screen() {
        for function in [1u8, 2, 3, 4] {
            let mut app = app_with(4, 2);
            app.handle_key(Key::new(KeyCode::Function(function)));
            app.handle_key(Key::ctrl(KeyCode::Char('q')));
            assert!(app.should_quit(), "ctrl-q on screen {function}");
        }
    }

    #[test]
    fn quitting_during_playback_releases_every_channel() {
        let mut app = app_with(4, 1);
        let (midi, sent) = RecordingMidi::new();
        app.set_midi(Box::new(midi));

        app.start_playback();
        app.handle_key(Key::ctrl(KeyCode::Char('q')));
        assert!(app.should_quit());
        assert!(!app.is_playing());

        let messages = sent.borrow().clone();
        assert_eq!(messages.len(), 16);
        for (channel, message) in messages.iter().enumerate() {
            assert_eq!(message, &[0xB0 | channel as u8, 123, 0]);
        }
    }

    #[test]
    fn ctrl_s_saves_without_typing_on_the_code_screen() {
        let mut app = app_with(4, 2);
        app.handle_key(Key::new(KeyCode::Function(4)));
        let line = app.code_editor().line(0).to_vec();
        app.handle_key(Key::ctrl(KeyCode::Char('s')));
        assert_eq!(app.code_editor().line(0), &line[..], "no 's' is typed");
        assert!(!app.should_quit());
    }

    #[test]
    fn alt_enter_opens_the_chooser() {
        let mut app = app_with(4, 2);
        app.handle_key(Key::alt(KeyCode::Enter));
        assert_eq!(app.mode(), Mode::Chooser);
        app.handle_key(Key::new(KeyCode::Esc));

        // On the Code screen Alt-Enter must not fall through to a newline.
        app.handle_key(Key::new(KeyCode::Function(4)));
        let lines = app.code_editor().line_count();
        app.handle_key(Key::alt(KeyCode::Enter));
        assert_eq!(app.mode(), Mode::Chooser);
        assert_eq!(app.code_editor().line_count(), lines);
    }

    #[test]
    fn chooser_creates_a_pattern_at_the_jumped_id() {
        let mut app = app_with(4, 2);
        app.apply(Action::OpenChooser);
        assert_eq!(app.mode(), Mode::Chooser);
        for c in "4f".chars() {
            app.handle_key(Key::ch(c));
        }
        app.handle_key(Key::new(KeyCode::Enter));
        assert_eq!(app.mode(), Mode::Edit);
        assert_eq!(app.current_pattern(), PatternId(0x4F));
        assert!(app.pattern_exists(0x4F));
    }

    #[test]
    fn chooser_esc_cancels_without_changing_the_current_item() {
        let mut app = app_with(4, 2);
        app.apply(Action::OpenChooser);
        for c in "10".chars() {
            app.handle_key(Key::ch(c));
        }
        app.handle_key(Key::new(KeyCode::Esc));
        assert_eq!(app.mode(), Mode::Edit);
        assert_eq!(app.current_pattern(), PatternId(0));
        assert!(!app.pattern_exists(0x10));
    }

    #[test]
    fn chooser_protects_the_main_pattern() {
        let mut app = app_with(4, 2);
        app.apply(Action::OpenChooser);
        app.handle_key(Key::ctrl(KeyCode::Char('x')));
        assert!(app.pattern_exists(0), "main pattern cannot be cut");
    }

    #[test]
    fn chooser_pattern_copy_paste_preserves_destination_id() {
        let mut app = app_with(4, 2);
        app.project
            .composition
            .pattern_mut(PatternId(0))
            .unwrap()
            .set_value(0, 0, note(60, 100));
        app.execute(Command::PatternNew(Some(4))).unwrap();
        app.apply(Action::OpenChooser);
        app.chooser.as_mut().unwrap().cursor = 0;
        app.handle_key(Key::ctrl(KeyCode::Char('c')));
        app.chooser.as_mut().unwrap().cursor = 0x20;
        app.handle_key(Key::ctrl(KeyCode::Char('v')));
        app.handle_key(Key::new(KeyCode::Esc));
        assert!(app.pattern_exists(0x20));
        assert_eq!(
            app.project()
                .composition
                .pattern(PatternId(0x20))
                .unwrap()
                .slot(0, 0)
                .unwrap()
                .value,
            note(60, 100)
        );
    }

    #[test]
    fn code_screen_creates_lazy_user_modules_and_edits_them() {
        let mut app = app_with(4, 2);
        app.handle_key(Key::new(KeyCode::Function(4)));
        app.apply(Action::OpenChooser);
        for c in "40".chars() {
            app.handle_key(Key::ch(c));
        }
        app.handle_key(Key::new(KeyCode::Enter));
        assert_eq!(app.module_id(), 0x40);
        assert!(app.module_source(0x40).unwrap().contains("(fn M.run"));
        app.handle_key(Key::ch('X'));
        assert!(app.project().modules.get(&0x40).unwrap().contains('X'));
        app.handle_key(Key::ctrl(KeyCode::Char('z')));
        assert!(!app.project().modules.get(&0x40).unwrap().contains('X'));
    }

    #[test]
    fn builtin_modules_are_read_only() {
        let mut app = app_with(4, 2);
        app.handle_key(Key::new(KeyCode::Function(4)));
        app.select_module(1);
        assert!(app.module_readonly(1));
        let before = app.project().modules.get(&1).cloned();
        app.handle_key(Key::ch('X'));
        assert_eq!(app.project().modules.get(&1).cloned(), before);
        assert!(app.message().unwrap().is_error);
    }

    #[test]
    fn per_pattern_undo_histories_are_isolated() {
        let mut app = app_with(4, 2);
        type_hex(&mut app, "00903C64"); // pattern 0
        app.execute(Command::PatternNew(Some(4))).unwrap();
        let second = app.current_pattern();
        type_hex(&mut app, "00904064"); // pattern 1
        app.execute(Command::PatternSelect(PatternId(0))).unwrap();
        app.apply(Action::Undo);
        assert_eq!(slot_value(&app, 0, 0), None);
        assert_eq!(
            app.project()
                .composition
                .pattern(second)
                .unwrap()
                .slot(0, 0)
                .unwrap()
                .value,
            note(64, 100),
            "the other pattern's history is untouched"
        );
    }

    #[test]
    fn backspace_deletes_the_previous_nibble_and_steps_back() {
        let mut app = app_with(4, 1);
        app.handle_key(Key::ch('9'));
        assert_eq!(app.cursor(), (0, 0, 1));
        app.handle_key(Key::new(KeyCode::Backspace));
        assert_eq!(app.cursor(), (0, 0, 0), "the cursor steps back");
        assert_eq!(app.cell_text(0, 0), "········", "the digit is gone");
        assert_eq!(slot_value(&app, 0, 0), None);

        // The erased nibble can be retyped immediately.
        app.handle_key(Key::ch('9'));
        assert_eq!(app.cursor(), (0, 0, 1));
        assert_eq!(app.cell_text(0, 0), "9·······");
    }

    #[test]
    fn backspace_only_removes_the_nibble_before_the_cursor() {
        let mut app = app_with(4, 1);
        app.project
            .composition
            .pattern_mut(PatternId(0))
            .unwrap()
            .set_value(0, 0, note(60, 100));
        for _ in 0..3 {
            app.handle_key(Key::new(KeyCode::Right));
        }
        assert_eq!(app.cursor(), (0, 0, 3));
        assert_eq!(app.cell_text(0, 0), "00903C64");

        app.handle_key(Key::new(KeyCode::Backspace));
        assert_eq!(app.cursor(), (0, 0, 2));
        assert_eq!(app.cell_text(0, 0), "00·03C64");
        assert_eq!(slot_value(&app, 0, 0), note(60, 100), "slot untouched");

        // Retyping restores the complete event.
        app.handle_key(Key::ch('9'));
        assert_eq!(app.cursor(), (0, 0, 3));
        assert_eq!(app.cell_text(0, 0), "00903C64");
    }

    #[test]
    fn backspace_clears_offset_nibbles_too() {
        let mut app = app_with(4, 1);
        app.apply(Action::ToggleOffsets);
        assert_eq!(app.cell_text(0, 0), "········+0000");
        for _ in 0..8 {
            app.apply(Action::MoveRight);
        }
        app.handle_key(Key::ch('8'));
        assert_eq!(app.cursor(), (0, 0, 9));
        app.handle_key(Key::new(KeyCode::Backspace));
        assert_eq!(app.cursor(), (0, 0, 8));
        assert_eq!(
            app.cell_text(0, 0),
            "········+·000",
            "the typed offset nibble is blanked again"
        );
    }

    #[test]
    fn backspace_block_moves_the_cursor_with_the_shifted_cells() {
        let mut app = app_with(8, 1);
        for row in 2..6 {
            app.project
                .composition
                .pattern_mut(PatternId(0))
                .unwrap()
                .set_value(row, 0, note(60 + row as u8, 100));
        }
        for _ in 0..3 {
            app.apply(Action::MoveDown);
        }
        assert_eq!(app.cursor().0, 3);

        app.apply(Action::BackspaceBlock);
        assert_eq!(app.cursor().0, 2, "the cursor rides the shifted cells");
        assert_eq!(slot_value(&app, 2, 0), note(63, 100));
        assert_eq!(slot_value(&app, 3, 0), note(64, 100));

        // A taller brush shifts the same number of rows (LPB = 4 here).
        let mut app = app_with(8, 1);
        for row in 2..8 {
            app.project
                .composition
                .pattern_mut(PatternId(0))
                .unwrap()
                .set_value(row, 0, note(60 + row as u8, 100));
        }
        for _ in 0..6 {
            app.apply(Action::MoveDown);
        }
        app.apply(Action::BrushTaller);
        app.apply(Action::BackspaceBlock);
        assert_eq!(app.cursor().0, 2);
        assert_eq!(slot_value(&app, 2, 0), note(66, 100));
        assert_eq!(slot_value(&app, 3, 0), note(67, 100));
    }

    #[test]
    fn backspace_at_the_first_nibble_keeps_block_behavior() {
        // An untouched cell keeps the structural row-shift Backspace...
        let mut app = app_with(4, 1);
        app.project
            .composition
            .pattern_mut(PatternId(0))
            .unwrap()
            .set_value(1, 0, note(60, 100));
        app.handle_key(Key::new(KeyCode::Backspace));
        assert_eq!(slot_value(&app, 0, 0), note(60, 100));

        // ...but a cell edited in this session swallows it instead of
        // shifting rows under the user.
        let mut app = app_with(4, 1);
        app.project
            .composition
            .pattern_mut(PatternId(0))
            .unwrap()
            .set_value(1, 0, note(60, 100));
        app.handle_key(Key::ch('9'));
        app.handle_key(Key::new(KeyCode::Backspace));
        assert_eq!(app.cursor(), (0, 0, 0));
        app.handle_key(Key::new(KeyCode::Backspace));
        assert!(slot_value(&app, 0, 0).is_none(), "no row shift");
        assert_eq!(slot_value(&app, 1, 0), note(60, 100));
    }

    #[test]
    fn note_entry_uses_global_settings() {
        let mut app = app_with(8, 1);
        app.handle_key(Key::ctrl(KeyCode::Char('r')));
        assert_eq!(app.mode(), Mode::Rec);
        app.handle_key(Key::ch('z'));
        assert_eq!(slot_value(&app, 0, 0), note(60, 100));
        assert_eq!(app.cursor().0, 1, "REC advances by the recording step");
    }

    #[test]
    fn rec_step_advances_by_the_configured_step_and_clamps() {
        let mut app = app_with(4, 1);
        app.handle_key(Key::ctrl(KeyCode::Char('r')));
        app.handle_key(Key::alt(KeyCode::Char('2')));
        app.handle_key(Key::ch('z'));
        assert_eq!(app.cursor().0, 2);
        assert_eq!(slot_value(&app, 0, 0), note(60, 100));
        app.handle_key(Key::ch('x'));
        assert_eq!(app.cursor().0, 3, "clamped at the final row");
        assert_eq!(slot_value(&app, 2, 0), note(62, 100));

        // Step 0 leaves the row unchanged and replaces the same cell.
        app.handle_key(Key::alt(KeyCode::Char('0')));
        app.handle_key(Key::ch('c'));
        assert_eq!(app.cursor().0, 3);
        assert_eq!(slot_value(&app, 3, 0), note(64, 100));
        app.handle_key(Key::ch('d'));
        assert_eq!(app.cursor().0, 3);
        assert_eq!(slot_value(&app, 3, 0), note(63, 100));
    }

    #[test]
    fn each_recorded_note_is_one_independent_undo_step() {
        let mut app = app_with(4, 1);
        app.handle_key(Key::ctrl(KeyCode::Char('r')));
        app.handle_key(Key::ch('z'));
        app.handle_key(Key::ch('x'));
        assert_eq!(slot_value(&app, 0, 0), note(60, 100));
        assert_eq!(slot_value(&app, 1, 0), note(62, 100));
        app.handle_key(Key::ctrl(KeyCode::Char('z')));
        assert_eq!(slot_value(&app, 1, 0), None);
        assert_eq!(slot_value(&app, 0, 0), note(60, 100));
        app.handle_key(Key::ctrl(KeyCode::Char('z')));
        assert_eq!(slot_value(&app, 0, 0), None);
        app.handle_key(Key::ctrl(KeyCode::Char('y')));
        assert_eq!(slot_value(&app, 0, 0), note(60, 100));
    }

    #[test]
    fn play_auditions_without_mutating_or_advancing() {
        let mut app = app_with(8, 1);
        let (midi, sent) = RecordingMidi::new();
        app.set_midi(Box::new(midi));

        assert_eq!(app.mode(), Mode::Edit);
        app.handle_key(Key::ctrl(KeyCode::Char('p')));
        assert_eq!(app.mode(), Mode::Play);
        app.handle_key(Key::ch('z'));
        assert_eq!(sent.borrow().as_slice(), &[vec![0x90, 60, 100]]);
        assert_eq!(app.cursor(), (0, 0, 0));
        assert!(slot_value(&app, 0, 0).is_none());
        assert!(!app.is_dirty(), "PLAY never mutates pattern data");
    }

    #[test]
    fn play_and_rec_use_the_selected_scale() {
        let mut app = app_with(4, 1);
        app.handle_key(Key::ctrl(KeyCode::Char('r')));
        app.handle_key(Key::ch('s'));
        assert_eq!(slot_value(&app, 0, 0), note(61, 100), "chromatic s = C#");

        let mut app = app_with(4, 1);
        app.project.composition.global_settings_mut().scale =
            mtrak_core::settings::lookup_builtin("major").unwrap();
        app.handle_key(Key::ctrl(KeyCode::Char('r')));
        app.handle_key(Key::ch('x'));
        assert_eq!(slot_value(&app, 0, 0), note(62, 100), "major degree 1 = D");
    }

    #[test]
    fn note_entry_defaults_come_from_earlier_module_zero_calls() {
        let mut app = app_with(8, 1);
        let pattern = app.project.composition.pattern_mut(PatternId(0)).unwrap();
        // A control change supplies only a channel.
        pattern.set_value(0, 0, Some(MacroCall::new(0x00, 0xB5, 7, 99)));
        // A non-MIDI macro call is ignored by the default scan.
        pattern.set_value(1, 0, Some(MacroCall::new(0x41, 0, 0, 0)));
        app.handle_key(Key::ctrl(KeyCode::Char('r')));
        app.apply(Action::MoveDown);
        app.apply(Action::MoveDown);
        app.handle_key(Key::ch('z'));
        assert_eq!(
            slot_value(&app, 2, 0),
            Some(MacroCall::new(0x00, 0x95, 60, 100)),
            "channel 5 is inherited; velocity defaults to 100"
        );
    }

    #[test]
    fn play_and_rec_navigate_cell_wide_and_keep_the_nibble() {
        let mut app = app_with(8, 3);
        app.apply(Action::MoveRight);
        app.apply(Action::MoveRight);
        assert_eq!(app.cursor(), (0, 0, 2));
        app.handle_key(Key::ctrl(KeyCode::Char('r')));
        assert_eq!(app.mode(), Mode::Rec);
        assert_eq!(app.cursor(), (0, 0, 2));

        app.handle_key(Key::new(KeyCode::Right));
        assert_eq!(app.cursor(), (0, 1, 2), "Right selects the next track");
        app.handle_key(Key::new(KeyCode::Tab));
        assert_eq!(app.cursor(), (0, 2, 2));
        app.handle_key(Key::shift(KeyCode::Tab));
        assert_eq!(app.cursor(), (0, 1, 2));
        app.handle_key(Key::new(KeyCode::Left));
        assert_eq!(app.cursor(), (0, 0, 2));

        app.handle_key(Key::ctrl(KeyCode::Char('e')));
        assert_eq!(app.mode(), Mode::Edit);
        assert_eq!(app.cursor(), (0, 0, 2), "the nibble was preserved");
        app.handle_key(Key::new(KeyCode::Right));
        assert_eq!(app.cursor(), (0, 0, 3), "EDIT moves by one nibble");
    }

    #[test]
    fn play_and_rec_disable_pattern_editing_except_undo_redo() {
        let mut app = app_with(8, 2);
        app.project
            .composition
            .pattern_mut(PatternId(0))
            .unwrap()
            .set_value(0, 0, note(60, 100));
        app.handle_key(Key::ctrl(KeyCode::Char('r')));
        let before = app.pattern().clone();
        let cursor = app.cursor();
        let brush = (app.brush_width(), app.brush_height());
        for action in [
            Action::TrackInsert,
            Action::TrackDelete,
            Action::BrushWider,
            Action::BrushTaller,
            Action::SelectRight,
            Action::SelectDown,
            Action::InsertBlock,
            Action::DeleteBlock,
            Action::BackspaceBlock,
            Action::Cut,
            Action::Copy,
            Action::Paste,
            Action::ToggleOffsets,
        ] {
            app.apply(action);
        }
        app.handle_key(Key::ch('9'));
        app.handle_key(Key::new(KeyCode::Backspace));
        assert_eq!(app.mode(), Mode::Rec);
        assert_eq!(app.pattern(), &before, "no editing action may mutate");
        assert_eq!(app.cursor(), cursor);
        assert_eq!((app.brush_width(), app.brush_height()), brush);
        assert!(app.selection().is_none());
        assert!(!app.offsets_visible());
    }

    #[test]
    fn undo_and_redo_work_in_play_and_rec() {
        for mode in [Mode::Play, Mode::Rec] {
            let mut app = app_with(4, 1);
            type_hex(&mut app, "00903C64");
            assert_eq!(slot_value(&app, 0, 0), note(60, 100));
            app.handle_key(Key::ctrl(KeyCode::Char('r')));
            app.set_mode(mode);
            app.handle_key(Key::ctrl(KeyCode::Char('z')));
            assert_eq!(slot_value(&app, 0, 0), None, "{mode:?}");
            app.handle_key(Key::ctrl(KeyCode::Char('y')));
            assert_eq!(slot_value(&app, 0, 0), note(60, 100), "{mode:?}");
        }
    }

    #[test]
    fn mode_switches_finalize_one_partial_edit_and_preserve_coordinates() {
        let mut app = app_with(8, 3);
        app.apply(Action::MoveDown);
        app.handle_key(Key::ch('9'));
        assert_eq!(app.cursor(), (1, 0, 1));
        app.handle_key(Key::ctrl(KeyCode::Char('p')));
        assert_eq!(app.mode(), Mode::Play);
        assert_eq!(app.cursor(), (1, 0, 1));
        assert_ne!(
            slot_value(&app, 1, 0),
            None,
            "the partial edit was finalized, not discarded"
        );
        app.handle_key(Key::ctrl(KeyCode::Char('e')));
        assert_eq!(app.cursor(), (1, 0, 1));

        // Switching without a partial edit must not mutate anything.
        let mut app = app_with(4, 1);
        app.handle_key(Key::ctrl(KeyCode::Char('r')));
        app.handle_key(Key::ctrl(KeyCode::Char('e')));
        assert_eq!(slot_value(&app, 0, 0), None);
    }

    #[test]
    fn live_recording_writes_the_playhead_offset_and_rebuilds_the_stream() {
        let mut app = app_with(8, 1);
        // An old event still pending later in the playhead row.
        {
            let slot = app
                .project
                .composition
                .pattern_mut(PatternId(0))
                .unwrap()
                .slot_mut(0, 0)
                .unwrap();
            slot.value = note(67, 100);
            slot.offset = 3;
        }
        let (midi, sent) = RecordingMidi::new();
        app.set_midi(Box::new(midi));

        app.start_playback();
        app.tick_playback(25_000);
        assert_eq!(app.play_tick, 1, "one tick into row 0");
        app.handle_key(Key::ctrl(KeyCode::Char('r')));
        assert_eq!(app.mode(), Mode::Rec);
        app.handle_key(Key::ch('z'));

        assert_eq!(app.play_tick, 1, "live recording preserves the tick");
        assert_eq!(
            app.project
                .composition
                .pattern(PatternId(0))
                .unwrap()
                .slot(0, 0)
                .unwrap()
                .offset,
            1,
            "the intra-row offset is captured"
        );
        assert_eq!(slot_value(&app, 0, 0), note(60, 100));
        assert_eq!(
            sent.borrow().as_slice(),
            &[vec![0x90, 60, 100]],
            "the audition is sent exactly once"
        );

        // Play past the replaced event's old offset; it must not sound.
        app.tick_playback(100_000);
        assert_eq!(
            sent.borrow().as_slice(),
            &[vec![0x90, 60, 100]],
            "the replaced pending event is gone"
        );
    }

    #[test]
    fn command_mode_pauses_and_resumes_playback() {
        let mut app = app_with(8, 1);
        app.start_playback();
        app.tick_playback(25_000);
        let tick = app.play_tick;
        let micros = app.play_micros;

        app.handle_key(Key::ch(':'));
        assert!(!app.is_playing(), "command mode pauses the transport");
        assert_eq!(app.mode(), Mode::Command);
        assert_eq!(app.play_tick, tick);
        assert_eq!(app.play_micros, micros);

        type_hex(&mut app, "bpm 140");
        app.handle_key(Key::new(KeyCode::Enter));
        assert!(app.is_playing(), "successful command resumes playback");
        assert_eq!(app.mode(), Mode::Edit);
        assert_eq!(app.play_tick, tick, "resume keeps the exact tick");
        assert_eq!(app.project().composition.bpm(), Bpm::from_int(140).unwrap());
    }

    #[test]
    fn command_resume_rebuilds_against_project_changes() {
        let mut app = app_with(8, 1);
        app.start_playback();
        app.tick_playback(25_000);
        let old_end = app.play_end_tick;
        app.handle_key(Key::ch(':'));
        assert!(!app.is_playing());
        type_hex(&mut app, "rows 2");
        app.handle_key(Key::new(KeyCode::Enter));
        assert!(app.is_playing());
        let row_len = mtrak_core::timing::row_ticks(24, 4).unwrap() as u64;
        assert_eq!(app.play_end_tick, 2 * row_len, "rows change is reflected");
        assert_ne!(app.play_end_tick, old_end);
        app.tick_playback(1_000_000);
        assert!(!app.is_playing(), "the rebuilt end stops playback");
    }

    #[test]
    fn command_cancellation_and_failure_preserve_the_pause() {
        // Cancellation resumes from the paused tick.
        let mut app = app_with(8, 1);
        app.start_playback();
        app.tick_playback(25_000);
        let tick = app.play_tick;
        app.handle_key(Key::ch(':'));
        assert!(!app.is_playing());
        app.handle_key(Key::new(KeyCode::Esc));
        assert!(app.is_playing());
        assert_eq!(app.play_tick, tick);

        // A failed command keeps command mode open and playback paused.
        let mut app = app_with(8, 1);
        app.start_playback();
        app.handle_key(Key::ch(':'));
        type_hex(&mut app, "not-a-command");
        app.handle_key(Key::new(KeyCode::Enter));
        assert_eq!(app.mode(), Mode::Command);
        assert!(app.command_failed());
        assert!(!app.is_playing());
        app.handle_key(Key::new(KeyCode::Esc));
        assert!(app.is_playing());

        // Command mode entered while stopped never starts playback.
        let mut app = app_with(8, 1);
        app.handle_key(Key::ch(':'));
        assert!(!app.is_playing());
        app.handle_key(Key::new(KeyCode::Esc));
        assert!(!app.is_playing());
    }

    #[test]
    fn esc_stops_playback_and_s_sets_the_start_row_in_every_mode() {
        let mut app = app_with(8, 1);
        app.start_playback();
        assert!(app.is_playing());
        app.handle_key(Key::new(KeyCode::Esc));
        assert!(!app.is_playing());

        for mode in [Mode::Play, Mode::Rec, Mode::Edit] {
            let mut app = app_with(8, 1);
            app.set_mode(mode);
            app.apply(Action::MoveDown);
            app.apply(Action::MoveDown);
            app.handle_key(Key::ch('S'));
            assert_eq!(app.start_row(), 2, "{mode:?}");
        }

        // With playback stopped, Esc keeps its selection-cancel behavior.
        let mut app = app_with(8, 1);
        app.apply(Action::SelectRight);
        assert!(app.selection().is_some());
        app.handle_key(Key::new(KeyCode::Esc));
        assert!(app.selection().is_none());
    }

    #[test]
    fn play_and_rec_lock_the_cursor_row_to_the_playhead_but_edit_does_not() {
        let mut app = app_with(8, 1);
        app.set_mode(Mode::Play);
        app.start_playback();
        assert_eq!(app.cursor().0, 0);
        app.tick_playback(125_000);
        assert_eq!(app.playhead, 1);
        assert_eq!(app.cursor().0, 1, "PLAY follows the playhead");

        app.handle_key(Key::ctrl(KeyCode::Char('r')));
        assert_eq!(app.cursor().0, 1);
        app.tick_playback(125_000);
        assert_eq!(app.playhead, 2);
        assert_eq!(app.cursor().0, 2, "REC follows the playhead");

        app.handle_key(Key::ctrl(KeyCode::Char('e')));
        app.tick_playback(125_000);
        assert_eq!(app.playhead, 3);
        assert_eq!(app.cursor().0, 2, "EDIT leaves the cursor alone");
        app.handle_key(Key::new(KeyCode::Esc));
        assert!(!app.is_playing(), "Esc stops the transport");
    }

    #[test]
    fn stopping_playback_leaves_the_cursor_at_the_stopping_row() {
        let mut app = app_with(8, 1);
        app.set_mode(Mode::Play);
        app.start_playback();
        app.tick_playback(2 * 125_000 + 1);
        assert_eq!(app.playhead, 2);
        app.handle_key(Key::new(KeyCode::Esc));
        assert!(!app.is_playing());
        assert_eq!(app.cursor().0, 2);
    }

    #[test]
    fn mode_switches_do_not_start_or_stop_playback_and_space_still_toggles() {
        let mut app = app_with(8, 1);
        app.set_mode(Mode::Play);
        app.start_playback();
        for mode in [Mode::Rec, Mode::Edit, Mode::Play] {
            app.set_mode(mode);
            assert!(app.is_playing(), "{mode:?} does not stop playback");
        }

        for mode in [Mode::Play, Mode::Rec, Mode::Edit] {
            let mut app = app_with(8, 1);
            app.set_mode(mode);
            app.handle_key(Key::ch(' '));
            assert!(app.is_playing(), "space starts in {mode:?}");
            app.handle_key(Key::ch(' '));
            assert!(!app.is_playing(), "space stops in {mode:?}");
        }
    }

    #[test]
    fn step_recording_always_writes_offset_zero() {
        let mut app = app_with(4, 1);
        {
            let slot = app
                .project
                .composition
                .pattern_mut(PatternId(0))
                .unwrap()
                .slot_mut(0, 0)
                .unwrap();
            slot.value = note(50, 10);
            slot.offset = 5;
        }
        app.handle_key(Key::ctrl(KeyCode::Char('r')));
        app.handle_key(Key::ch('z'));
        let slot = app
            .project
            .composition
            .pattern(PatternId(0))
            .unwrap()
            .slot(0, 0)
            .unwrap();
        assert_eq!(slot.offset, 0);
        assert_eq!(slot.value, note(60, 10));
    }

    #[test]
    fn command_pause_sends_all_notes_off() {
        let mut app = app_with(8, 1);
        let (midi, sent) = RecordingMidi::new();
        app.set_midi(Box::new(midi));
        app.start_playback();
        app.handle_key(Key::ch(':'));
        let messages = sent.borrow().clone();
        assert_eq!(messages.len(), 16);
        for (channel, message) in messages.iter().enumerate() {
            assert_eq!(message, &[0xB0 | channel as u8, 123, 0]);
        }
    }

    #[test]
    fn note_entry_inherits_channel_and_velocity_from_the_cell() {
        let cases = [
            // Existing note: channel and velocity are kept.
            (
                MacroCall::new(0x00, 0x95, 72, 42),
                MacroCall::new(0x00, 0x95, 60, 42),
            ),
            // Non-note channel event: channel is kept, velocity is defaulted.
            (
                MacroCall::new(0x00, 0xB3, 7, 99),
                MacroCall::new(0x00, 0x93, 60, 100),
            ),
            // Note-off velocities count too.
            (
                MacroCall::new(0x00, 0x89, 60, 64),
                MacroCall::new(0x00, 0x99, 60, 64),
            ),
        ];
        for (existing, expected) in cases {
            let mut app = app_with(8, 1);
            app.project
                .composition
                .pattern_mut(PatternId(0))
                .unwrap()
                .set_value(0, 0, Some(existing));
            app.handle_key(Key::ctrl(KeyCode::Char('r')));
            app.handle_key(Key::ch('z'));
            assert_eq!(
                slot_value(&app, 0, 0),
                Some(expected),
                "existing call {existing:?}"
            );
        }
    }

    #[test]
    fn note_entry_auditions_with_the_inherited_channel_and_velocity() {
        let mut app = app_with(4, 1);
        let (midi, sent) = RecordingMidi::new();
        app.set_midi(Box::new(midi));
        app.project
            .composition
            .pattern_mut(PatternId(0))
            .unwrap()
            .set_value(0, 0, Some(MacroCall::new(0x00, 0x95, 72, 42)));
        app.handle_key(Key::ctrl(KeyCode::Char('r')));
        app.handle_key(Key::ch('z'));
        assert_eq!(sent.borrow().as_slice(), &[vec![0x95, 60, 42]]);
    }

    #[test]
    fn audition_sends_through_the_selected_port() {
        let mut app = app_with(4, 1);
        let (midi, sent) = RecordingMidi::new();
        app.set_midi(Box::new(midi));
        app.handle_key(Key::ctrl(KeyCode::Char('r')));
        app.handle_key(Key::ch('z'));
        assert_eq!(sent.borrow().as_slice(), &[vec![0x90, 60, 100]]);
    }

    #[test]
    fn tilde_is_expanded_for_file_commands() {
        let app = app_with(4, 1);
        let Some(home) = crate::path::home_dir() else {
            return;
        };
        assert_eq!(
            app.resolve_path(Some("~/songs/live.mid".to_string()))
                .unwrap(),
            home.join("songs/live.mid")
        );
        assert_eq!(
            app.resolve_path(Some("/tmp/live.mid".to_string())).unwrap(),
            std::path::PathBuf::from("/tmp/live.mid")
        );
    }

    #[test]
    fn alt_period_sends_all_notes_off_on_every_channel() {
        let mut app = app_with(4, 1);
        let (midi, sent) = RecordingMidi::new();
        app.set_midi(Box::new(midi));

        app.handle_key(Key::alt(KeyCode::Char('.')));
        let messages = sent.borrow().clone();
        assert_eq!(messages.len(), 16);
        for (channel, message) in messages.iter().enumerate() {
            assert_eq!(message, &[0xB0 | channel as u8, 123, 0]);
        }

        // It is a panic button: it also works away from the pattern screen.
        sent.borrow_mut().clear();
        app.handle_key(Key::new(KeyCode::Function(4)));
        app.handle_key(Key::alt(KeyCode::Char('.')));
        assert_eq!(sent.borrow().len(), 16);
    }

    #[test]
    fn user_stop_releases_every_channel() {
        // A user-initiated stop can land mid-note, so it must not leave notes
        // hanging.
        let mut app = app_with(4, 1);
        let (midi, sent) = RecordingMidi::new();
        app.set_midi(Box::new(midi));

        app.start_playback();
        assert!(app.is_playing());
        app.stop_playback_and_release();
        assert!(!app.is_playing());

        let messages = sent.borrow().clone();
        assert_eq!(messages.len(), 16);
        for (channel, message) in messages.iter().enumerate() {
            assert_eq!(message, &[0xB0 | channel as u8, 123, 0]);
        }

        // Stopping an already stopped player sends nothing.
        sent.borrow_mut().clear();
        app.stop_playback_and_release();
        assert!(sent.borrow().is_empty());
    }

    #[test]
    fn playback_end_releases_when_nothing_else_plays() {
        // Reaching the end of the only playing pattern is a stop like any
        // other, so a trailing note-on without a note-off must not ring.
        let mut app = app_with(4, 1);
        let (midi, sent) = RecordingMidi::new();
        app.set_midi(Box::new(midi));

        app.start_playback();
        assert!(!app.other_patterns_playing());
        // 24 TPB / 4 LPB = 6 ticks per row, 4 rows = 24 ticks at 120 BPM.
        app.tick_playback(1_000_000);
        assert!(!app.is_playing());

        let messages = sent.borrow().clone();
        assert_eq!(messages.len(), 16);
        for (channel, message) in messages.iter().enumerate() {
            assert_eq!(message, &[0xB0 | channel as u8, 123, 0]);
        }
    }

    #[test]
    fn a_macro_child_keeps_playing_past_the_parents_last_row() {
        // A macro can trigger the playback of any pattern, and the child keeps
        // playing after the parent that started it ends. Playback must cover the
        // child instead of stopping at the parent's last row, and it must not
        // silence everything while the child is still sounding.
        let mut app = app_with(2, 1);
        let child = app.project.composition.create_pattern(4).unwrap();
        {
            let pattern = app.project.composition.pattern_mut(child).unwrap();
            pattern.resize_rows(4).unwrap();
            pattern.set_value(0, 0, note(60, 100));
            pattern.set_value(3, 0, note(64, 100));
        }
        app.project
            .composition
            .pattern_mut(PatternId(0))
            .unwrap()
            .set_value(
                0,
                0,
                Some(MacroCall::new(
                    mtrak_core::macros::BUILTIN_TRIGGER,
                    child.value(),
                    0,
                    0,
                )),
            );

        let (midi, sent) = RecordingMidi::new();
        app.set_midi(Box::new(midi));

        // 24 TPB / 4 LPB = 6 ticks per row: the parent is 2 rows (12 ticks), the
        // child 4 rows (24 ticks). At 120 BPM a tick is ~20833 µs.
        app.start_playback();
        app.tick_playback(250_000);
        assert!(app.is_playing(), "the child is still sounding");
        assert!(app.other_patterns_playing());
        assert!(
            sent.borrow().iter().all(|message| message[1] != 123),
            "the child must not be silenced when the parent ends"
        );

        app.tick_playback(250_000);
        assert!(!app.is_playing(), "stops once the child is done");
        assert!(!app.other_patterns_playing());
        assert!(
            sent.borrow().iter().any(|message| message[1] == 123),
            "everything is released when the last pattern ends"
        );
    }

    #[test]
    fn enter_on_an_empty_cell_does_nothing() {
        let mut app = app_with(4, 2);
        app.handle_key(Key::new(KeyCode::Enter));
        assert_eq!(app.mode(), Mode::Edit);
    }

    #[test]
    fn copy_paste_includes_offsets_when_visible() {
        let mut app = app_with(4, 2);
        app.project
            .composition
            .pattern_mut(PatternId(0))
            .unwrap()
            .set_value(0, 0, note(60, 100));
        app.project
            .composition
            .pattern_mut(PatternId(0))
            .unwrap()
            .slot_mut(0, 0)
            .unwrap()
            .offset = 3;
        app.apply(Action::ToggleOffsets);
        app.apply(Action::TopLeft);
        for _ in 0..3 {
            app.apply(Action::BrushWider); // Full width includes offsets
        }
        app.apply(Action::Copy);
        app.row = 2;
        app.track = 0;
        app.nibble = 0;
        app.apply(Action::Paste);
        assert_eq!(slot_value(&app, 2, 0), note(60, 100));
        assert_eq!(app.pattern().slot(2, 0).unwrap().offset, 3);
    }

    #[test]
    fn chooser_module_copy_paste_is_type_specific() {
        let mut app = app_with(4, 2);
        app.handle_key(Key::new(KeyCode::Function(4)));
        app.select_module(0x40);
        app.handle_key(Key::ch('X'));
        app.apply(Action::OpenChooser);
        app.chooser.as_mut().unwrap().cursor = 0x40;
        app.handle_key(Key::ctrl(KeyCode::Char('c')));
        app.chooser.as_mut().unwrap().cursor = 0x41;
        app.handle_key(Key::ctrl(KeyCode::Char('v')));
        app.handle_key(Key::new(KeyCode::Esc));
        assert!(app.module_source(0x41).unwrap().contains('X'));
        // A pattern clipboard cannot be pasted into a module cell.
        app.apply(Action::OpenChooser);
        app.chooser.as_mut().unwrap().cursor = 0x42;
        app.chooser_clipboard = Some(ChooserClipboard::Pattern(
            app.project()
                .composition
                .pattern(PatternId(0))
                .unwrap()
                .clone(),
        ));
        app.handle_key(Key::ctrl(KeyCode::Char('v')));
        assert!(app.module_source(0x42).is_none());
        app.handle_key(Key::new(KeyCode::Esc));
    }

    #[test]
    fn per_module_undo_histories_are_isolated() {
        let mut app = app_with(4, 2);
        app.handle_key(Key::new(KeyCode::Function(4)));
        app.select_module(0x40);
        app.handle_key(Key::ch('A'));
        app.select_module(0x41);
        app.handle_key(Key::ch('B'));
        app.select_module(0x40);
        app.handle_key(Key::ctrl(KeyCode::Char('z')));
        assert!(!app.module_source(0x40).unwrap().contains('A'));
        assert!(app.module_source(0x41).unwrap().contains('B'));
    }

    #[test]
    fn pattern_content_history_is_discarded_on_replacement() {
        let mut app = app_with(4, 2);
        type_hex(&mut app, "00903C64");
        app.project
            .composition
            .pattern_mut(PatternId(0))
            .unwrap()
            .set_value(0, 0, note(60, 100));
        app.apply(Action::OpenChooser);
        app.chooser.as_mut().unwrap().cursor = 0;
        app.handle_key(Key::ctrl(KeyCode::Char('c')));
        app.chooser.as_mut().unwrap().cursor = 0x10;
        app.handle_key(Key::ctrl(KeyCode::Char('v')));
        app.handle_key(Key::new(KeyCode::Esc));
        assert!(app.pattern_exists(0x10));
    }

    // --- Selection and brush fixes -----------------------------------------

    fn bounds(app: &App) -> Rect {
        app.selection_bounds().expect("a selection is active")
    }

    fn set_offset(app: &mut App, row: usize, track: usize, offset: u32) {
        app.project
            .composition
            .pattern_mut(PatternId(0))
            .unwrap()
            .slot_mut(row, track)
            .unwrap()
            .offset = offset;
    }

    #[test]
    fn brush_width_presets_track_offset_visibility() {
        let mut app = app_with(4, 2);
        assert_eq!(app.brush_width(), BrushWidth::One);
        app.apply(Action::BrushWider);
        assert_eq!(app.brush_width(), BrushWidth::Two);
        app.apply(Action::BrushWider);
        assert_eq!(app.brush_width(), BrushWidth::Eight);
        app.apply(Action::BrushWider);
        assert_eq!(
            app.brush_width(),
            BrushWidth::Full,
            "ten is skipped when offsets are hidden"
        );

        let mut app = app_with(4, 2);
        app.apply(Action::ToggleOffsets);
        app.brush_width = BrushWidth::Eight;
        app.apply(Action::BrushWider);
        assert_eq!(app.brush_width(), BrushWidth::Twelve);
        app.apply(Action::BrushWider);
        assert_eq!(app.brush_width(), BrushWidth::Full);
        app.apply(Action::BrushNarrower);
        assert_eq!(app.brush_width(), BrushWidth::Twelve);
        app.apply(Action::ToggleOffsets);
        assert_eq!(
            app.brush_width(),
            BrushWidth::Eight,
            "hiding offsets converts twelve to eight"
        );
    }

    #[test]
    fn brush_aligns_to_the_cursor_cell_and_full_height() {
        let mut app = app_with(4, 2);
        app.track = 1;
        app.nibble = 0;
        app.apply(Action::BrushWider);
        app.apply(Action::BrushWider);
        assert_eq!(app.brush_width(), BrushWidth::Eight);
        assert_eq!(
            app.brush_rect(),
            Rect {
                top: 0,
                bottom: 0,
                left: 8,
                right: 15
            }
        );
        assert_eq!(app.cursor(), (0, 1, 0), "the logical cursor is unchanged");

        app.apply(Action::BrushTaller);
        app.apply(Action::BrushTaller);
        app.row = 3;
        let brush = app.brush_rect();
        assert_eq!((brush.top, brush.bottom), (0, 3));
        assert_eq!(app.cursor().0, 3, "the cursor stays at the requested row");
    }

    #[test]
    fn brush_width_expands_to_the_cursor_byte_cell_then_row() {
        let mut app = app_with(8, 2);
        app.nibble = 3;
        app.apply(Action::BrushWider);
        assert_eq!(app.brush_width(), BrushWidth::Two);
        assert_eq!(
            app.brush_rect(),
            Rect {
                top: 0,
                bottom: 0,
                left: 2,
                right: 3
            },
            "the byte containing nibble 3"
        );

        app.apply(Action::BrushWider);
        assert_eq!(app.brush_width(), BrushWidth::Eight);
        assert_eq!(
            app.brush_rect(),
            Rect {
                top: 0,
                bottom: 0,
                left: 0,
                right: 7
            },
            "the cell containing nibble 3"
        );

        app.apply(Action::BrushWider);
        assert_eq!(app.brush_width(), BrushWidth::Full);
        assert_eq!(app.brush_rect().left, 0);
        assert_eq!(app.brush_rect().right, 15, "the whole row");

        app.apply(Action::BrushNarrower);
        assert_eq!(app.brush_width(), BrushWidth::Eight);
        app.apply(Action::BrushNarrower);
        assert_eq!(app.brush_width(), BrushWidth::Two);
        assert_eq!((app.brush_rect().left, app.brush_rect().right), (2, 3));
        app.apply(Action::BrushNarrower);
        assert_eq!(app.brush_width(), BrushWidth::One);
        assert_eq!((app.brush_rect().left, app.brush_rect().right), (3, 3));
    }

    #[test]
    fn brush_width_skips_the_event_only_stage_when_offsets_are_visible() {
        let mut app = app_with(8, 2);
        app.apply(Action::ToggleOffsets);
        app.nibble = 3;
        app.apply(Action::BrushWider);
        assert_eq!(app.brush_width(), BrushWidth::Two);
        assert_eq!((app.brush_rect().left, app.brush_rect().right), (2, 3));
        app.apply(Action::BrushWider);
        assert_eq!(app.brush_width(), BrushWidth::Twelve);
        assert_eq!(
            (app.brush_rect().left, app.brush_rect().right),
            (0, 11),
            "the whole cell including its offset"
        );
        app.apply(Action::BrushWider);
        assert_eq!(app.brush_width(), BrushWidth::Full);
        assert_eq!(
            (app.brush_rect().left, app.brush_rect().right),
            (0, 23),
            "the whole row"
        );
    }

    #[test]
    fn brush_height_expands_to_the_aligned_lpb_block_then_the_pattern() {
        let mut app = app_with(8, 1);
        app.row = 5;
        app.apply(Action::BrushTaller);
        assert_eq!(app.brush_height(), BrushHeight::Lpb);
        assert_eq!(
            (app.brush_rect().top, app.brush_rect().bottom),
            (4, 7),
            "the LPB block starting at row 4"
        );
        assert_eq!(app.cursor().0, 5, "the cursor is unchanged");

        app.apply(Action::BrushTaller);
        assert_eq!(app.brush_height(), BrushHeight::Full);
        assert_eq!(
            (app.brush_rect().top, app.brush_rect().bottom),
            (0, 7),
            "the whole pattern height"
        );

        app.apply(Action::BrushShorter);
        assert_eq!(app.brush_height(), BrushHeight::Lpb);
        app.apply(Action::BrushShorter);
        assert_eq!(app.brush_height(), BrushHeight::One);
        assert_eq!((app.brush_rect().top, app.brush_rect().bottom), (5, 5));
    }

    #[test]
    fn edit_cursor_moves_in_brush_sized_steps() {
        let mut app = app_with(16, 2);
        app.apply(Action::BrushWider);
        assert_eq!(app.brush_width(), BrushWidth::Two);
        app.apply(Action::MoveRight);
        assert_eq!(app.cursor(), (0, 0, 2));
        app.apply(Action::MoveRight);
        assert_eq!(app.cursor(), (0, 0, 4));
        app.apply(Action::MoveRight);
        assert_eq!(app.cursor(), (0, 0, 6));
        app.apply(Action::MoveRight);
        assert_eq!(app.cursor(), (0, 1, 0), "the byte step crosses tracks");
        app.apply(Action::MoveLeft);
        assert_eq!(app.cursor(), (0, 0, 6));

        app.apply(Action::BrushWider);
        assert_eq!(app.brush_width(), BrushWidth::Eight);
        app.nibble = 0;
        app.track = 0;
        app.apply(Action::MoveRight);
        assert_eq!(app.cursor(), (0, 1, 0), "the cell step crosses tracks");

        app.apply(Action::BrushTaller);
        assert_eq!(app.brush_height(), BrushHeight::Lpb);
        app.row = 0;
        app.apply(Action::MoveDown);
        assert_eq!(app.cursor().0, 4, "the LPB step is four rows");
        app.apply(Action::MoveDown);
        assert_eq!(app.cursor().0, 8);
        app.apply(Action::MoveUp);
        assert_eq!(app.cursor().0, 4);
    }

    #[test]
    fn documented_horizontal_selection_examples() {
        let rect = |left: usize, right: usize| Rect {
            top: 0,
            bottom: 0,
            left,
            right,
        };
        // First nibble of AA (column 0): bytes grow by two, then whole cells.
        let mut app = app_with(4, 2);
        app.apply(Action::SelectRight);
        assert_eq!(bounds(&app), rect(0, 1));
        app.apply(Action::SelectRight);
        assert_eq!(bounds(&app), rect(0, 3));
        app.apply(Action::SelectRight);
        assert_eq!(bounds(&app), rect(0, 5));
        app.apply(Action::SelectRight);
        assert_eq!(bounds(&app), rect(0, 7));
        app.apply(Action::SelectRight);
        assert_eq!(bounds(&app), rect(0, 15), "the next whole cell");

        // First nibble of BB (column 2).
        let mut app = app_with(4, 2);
        app.nibble = 2;
        app.apply(Action::SelectRight);
        assert_eq!(bounds(&app), rect(2, 3));
        app.apply(Action::SelectRight);
        assert_eq!(bounds(&app), rect(2, 5));
        app.apply(Action::SelectRight);
        assert_eq!(bounds(&app), rect(2, 7));
        app.apply(Action::SelectRight);
        assert_eq!(bounds(&app), rect(0, 15));

        // Second nibble of BB (column 3).
        let mut app = app_with(4, 2);
        app.nibble = 3;
        app.apply(Action::SelectRight);
        assert_eq!(bounds(&app), rect(2, 5));
        app.apply(Action::SelectRight);
        assert_eq!(bounds(&app), rect(2, 7));
        app.apply(Action::SelectRight);
        assert_eq!(bounds(&app), rect(0, 15));
    }

    #[test]
    fn negative_selection_grows_left_and_reverses_through_the_anchor() {
        let mut app = app_with(4, 2);
        app.nibble = 3;
        app.apply(Action::SelectLeft);
        assert_eq!(
            bounds(&app),
            Rect {
                top: 0,
                bottom: 0,
                left: 2,
                right: 3
            }
        );
        app.apply(Action::SelectLeft);
        assert_eq!(
            bounds(&app),
            Rect {
                top: 0,
                bottom: 0,
                left: 0,
                right: 3
            }
        );
        // Reversing shrinks toward the anchor before growing the other way.
        app.apply(Action::SelectRight);
        assert_eq!(
            bounds(&app),
            Rect {
                top: 0,
                bottom: 0,
                left: 2,
                right: 3
            }
        );
        app.apply(Action::SelectRight);
        assert_eq!(
            bounds(&app),
            Rect {
                top: 0,
                bottom: 0,
                left: 2,
                right: 5
            }
        );
    }

    #[test]
    fn vertical_selection_growth_uses_the_brush_height() {
        let mut app = app_with(8, 2);
        app.apply(Action::SelectDown);
        assert_eq!(
            bounds(&app),
            Rect {
                top: 0,
                bottom: 0,
                left: 0,
                right: 1
            }
        );
        app.apply(Action::SelectDown);
        assert_eq!(bounds(&app).bottom, 1);

        let mut app = app_with(8, 2);
        app.apply(Action::BrushTaller); // LPB = 4
        app.apply(Action::SelectDown);
        assert_eq!((bounds(&app).top, bounds(&app).bottom), (0, 3));
        app.apply(Action::SelectDown);
        assert_eq!(bounds(&app).bottom, 7);
    }

    #[test]
    fn full_width_selection_stays_full_width_when_growing_up() {
        let mut app = app_with(16, 5);
        app.track = 4;
        app.nibble = 5;
        app.row = 11;
        app.apply(Action::BrushWider);
        app.apply(Action::BrushWider);
        app.apply(Action::BrushWider);
        assert_eq!(app.brush_width(), BrushWidth::Full);

        for expected_top in (0..=11).rev() {
            app.apply(Action::SelectUp);
            assert_eq!(bounds(&app).top, expected_top);
            assert_eq!(
                (bounds(&app).left, bounds(&app).right),
                (0, 39),
                "full-width selection at row {expected_top}"
            );
        }
    }

    #[test]
    fn vertical_selection_aligns_to_the_brush_block() {
        let mut app = app_with(12, 2);
        app.row = 5;
        app.apply(Action::BrushTaller); // LPB = 4
        app.apply(Action::SelectDown);
        assert_eq!((bounds(&app).top, bounds(&app).bottom), (4, 7));
        assert_eq!(
            app.cursor().0,
            7,
            "the head follows the aligned bottom edge"
        );

        let mut app = app_with(12, 2);
        app.row = 5;
        app.apply(Action::BrushTaller);
        app.apply(Action::SelectUp);
        assert_eq!((bounds(&app).top, bounds(&app).bottom), (4, 7));
        assert_eq!(app.cursor().0, 4, "the head follows the aligned top edge");

        let mut app = app_with(12, 2);
        app.row = 5;
        app.apply(Action::BrushTaller);
        app.apply(Action::SelectRight);
        assert_eq!((bounds(&app).top, bounds(&app).bottom), (4, 7));
        assert_eq!(
            app.cursor().0,
            5,
            "horizontal selection keeps the logical row"
        );
    }

    #[test]
    fn vertical_selection_reversal_preserves_the_brush_height() {
        // Brush height 4 (LPB), anchor row 8 in a 20-row pattern.
        let mut app = app_with(20, 2);
        app.row = 8;
        app.apply(Action::BrushTaller);
        app.apply(Action::SelectDown);
        assert_eq!((bounds(&app).top, bounds(&app).bottom), (8, 11));
        app.apply(Action::SelectDown);
        assert_eq!((bounds(&app).top, bounds(&app).bottom), (8, 15));
        app.apply(Action::SelectDown);
        assert_eq!((bounds(&app).top, bounds(&app).bottom), (8, 19));
        // Reversing shrinks back to the anchor block, not below it, then
        // grows on the other side by the same brush height.
        app.apply(Action::SelectUp);
        assert_eq!((bounds(&app).top, bounds(&app).bottom), (8, 15));
        app.apply(Action::SelectUp);
        assert_eq!((bounds(&app).top, bounds(&app).bottom), (8, 11));
        app.apply(Action::SelectUp);
        assert_eq!((bounds(&app).top, bounds(&app).bottom), (4, 11));
        app.apply(Action::SelectUp);
        assert_eq!((bounds(&app).top, bounds(&app).bottom), (0, 11));
    }

    #[test]
    fn vertical_selection_up_and_down_reversal_are_symmetric() {
        let mut up = app_with(16, 2);
        up.row = 4;
        up.apply(Action::BrushTaller);
        up.apply(Action::SelectUp);
        up.apply(Action::SelectUp);
        up.apply(Action::SelectDown);
        assert_eq!((bounds(&up).top, bounds(&up).bottom), (4, 7));
        up.apply(Action::SelectDown);
        assert_eq!((bounds(&up).top, bounds(&up).bottom), (4, 11));
        up.apply(Action::SelectDown);
        assert_eq!((bounds(&up).top, bounds(&up).bottom), (4, 15));
    }

    #[test]
    fn horizontal_selection_reversal_restores_the_anchor_byte() {
        // 2-nibble brush, anchor column 2 (first byte of the anchor cell).
        let mut app = app_with(4, 2);
        app.nibble = 2;
        app.apply(Action::BrushWider);
        app.apply(Action::SelectRight);
        app.apply(Action::SelectRight);
        app.apply(Action::SelectRight);
        assert_eq!(
            bounds(&app),
            Rect {
                top: 0,
                bottom: 0,
                left: 2,
                right: 7
            }
        );
        app.apply(Action::SelectRight);
        assert_eq!(
            bounds(&app),
            Rect {
                top: 0,
                bottom: 0,
                left: 0,
                right: 15
            }
        );
        // Reversing walks the far edge back and restores the near edge instead
        // of leaking into the bytes left of the anchor.
        app.apply(Action::SelectLeft);
        assert_eq!(
            bounds(&app),
            Rect {
                top: 0,
                bottom: 0,
                left: 2,
                right: 7
            }
        );
        app.apply(Action::SelectLeft);
        assert_eq!(
            bounds(&app),
            Rect {
                top: 0,
                bottom: 0,
                left: 2,
                right: 5
            }
        );
        app.apply(Action::SelectLeft);
        assert_eq!(
            bounds(&app),
            Rect {
                top: 0,
                bottom: 0,
                left: 2,
                right: 3
            }
        );
        app.apply(Action::SelectLeft);
        assert_eq!(
            bounds(&app),
            Rect {
                top: 0,
                bottom: 0,
                left: 0,
                right: 3
            }
        );
    }

    #[test]
    fn horizontal_selection_reversal_restores_the_anchor_cell_growing_left() {
        let mut app = app_with(4, 4);
        app.track = 1;
        app.nibble = 2;
        app.apply(Action::BrushWider);
        app.apply(Action::SelectLeft);
        app.apply(Action::SelectLeft);
        app.apply(Action::SelectLeft);
        assert_eq!(
            bounds(&app),
            Rect {
                top: 0,
                bottom: 0,
                left: 0,
                right: 15
            }
        );
        app.apply(Action::SelectRight);
        assert_eq!(
            bounds(&app),
            Rect {
                top: 0,
                bottom: 0,
                left: 8,
                right: 11
            }
        );
        app.apply(Action::SelectRight);
        assert_eq!(
            bounds(&app),
            Rect {
                top: 0,
                bottom: 0,
                left: 10,
                right: 11
            }
        );
        app.apply(Action::SelectRight);
        assert_eq!(
            bounds(&app),
            Rect {
                top: 0,
                bottom: 0,
                left: 10,
                right: 13
            }
        );
    }

    #[test]
    fn two_nibble_selection_on_a_second_nibble_covers_one_byte() {
        let mut app = app_with(4, 2);
        app.nibble = 3;
        app.apply(Action::BrushWider);
        app.apply(Action::SelectRight);
        assert_eq!(
            bounds(&app),
            Rect {
                top: 0,
                bottom: 0,
                left: 2,
                right: 3
            }
        );
        app.apply(Action::SelectRight);
        assert_eq!(
            bounds(&app),
            Rect {
                top: 0,
                bottom: 0,
                left: 2,
                right: 5
            }
        );
        app.apply(Action::SelectLeft);
        assert_eq!(
            bounds(&app),
            Rect {
                top: 0,
                bottom: 0,
                left: 2,
                right: 3
            }
        );
    }

    #[test]
    fn shifted_page_and_boundary_navigation_keep_selection_active() {
        let mut app = app_with(16, 2);
        app.row = 8;
        app.apply(Action::SelectPageUp);
        assert!(app.selection().is_some());
        assert_eq!((bounds(&app).top, bounds(&app).bottom), (4, 8));
        assert_eq!(app.cursor().0, 4);

        app.apply(Action::SelectPageDown);
        assert!(app.selection().is_some());
        assert!(app.cursor().0 > 4);

        let mut app = app_with(32, 2);
        app.row = 8;
        app.apply(Action::SelectPageDown);
        assert_eq!(app.cursor().0, 12);
        app.apply(Action::SelectPageDown);
        assert_eq!(app.cursor().0, 16);
        app.apply(Action::SelectPageDown);
        assert_eq!(app.cursor().0, 20);

        let mut app = app_with(16, 2);
        app.row = 8;
        app.apply(Action::SelectHome);
        assert!(app.selection().is_some());
        assert_eq!(bounds(&app).top, 0);
        assert_eq!(app.cursor().0, 0);

        app.apply(Action::SelectEnd);
        assert!(app.selection().is_some());
        assert_eq!(bounds(&app).bottom, 15);
        assert_eq!(app.cursor().0, 15);
    }

    #[test]
    fn unmodified_navigation_clears_the_selection() {
        let actions = [
            Action::MoveLeft,
            Action::MoveRight,
            Action::MoveUp,
            Action::MoveDown,
            Action::PageUp,
            Action::PageDown,
            Action::Home,
            Action::End,
            Action::TopLeft,
            Action::BottomRight,
            Action::NextTrack,
            Action::PrevTrack,
        ];
        for action in actions {
            let mut app = app_with(8, 3);
            app.row = 3;
            app.track = 1;
            app.apply(Action::SelectDown);
            assert!(app.selection().is_some(), "selection starts for {action:?}");
            app.apply(action);
            assert!(app.selection().is_none(), "{action:?} clears the selection");
        }
    }

    #[test]
    fn brush_resize_clears_the_selection() {
        for action in [
            Action::BrushWider,
            Action::BrushNarrower,
            Action::BrushTaller,
            Action::BrushShorter,
        ] {
            let mut app = app_with(8, 3);
            app.apply(Action::SelectDown);
            app.apply(action);
            assert!(app.selection().is_none(), "{action:?} clears the selection");
        }
    }

    #[test]
    fn copy_rounds_the_brush_outward_to_bytes() {
        let mut app = app_with(4, 2);
        app.project
            .composition
            .pattern_mut(PatternId(0))
            .unwrap()
            .set_value(0, 0, note(60, 100));
        // A one-nibble brush on the first nibble of the data byte acts on the
        // whole `3C` byte.
        app.nibble = 2;
        assert_eq!(
            app.operation_rect(),
            Rect {
                top: 0,
                bottom: 0,
                left: 2,
                right: 3
            }
        );
        app.apply(Action::Copy);
        assert_eq!(app.clipboard.width(), 2);
        // A one-nibble brush on the last nibble of a cell still rounds to the
        // containing byte rather than the next cell.
        app.nibble = 5;
        assert_eq!(
            app.operation_rect(),
            Rect {
                top: 0,
                bottom: 0,
                left: 4,
                right: 5
            }
        );
    }

    #[test]
    fn partial_clear_zeroes_only_the_selected_data_byte() {
        let mut app = app_with(4, 2);
        app.project
            .composition
            .pattern_mut(PatternId(0))
            .unwrap()
            .set_value(0, 0, note(60, 100));
        app.nibble = 2;
        app.apply(Action::ClearBlock);
        assert_eq!(
            slot_value(&app, 0, 0),
            Some(MacroCall::new(0x00, 0x00, 60, 100))
        );
        // Undo restores the original event.
        app.apply(Action::Undo);
        assert_eq!(slot_value(&app, 0, 0), note(60, 100));
    }

    #[test]
    fn blank_clipboard_positions_paste_as_zeroes() {
        let mut app = app_with(4, 2);
        app.project
            .composition
            .pattern_mut(PatternId(0))
            .unwrap()
            .set_value(2, 0, note(60, 100));
        // Copy an empty cell with an eight-nibble brush.
        app.apply(Action::BrushWider);
        app.apply(Action::BrushWider);
        app.apply(Action::Copy);
        app.row = 2;
        app.apply(Action::Paste);
        assert_eq!(
            slot_value(&app, 2, 0),
            Some(MacroCall::new(0x00, 0x00, 0x00, 0x00)),
            "in-rectangle blanks paste as explicit zeroes"
        );
    }

    #[test]
    fn clipboard_maps_offsets_across_visibility() {
        // Copy with offsets hidden, paste with offsets visible: event bytes map
        // to event columns and do not spill into the offset column.
        let mut app = app_with(4, 2);
        app.project
            .composition
            .pattern_mut(PatternId(0))
            .unwrap()
            .set_value(0, 0, note(60, 100));
        app.apply(Action::BrushWider);
        app.apply(Action::BrushWider);
        app.apply(Action::Copy);
        app.apply(Action::ToggleOffsets);
        app.row = 2;
        app.nibble = 0;
        app.apply(Action::Paste);
        assert_eq!(slot_value(&app, 2, 0), note(60, 100));
        assert_eq!(app.pattern().slot(2, 0).unwrap().offset, 0);

        // Copy with offsets visible, paste with offsets hidden: offset nibbles
        // are clipped rather than spilling into the next event.
        let mut app = app_with(4, 2);
        app.project
            .composition
            .pattern_mut(PatternId(0))
            .unwrap()
            .set_value(0, 0, note(60, 100));
        set_offset(&mut app, 0, 0, 3);
        app.apply(Action::ToggleOffsets);
        app.brush_width = BrushWidth::Twelve;
        app.apply(Action::Copy);
        app.apply(Action::ToggleOffsets);
        app.row = 2;
        app.nibble = 0;
        app.apply(Action::Paste);
        assert_eq!(slot_value(&app, 2, 0), note(60, 100));
        assert_eq!(app.pattern().slot(2, 0).unwrap().offset, 0);
    }

    #[test]
    fn paste_with_selection_uses_top_left_and_clips() {
        let mut app = app_with(4, 2);
        app.project
            .composition
            .pattern_mut(PatternId(0))
            .unwrap()
            .set_value(0, 0, note(60, 100));
        app.apply(Action::BrushWider);
        app.apply(Action::BrushWider);
        app.apply(Action::Copy);
        app.brush_width = BrushWidth::One;
        // A one-byte selection at row 2 clips the eight-nibble clipboard to the
        // first byte only.
        app.row = 2;
        app.apply(Action::SelectRight);
        app.apply(Action::Paste);
        assert_eq!(
            slot_value(&app, 2, 0),
            Some(MacroCall::new(0x00, 0x00, 0x00, 0x00))
        );
        assert!(app.selection().is_none(), "paste clears the selection");
        assert_eq!(slot_value(&app, 0, 0), note(60, 100), "source unchanged");
    }

    #[test]
    fn copy_preserves_and_cut_clears_the_selection() {
        let mut app = app_with(4, 2);
        app.project
            .composition
            .pattern_mut(PatternId(0))
            .unwrap()
            .set_value(0, 0, note(60, 100));
        app.apply(Action::SelectRight);
        app.apply(Action::Copy);
        assert!(app.selection().is_some(), "copy preserves the selection");
        app.apply(Action::Cut);
        assert!(app.selection().is_none(), "cut clears the selection");
    }

    #[test]
    fn row_shifts_expand_the_selection_to_whole_cells() {
        let mut app = app_with(4, 2);
        app.project
            .composition
            .pattern_mut(PatternId(0))
            .unwrap()
            .set_value(0, 0, note(60, 100));
        app.project
            .composition
            .pattern_mut(PatternId(0))
            .unwrap()
            .set_value(0, 1, note(62, 100));
        // A one-byte selection at the first track still shifts the whole cell.
        app.apply(Action::SelectRight);
        app.apply(Action::InsertBlock);
        assert_eq!(slot_value(&app, 1, 0), note(60, 100));
        assert_eq!(slot_value(&app, 0, 1), note(62, 100), "track 1 unmoved");
        let expanded = bounds(&app);
        assert_eq!(
            (expanded.left, expanded.right),
            (0, 7),
            "the visible selection expands to the whole cell"
        );
        assert!(
            app.selection().is_some(),
            "the expanded selection stays active"
        );
    }

    #[test]
    fn initial_selection_matches_the_brush_size() {
        let mut app = app_with(4, 2);
        app.apply(Action::SelectRight);
        assert_eq!(bounds(&app).right, 1, "one nibble rounds to one byte");

        let mut app = app_with(4, 2);
        app.apply(Action::BrushWider);
        app.apply(Action::SelectRight);
        assert_eq!(bounds(&app).right, 1, "two nibbles is one byte");

        let mut app = app_with(4, 2);
        app.apply(Action::BrushWider);
        app.apply(Action::BrushWider);
        app.apply(Action::SelectRight);
        assert_eq!(bounds(&app).right, 7, "eight nibbles is one cell");

        let mut app = app_with(4, 2);
        app.apply(Action::ToggleOffsets);
        app.brush_width = BrushWidth::Twelve;
        app.apply(Action::SelectRight);
        assert_eq!(bounds(&app).right, 11, "twelve nibbles includes the offset");

        let mut app = app_with(8, 2);
        app.apply(Action::SelectDown);
        assert_eq!((bounds(&app).top, bounds(&app).bottom), (0, 0));
        app.apply(Action::BrushTaller);
        app.apply(Action::SelectDown);
        assert_eq!((bounds(&app).top, bounds(&app).bottom), (0, 3), "LPB rows");
    }

    #[test]
    fn cursor_brush_and_selection_are_distinct() {
        let mut app = app_with(4, 2);
        app.track = 1;
        app.nibble = 2;
        app.apply(Action::BrushWider);
        app.apply(Action::BrushWider);
        app.apply(Action::SelectRight);
        // The brush and the cell-wide selection both cover the anchor's
        // whole cell; the cursor follows the head.
        let selection = app.selection().expect("selection");
        assert_eq!(selection.anchor, (0, 10));
        assert_eq!(app.cursor(), (0, 1, 7), "the cursor follows the head");
        assert_eq!(
            app.brush_rect(),
            Rect {
                top: 0,
                bottom: 0,
                left: 8,
                right: 15
            }
        );
        assert_eq!(
            bounds(&app),
            Rect {
                top: 0,
                bottom: 0,
                left: 8,
                right: 15
            }
        );
    }

    #[test]
    fn cell_brush_selection_extends_whole_cells_in_both_directions() {
        // Anchor in track 1, second nibble of its cell.
        let mut app = app_with(8, 4);
        app.track = 1;
        app.nibble = 2;
        app.apply(Action::BrushWider);
        app.apply(Action::BrushWider);
        assert_eq!(app.brush_width(), BrushWidth::Eight);

        app.apply(Action::SelectLeft);
        assert_eq!(
            (bounds(&app).left, bounds(&app).right),
            (8, 15),
            "the first Shift+Left selects the whole anchor cell"
        );
        app.apply(Action::SelectLeft);
        assert_eq!(
            (bounds(&app).left, bounds(&app).right),
            (0, 15),
            "the next Shift+Left extends by one whole cell, not a byte"
        );
        app.apply(Action::SelectLeft);
        assert_eq!((bounds(&app).left, bounds(&app).right), (0, 15));

        let mut app = app_with(8, 4);
        app.track = 1;
        app.nibble = 2;
        app.apply(Action::BrushWider);
        app.apply(Action::BrushWider);
        app.apply(Action::SelectRight);
        assert_eq!((bounds(&app).left, bounds(&app).right), (8, 15));
        app.apply(Action::SelectRight);
        assert_eq!(
            (bounds(&app).left, bounds(&app).right),
            (8, 23),
            "Shift+Right extends by one whole cell"
        );
        app.apply(Action::SelectLeft);
        assert_eq!(
            (bounds(&app).left, bounds(&app).right),
            (8, 15),
            "reversing shrinks by a whole cell, not a byte"
        );

        // The same applies to the offset-inclusive cell stage.
        let mut app = app_with(8, 4);
        app.apply(Action::ToggleOffsets);
        app.track = 1;
        app.nibble = 2;
        app.apply(Action::BrushWider);
        app.apply(Action::BrushWider);
        assert_eq!(app.brush_width(), BrushWidth::Twelve);
        app.apply(Action::SelectLeft);
        assert_eq!((bounds(&app).left, bounds(&app).right), (12, 23));
        app.apply(Action::SelectLeft);
        assert_eq!(
            (bounds(&app).left, bounds(&app).right),
            (0, 23),
            "Shift+Left with offsets visible extends whole offset cells"
        );
    }

    #[test]
    fn delete_and_backspace_expand_the_selection_to_cells() {
        let mut app = app_with(4, 2);
        app.project
            .composition
            .pattern_mut(PatternId(0))
            .unwrap()
            .set_value(1, 0, note(60, 100));
        app.apply(Action::SelectRight);
        app.apply(Action::BackspaceBlock);
        assert_eq!(slot_value(&app, 0, 0), note(60, 100));
        assert_eq!((bounds(&app).left, bounds(&app).right), (0, 7));

        let mut app = app_with(4, 2);
        app.project
            .composition
            .pattern_mut(PatternId(0))
            .unwrap()
            .set_value(1, 0, note(60, 100));
        app.apply(Action::SelectRight);
        app.apply(Action::DeleteBlock);
        assert_eq!(slot_value(&app, 0, 0), note(60, 100));
        assert_eq!((bounds(&app).left, bounds(&app).right), (0, 7));
    }

    #[test]
    fn partial_clear_serializes_canonically() {
        let mut app = app_with(4, 2);
        app.project
            .composition
            .pattern_mut(PatternId(0))
            .unwrap()
            .set_value(0, 0, note(60, 100));
        app.nibble = 2;
        app.apply(Action::ClearBlock);
        assert_eq!(
            slot_value(&app, 0, 0),
            Some(MacroCall::new(0x00, 0x00, 60, 100))
        );
        let bytes = mtrak_midi_io::smf::save_project(&app.project, None).unwrap();
        let loaded = mtrak_midi_io::smf::load(&bytes).unwrap();
        assert_eq!(
            loaded
                .project
                .composition
                .pattern(PatternId(0))
                .unwrap()
                .slot(0, 0)
                .unwrap()
                .value,
            Some(MacroCall::new(0x00, 0x00, 60, 100)),
            "partial operations remain canonical through save/load"
        );
    }

    #[test]
    fn partial_cut_zeroes_data_and_clears_the_selection() {
        let mut app = app_with(4, 2);
        app.project
            .composition
            .pattern_mut(PatternId(0))
            .unwrap()
            .set_value(0, 0, note(60, 100));
        app.nibble = 2;
        app.apply(Action::Cut);
        assert_eq!(
            slot_value(&app, 0, 0),
            Some(MacroCall::new(0x00, 0x00, 60, 100))
        );
        assert!(!app.clipboard.is_empty());
        assert!(app.selection().is_none());

        // Clear leaves the selection cleared as well.
        let mut app = app_with(4, 2);
        app.project
            .composition
            .pattern_mut(PatternId(0))
            .unwrap()
            .set_value(0, 0, note(60, 100));
        app.apply(Action::SelectRight);
        app.apply(Action::ClearBlock);
        assert!(app.selection().is_none());
    }

    #[test]
    fn no_selection_row_shifts_expand_the_brush_to_cells() {
        for action in [Action::DeleteBlock, Action::BackspaceBlock] {
            let mut app = app_with(4, 2);
            app.project
                .composition
                .pattern_mut(PatternId(0))
                .unwrap()
                .set_value(1, 0, note(60, 100));
            app.project
                .composition
                .pattern_mut(PatternId(0))
                .unwrap()
                .set_value(1, 1, note(62, 100));
            // A two-nibble brush only covers part of track 0's cell.
            app.apply(Action::BrushWider);
            app.apply(action);
            assert_eq!(slot_value(&app, 0, 0), note(60, 100), "{action:?}");
            assert_eq!(slot_value(&app, 1, 1), note(62, 100), "track 1 unmoved");
        }
    }

    #[test]
    fn full_height_brush_selection_covers_the_pattern() {
        let mut app = app_with(8, 2);
        app.apply(Action::BrushTaller);
        app.apply(Action::BrushTaller);
        app.apply(Action::SelectDown);
        assert_eq!((bounds(&app).top, bounds(&app).bottom), (0, 7));
    }

    #[test]
    fn f2_initializes_the_browser_once_and_preserves_its_state() {
        let _lock = cwd_lock();
        let _guard = cwd_guard();
        let dir = temp_dir("init");
        let song = write_project_file(&dir, "song.mid");
        let canonical_dir = std::fs::canonicalize(&dir).unwrap();
        let canonical_song = std::fs::canonicalize(&song).unwrap();

        let mut app = app_with(4, 2);
        app.set_path(canonical_song.clone());
        app.handle_key(Key::new(KeyCode::Function(2)));
        assert_eq!(app.screen(), Screen::Browser);
        let browser = app.browser().unwrap();
        assert_eq!(browser.directory(), canonical_dir);
        assert_eq!(browser.selected(), Some("song.mid"));
        assert_eq!(std::env::current_dir().unwrap(), canonical_dir);

        for ch in "song".chars() {
            app.handle_key(Key::ch(ch));
        }
        assert_eq!(app.browser().unwrap().filter(), "song");
        assert_eq!(app.browser().unwrap().selected(), Some("song.mid"));

        app.handle_key(Key::new(KeyCode::Function(3)));
        assert_eq!(app.screen(), Screen::Pattern);
        app.handle_key(Key::new(KeyCode::Function(2)));
        let browser = app.browser().unwrap();
        assert_eq!(browser.directory(), canonical_dir);
        assert_eq!(browser.filter(), "song");
        assert_eq!(browser.selected(), Some("song.mid"));
        drop(app);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn browser_enter_opens_midi_switches_to_pattern_and_updates_path_and_cwd() {
        let _lock = cwd_lock();
        let _guard = cwd_guard();
        let dir = temp_dir("open-midi");
        let song = write_project_file(&dir, "song.mid");
        let canonical_dir = std::fs::canonicalize(&dir).unwrap();
        let canonical_song = std::fs::canonicalize(&song).unwrap();
        std::env::set_current_dir(&dir).unwrap();

        let mut app = app_with(4, 2);
        app.handle_key(Key::new(KeyCode::Function(2)));
        assert_eq!(app.browser().unwrap().selected(), Some("song.mid"));
        app.handle_key(Key::new(KeyCode::Enter));
        assert_eq!(app.screen(), Screen::Pattern);
        assert_eq!(app.path(), Some(canonical_song.as_path()));
        assert_eq!(std::env::current_dir().unwrap(), canonical_dir);
        assert!(app.message().is_some_and(|message| !message.is_error));
        drop(app);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn browser_enter_ignores_non_midi_and_reports_malformed_midi() {
        let _lock = cwd_lock();
        let _guard = cwd_guard();
        let dir = temp_dir("non-midi");
        std::fs::write(dir.join("notes.txt"), b"not midi").unwrap();
        std::env::set_current_dir(&dir).unwrap();

        let mut app = app_with(4, 2);
        app.handle_key(Key::new(KeyCode::Function(2)));
        assert_eq!(app.browser().unwrap().selected(), Some("notes.txt"));
        app.handle_key(Key::new(KeyCode::Enter));
        assert_eq!(app.screen(), Screen::Browser);
        assert!(app.path().is_none());
        assert_eq!(app.browser().unwrap().selected(), Some("notes.txt"));
        app.handle_key(Key::new(KeyCode::Right));
        assert_eq!(app.screen(), Screen::Browser);
        assert!(app.path().is_none());

        std::fs::write(dir.join("broken.mid"), b"MThd").unwrap();
        app.browser.as_mut().unwrap().refresh().unwrap();
        app.handle_key(Key::new(KeyCode::Home));
        assert_eq!(app.browser().unwrap().selected(), Some("broken.mid"));
        app.handle_key(Key::new(KeyCode::Enter));
        assert_eq!(app.screen(), Screen::Browser, "a load failure stays put");
        assert!(app.path().is_none());
        assert!(app.message().is_some_and(|message| message.is_error));
        drop(app);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn browser_navigation_enters_and_returns_to_directories() {
        let _lock = cwd_lock();
        let _guard = cwd_guard();
        let dir = temp_dir("navigation");
        std::fs::create_dir(dir.join("alpha")).unwrap();
        std::fs::write(dir.join("alpha").join("inner.mid"), b"").unwrap();
        std::fs::create_dir(dir.join("beta")).unwrap();
        std::env::set_current_dir(&dir).unwrap();
        let canonical_dir = std::fs::canonicalize(&dir).unwrap();

        let mut app = app_with(4, 2);
        app.handle_key(Key::new(KeyCode::Function(2)));
        assert_eq!(app.browser().unwrap().selected(), Some("alpha"));
        app.handle_key(Key::new(KeyCode::Right));
        assert_eq!(
            app.browser().unwrap().directory(),
            canonical_dir.join("alpha")
        );
        assert_eq!(app.browser().unwrap().selected(), Some("inner.mid"));
        app.handle_key(Key::new(KeyCode::Left));
        assert_eq!(app.browser().unwrap().directory(), canonical_dir);
        assert_eq!(app.browser().unwrap().selected(), Some("alpha"));
        app.handle_key(Key::new(KeyCode::Down));
        assert_eq!(app.browser().unwrap().selected(), Some("beta"));
        app.handle_key(Key::new(KeyCode::Enter));
        assert_eq!(
            app.browser().unwrap().directory(),
            canonical_dir.join("beta")
        );
        app.handle_key(Key::new(KeyCode::Left));
        assert_eq!(app.browser().unwrap().selected(), Some("beta"));
        drop(app);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn browser_filter_editing_and_command_mode_interaction() {
        let _lock = cwd_lock();
        let _guard = cwd_guard();
        let dir = temp_dir("filter");
        std::fs::write(dir.join("alpha song.mid"), b"").unwrap();
        std::fs::write(dir.join("beta.mid"), b"").unwrap();
        std::env::set_current_dir(&dir).unwrap();

        let mut app = app_with(4, 2);
        app.handle_key(Key::new(KeyCode::Function(2)));
        app.handle_key(Key::new(KeyCode::Down));
        assert_eq!(app.browser().unwrap().selected(), Some("beta.mid"));
        app.handle_key(Key::new(KeyCode::Up));
        assert_eq!(app.browser().unwrap().selected(), Some("alpha song.mid"));

        for ch in "alpha song".chars() {
            app.handle_key(Key::ch(ch));
        }
        assert_eq!(app.browser().unwrap().filter(), "alpha song");
        app.handle_key(Key::alt(KeyCode::Backspace));
        assert_eq!(app.browser().unwrap().filter(), "alpha ");
        app.handle_key(Key::new(KeyCode::Backspace));
        assert_eq!(app.browser().unwrap().filter(), "alpha");

        app.handle_key(Key::ch(':'));
        assert_eq!(app.mode(), Mode::Edit, "a non-empty filter takes the colon");
        assert_eq!(app.browser().unwrap().filter(), "alpha:");
        app.handle_key(Key::new(KeyCode::Backspace));
        assert_eq!(app.browser().unwrap().filter(), "alpha");

        app.handle_key(Key::new(KeyCode::Esc));
        assert_eq!(app.browser().unwrap().filter(), "");
        assert_eq!(app.mode(), Mode::Edit);
        assert_eq!(app.screen(), Screen::Browser);
        app.handle_key(Key::ch(':'));
        assert_eq!(app.mode(), Mode::Command);
        app.handle_key(Key::new(KeyCode::Esc));
        assert_eq!(app.screen(), Screen::Browser);
    }

    #[test]
    fn commands_from_the_browser_use_its_directory_and_return_there() {
        let _lock = cwd_lock();
        let _guard = cwd_guard();
        let dir = temp_dir("commands");
        std::fs::create_dir(dir.join("nested")).unwrap();
        let song = write_project_file(&dir.join("nested"), "song.mid");
        std::env::set_current_dir(&dir).unwrap();
        let canonical_dir = std::fs::canonicalize(&dir).unwrap();
        let canonical_song = std::fs::canonicalize(&song).unwrap();

        let mut app = app_with(4, 2);
        app.handle_key(Key::new(KeyCode::Function(2)));
        app.handle_key(Key::ch(':'));
        assert_eq!(app.mode(), Mode::Command, "colon opens command mode");
        for ch in "w written.mid".chars() {
            app.handle_key(Key::ch(ch));
        }
        assert_eq!(app.input_text(), "w written.mid");
        app.handle_key(Key::new(KeyCode::Enter));
        assert_eq!(app.mode(), Mode::Edit, "command mode closes");
        assert_eq!(app.screen(), Screen::Browser);
        let written = canonical_dir.join("written.mid");
        assert!(
            written.exists(),
            "save failed: {:?} (path {:?})",
            app.message(),
            app.path()
        );
        assert_eq!(app.path(), Some(written.as_path()));
        assert_eq!(std::env::current_dir().unwrap(), canonical_dir);

        app.handle_key(Key::ch(':'));
        for ch in "r nested/song.mid".chars() {
            app.handle_key(Key::ch(ch));
        }
        app.handle_key(Key::new(KeyCode::Enter));
        assert_eq!(app.screen(), Screen::Pattern);
        assert_eq!(app.path(), Some(canonical_song.as_path()));
        assert_eq!(
            std::env::current_dir().unwrap(),
            canonical_dir.join("nested")
        );

        // Reopening F2 restores the browser's directory as the cwd even though
        // :r loaded a file from elsewhere.
        app.handle_key(Key::new(KeyCode::Function(2)));
        assert_eq!(app.browser().unwrap().directory(), canonical_dir);
        assert_eq!(std::env::current_dir().unwrap(), canonical_dir);
    }

    #[test]
    fn save_after_browsing_stores_canonical_paths_and_keeps_plain_writes_anchored() {
        let _lock = cwd_lock();
        let _guard = cwd_guard();
        let dir = temp_dir("save");
        fs_create(&dir.join("sub"));
        std::env::set_current_dir(&dir).unwrap();
        let canonical_dir = std::fs::canonicalize(&dir).unwrap();

        let mut app = app_with(4, 2);
        app.handle_key(Key::new(KeyCode::Function(2)));
        app.handle_key(Key::ch(':'));
        for ch in "w first.mid".chars() {
            app.handle_key(Key::ch(ch));
        }
        app.handle_key(Key::new(KeyCode::Enter));
        let first = canonical_dir.join("first.mid");
        assert_eq!(
            app.path(),
            Some(first.as_path()),
            "message: {:?}",
            app.message()
        );

        app.handle_key(Key::ch(':'));
        for ch in "w missing/fail.mid".chars() {
            app.handle_key(Key::ch(ch));
        }
        app.handle_key(Key::new(KeyCode::Enter));
        assert_eq!(app.screen(), Screen::Browser);
        assert!(app.message().is_some_and(|message| message.is_error));
        assert_eq!(app.path(), Some(first.as_path()));
        assert!(!canonical_dir.join("missing").exists());

        app.handle_key(Key::new(KeyCode::Esc));
        assert_eq!(app.mode(), Mode::Edit);
        app.handle_key(Key::new(KeyCode::Down));
        app.handle_key(Key::new(KeyCode::Right));
        assert_eq!(std::env::current_dir().unwrap(), canonical_dir.join("sub"));
        app.handle_key(Key::ch(':'));
        app.handle_key(Key::ch('w'));
        app.handle_key(Key::new(KeyCode::Enter));
        assert_eq!(
            app.path(),
            Some(first.as_path()),
            "plain :w uses the stored path"
        );
        assert!(first.exists());
        assert!(!canonical_dir.join("sub").join("first.mid").exists());
    }

    /// A macro host whose macro starts one sine voice, for the audio-path test.
    struct VoiceFactory;
    struct VoiceMacro {
        started: bool,
    }

    impl MacroFactory for VoiceFactory {
        fn create(&mut self, _call: MacroCall) -> Option<Box<dyn mtrak_engine::macros::Macro>> {
            Some(Box::new(VoiceMacro { started: false }))
        }
    }

    impl mtrak_engine::macros::Macro for VoiceMacro {
        fn resume(&mut self, ctx: &mut mtrak_engine::macros::MacroCtx) -> Option<u64> {
            if self.started {
                return None;
            }
            self.started = true;
            ctx.voice(
                mtrak_dsp::VoiceCommand::new(mtrak_dsp::GraphHandle::new(1, 0), &[440.0], 500_000)
                    .unwrap(),
            );
            None
        }
    }

    struct VoiceHost;

    impl MacroHost for VoiceHost {
        fn factory(&self) -> Option<Box<dyn MacroFactory>> {
            Some(Box::new(VoiceFactory))
        }

        fn reload(
            &mut self,
            _modules: &BTreeMap<u8, String>,
        ) -> Result<Vec<ProjectCommand>, String> {
            Ok(Vec::new())
        }

        fn runtime(&self, version: u32) -> Option<mtrak_dsp::Runtime> {
            let mut builder = mtrak_dsp::GraphBuilder::standard();
            let freq = builder.input("freq");
            let out = builder.sine(freq).unwrap();
            let compiled =
                std::sync::Arc::new(mtrak_dsp::compile(&builder.finish(out).unwrap()).unwrap());
            Some(mtrak_dsp::Runtime::new(
                version,
                vec![mtrak_dsp::GraphRuntime::single(compiled)],
            ))
        }
    }

    #[test]
    fn playback_renders_audio_through_the_output_boundary() {
        // The app's render-ahead fills the command queue and the fake backend
        // consumes it exactly like the native PipeWire callback (decision D13).
        let mut app = app_with(4, 1);
        app.project
            .composition
            .pattern_mut(PatternId(0))
            .unwrap()
            .set_value(0, 0, Some(MacroCall::new(0x40, 0, 0, 0)));
        app.set_macro_host(Box::new(VoiceHost));

        let quantum = 256usize;
        let (control, engine) = mtrak_output::audio_channels(
            48_000,
            24,
            mtrak_output::MAX_QUANTUM,
            64,
            64,
            Box::new(mtrak_output::NullMidi),
        );
        app.set_audio(control);
        let mut backend = mtrak_output::FakeBackend::new(engine, quantum);
        let quantum_micros = quantum as u64 * 1_000_000 / 48_000;

        app.start_playback();
        let mut peak = 0.0f32;
        for _ in 0..40 {
            backend.run_quantum();
            app.tick_playback(quantum_micros);
            for sample in backend.left() {
                peak = peak.max(sample.abs());
            }
        }
        assert!(peak > 0.0, "the sine voice produced audio");
        assert!(app.playhead > 0, "the playhead advanced");
    }

    #[test]
    fn audio_status_reports_the_live_runtime() {
        // The diagnostic the REPL reads: backend, clock, graphs, and level.
        let mut app = app_with(4, 1);
        app.project
            .composition
            .pattern_mut(PatternId(0))
            .unwrap()
            .set_value(0, 0, Some(MacroCall::new(0x40, 0, 0, 0)));
        app.set_macro_host(Box::new(VoiceHost));

        let quantum = 256usize;
        let (control, engine) = mtrak_output::audio_channels(
            48_000,
            24,
            mtrak_output::MAX_QUANTUM,
            64,
            64,
            Box::new(mtrak_output::NullMidi),
        );
        app.set_audio(control);
        let mut backend = mtrak_output::FakeBackend::new(engine, quantum);
        let quantum_micros = quantum as u64 * 1_000_000 / 48_000;

        // Before any quantum, the backend is connected but the clock is at zero
        // and the graph is already visible.
        let idle = app.audio_status();
        assert!(idle.connected);
        assert_eq!(idle.frames, 0);
        assert_eq!(idle.graphs.len(), 1);
        assert_eq!(idle.graphs[0].inputs, vec!["freq".to_string()]);
        assert!(idle.fault_kinds().is_empty());

        app.start_playback();
        for _ in 0..40 {
            backend.run_quantum();
            app.tick_playback(quantum_micros);
        }
        let status = app.audio_status();
        assert!(status.frames > 0, "the clock advanced");
        assert_eq!(status.quantum, quantum);
        assert_eq!(status.rate, 48_000);
        assert!(status.peak > 0.0, "the level meter saw the sine voice");
        assert!(status.fault_kinds().is_empty());
    }

    #[test]
    fn a_repl_module_edit_publishes_the_new_runtime() {
        // Regression: `macros.create`/`update` reloaded the host but never
        // handed the new graphs to the audio thread, so a trigger for the new
        // module was silently dropped.
        let mut app = app_with(4, 1);
        app.set_macro_host(Box::new(VoiceHost));
        let (control, engine) = mtrak_output::audio_channels(
            48_000,
            24,
            mtrak_output::MAX_QUANTUM,
            64,
            64,
            Box::new(mtrak_output::NullMidi),
        );
        app.set_audio(control);
        let _backend = mtrak_output::FakeBackend::new(engine, 256);

        assert_eq!(app.audio_status().runtime_version, 0);
        let revision = app.project_revision();
        app.repl_apply_module_source(0x40, "(fn run [ctx] nil)".to_string())
            .unwrap();
        // A module edit marks the project mutated (dirty + revision), so the
        // unsaved-changes prompt and any revision watcher see it.
        assert!(
            app.project_revision() > revision,
            "a module edit marks the project mutated"
        );
        assert_eq!(app.dsp_version, 1, "the edit published a new version");
        assert_eq!(app.audio_status().runtime_version, 1);
        assert!(!app.audio_status().graphs.is_empty());
    }

    struct DiagMacro {
        done: bool,
    }

    impl mtrak_engine::macros::Macro for DiagMacro {
        fn resume(&mut self, ctx: &mut mtrak_engine::macros::MacroCtx) -> Option<u64> {
            if self.done {
                return None;
            }
            self.done = true;
            ctx.push(mtrak_engine::macros::MacroAction::Diagnostic(
                "graph construction is only allowed while a module is loaded".to_string(),
            ));
            None
        }
    }

    struct DiagHost;

    impl MacroHost for DiagHost {
        fn factory(&self) -> Option<Box<dyn MacroFactory>> {
            Some(Box::new(DiagFactory))
        }

        fn reload(
            &mut self,
            _modules: &BTreeMap<u8, String>,
        ) -> Result<Vec<ProjectCommand>, String> {
            Ok(Vec::new())
        }
    }

    struct DiagFactory;

    impl MacroFactory for DiagFactory {
        fn create(&mut self, _call: MacroCall) -> Option<Box<dyn mtrak_engine::macros::Macro>> {
            Some(Box::new(DiagMacro { done: false }))
        }
    }

    #[test]
    fn a_runtime_diagnostic_stops_playback() {
        let mut app = app_with(4, 1);
        app.project
            .composition
            .pattern_mut(PatternId(0))
            .unwrap()
            .set_value(0, 0, Some(MacroCall::new(0x40, 0, 0, 0)));
        app.set_macro_host(Box::new(DiagHost));
        app.start_playback();
        app.tick_playback(25_000);
        assert!(!app.is_playing(), "a runtime diagnostic stops playback");
        let message = app.message().map(|m| m.text.clone()).unwrap_or_default();
        assert!(message.contains("module is loaded"), "{message}");
    }

    /// A [`MidiSink`] that records the raw bytes it receives.
    struct RecordingMidi {
        sent: std::rc::Rc<std::cell::RefCell<Vec<Vec<u8>>>>,
    }

    impl RecordingMidi {
        fn new() -> (RecordingMidi, std::rc::Rc<std::cell::RefCell<Vec<Vec<u8>>>>) {
            let sent = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
            let recorder = RecordingMidi { sent: sent.clone() };
            (recorder, sent)
        }
    }

    impl MidiSink for RecordingMidi {
        fn send_event(&mut self, event: &Event) {
            if let Ok(bytes) = event.to_midi_bytes() {
                self.sent.borrow_mut().push(bytes);
            }
        }
    }

    struct FakeSource {
        result: DisplayResult,
        seen: std::rc::Rc<std::cell::RefCell<Vec<DisplayCtx>>>,
    }

    impl FakeSource {
        fn new(result: DisplayResult) -> Self {
            FakeSource {
                result,
                seen: std::rc::Rc::new(std::cell::RefCell::new(Vec::new())),
            }
        }
    }

    impl MacroHost for FakeSource {
        fn factory(&self) -> Option<Box<dyn MacroFactory>> {
            None
        }

        fn reload(
            &mut self,
            _modules: &BTreeMap<u8, String>,
        ) -> Result<Vec<ProjectCommand>, String> {
            Ok(Vec::new())
        }

        fn display(&self, _call: MacroCall, ctx: DisplayCtx) -> DisplayResult {
            self.seen.borrow_mut().push(ctx);
            self.result.clone()
        }
    }

    #[test]
    fn display_results_fill_the_six_cell_argument_field() {
        let mut app = app_with(4, 1);
        app.project
            .composition
            .pattern_mut(PatternId(0))
            .unwrap()
            .set_value(0, 0, Some(MacroCall::new(0x41, 0x12, 0x34, 0x56)));
        app.set_macro_host(Box::new(FakeSource::new(DisplayResult::Text(
            "ABCDEF".to_string(),
        ))));
        assert_eq!(app.cell_text(0, 0), "41ABCDEF");
        app.set_macro_host(Box::new(FakeSource::new(DisplayResult::Text(
            "AB".to_string(),
        ))));
        assert_eq!(app.cell_text(0, 0), "41AB····");
    }

    #[test]
    fn invalid_and_missing_displays_are_handled() {
        let mut app = app_with(4, 1);
        app.project
            .composition
            .pattern_mut(PatternId(0))
            .unwrap()
            .set_value(0, 0, Some(MacroCall::new(0x41, 0x12, 0x34, 0x56)));
        // Too wide: three fire markers occupy exactly six cells.
        app.set_macro_host(Box::new(FakeSource::new(DisplayResult::Text(
            "ABCDEFG".to_string(),
        ))));
        assert_eq!(app.cell_text(0, 0), "41🔥🔥🔥");
        app.set_macro_host(Box::new(FakeSource::new(DisplayResult::Error)));
        assert_eq!(app.cell_text(0, 0), "41🔥🔥🔥");
        // No display falls back to the raw argument bytes.
        app.set_macro_host(Box::new(FakeSource::new(DisplayResult::NoDisplay)));
        assert_eq!(app.cell_text(0, 0), "41123456");
    }

    #[test]
    fn display_receives_the_slot_context() {
        let mut app = app_with(4, 2);
        app.project
            .composition
            .pattern_mut(PatternId(0))
            .unwrap()
            .set_value(1, 1, Some(MacroCall::new(0x41, 0, 0, 0)));
        let seen = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        app.set_macro_host(Box::new(FakeSource {
            result: DisplayResult::NoDisplay,
            seen: seen.clone(),
        }));
        app.cell_text(1, 1);
        let seen = seen.borrow();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].track, 1);
        // Row 1 with TPB 24 and LPB 4 is six ticks in.
        assert_eq!(seen[0].tick, 6);
        assert_eq!(seen[0].seed, app.project.composition.seed());
    }

    fn fs_create(path: &std::path::Path) {
        std::fs::create_dir_all(path).unwrap();
    }
}
