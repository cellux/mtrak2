//! Standard MIDI File reading and writing.
//!
//! Reading uses `midly` (which correctly resolves running status); writing is a
//! small container writer built on the core event codec. Project save embeds
//! tracker metadata plus a marked rendered fallback; standard export omits both.

use midly::num::u4;
use midly::{MetaMessage, MidiMessage, Smf, Timing, TrackEventKind};

use mtrak_core::composition::{Composition, Pattern, PatternId, MAX_ROWS};
use mtrak_core::event::{
    ChannelKind, ChannelMessage, Event, KeySignature, MacroCall, MetaEvent, SmpteOffset, TextKind,
    TimeSignature,
};
use mtrak_core::timing::{Bpm, Ticks};
use mtrak_engine::macros::MacroFactory;
use mtrak_engine::render::{RenderError, Renderer, Sink, DEFAULT_SAMPLE_RATE};
use mtrak_engine::scheduler::{Engine, TimedEvent, TimedVoice};

use crate::project_metadata::{
    assemble_chunks, decode_project, encode_chunks, encode_project, fallback_marker,
    parse_project_chunk, Project, ProjectChunk, ProjectMetadataError,
};

/// Errors from MIDI file operations.
#[derive(Debug, thiserror::Error)]
pub enum SmfError {
    /// The file could not be parsed.
    #[error("could not parse MIDI file: {0}")]
    Parse(String),
    /// The file is structurally invalid.
    #[error("invalid MIDI file: {0}")]
    Invalid(String),
    /// Metadata decoding failed.
    #[error(transparent)]
    Metadata(#[from] ProjectMetadataError),
    /// The composition could not be assembled.
    #[error("composition error: {0}")]
    Composition(String),
    /// An event could not be encoded.
    #[error("event could not be encoded: {0}")]
    Encode(String),
}

/// A file loaded from disk: either a tracker project or an imported standard
/// MIDI file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LoadedFile {
    /// The reconstructed project.
    pub project: Project,
    /// Whether authoritative tracker metadata was present.
    pub was_project: bool,
}

/// The standard MIDI export sink: keeps external MIDI events and silently
/// ignores internal audio voice commands (decision D12).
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

/// Renders a composition into timestamped events using the scheduler.
///
/// This is the same pipeline playback uses; only the sink differs, so internal
/// audio voice commands are omitted from standard MIDI export.
pub fn render_events(
    composition: &Composition,
    factory: Option<Box<dyn MacroFactory>>,
) -> Vec<TimedEvent> {
    let mut engine = Engine::new(composition.clone());
    if let Some(factory) = factory {
        engine.set_macro_factory(factory);
    }
    if !engine.start(composition.selected_main()) {
        return Vec::new();
    }
    let mut renderer = Renderer::new(engine, DEFAULT_SAMPLE_RATE);
    renderer.render_all();
    let mut sink = ExportSink::default();
    // The export sink never fails.
    let _ = renderer.drive(&mut sink);
    sink.events
}

fn encodable(event: &Event) -> bool {
    matches!(
        event,
        Event::Channel(_) | Event::SysEx(_) | Event::Meta(_) | Event::SmfEscape(_) | Event::Wire(_)
    )
}

fn collect_track(events: Vec<TimedEvent>, prefix: Option<Event>) -> Vec<(Ticks, Event)> {
    let mut track = Vec::new();
    if let Some(event) = prefix {
        track.push((0, event));
    }
    for timed in events {
        if encodable(&timed.event) {
            track.push((timed.tick, timed.event));
        }
    }
    track
}

/// Writes an SMF from absolute-timed tracks.
///
/// Each entry is an SMF track (a file container), not a pattern track/column.
///
/// Each track's events must be in non-decreasing tick order; an `EndOfTrack`
/// meta-event is appended automatically.
pub fn write_smf(ppq: u16, tracks: &[Vec<(Ticks, Event)>]) -> Result<Vec<u8>, SmfError> {
    let mut out = Vec::new();
    out.extend_from_slice(b"MThd");
    out.extend_from_slice(&6u32.to_be_bytes());
    let format: u16 = if tracks.len() > 1 { 1 } else { 0 };
    out.extend_from_slice(&format.to_be_bytes());
    out.extend_from_slice(&(tracks.len() as u16).to_be_bytes());
    out.extend_from_slice(&ppq.to_be_bytes());

    for track in tracks {
        let mut body = Vec::new();
        let mut last = 0u64;
        for (tick, event) in track {
            let delta = tick.saturating_sub(last);
            let delta = u32::try_from(delta)
                .map_err(|_| SmfError::Invalid("delta-time overflow".to_string()))?;
            mtrak_core::codec::write_vlq(delta, &mut body);
            let bytes = event.to_smf_bytes().map_err(|e| {
                SmfError::Encode(format!("event at tick {tick} is not representable: {e}"))
            })?;
            body.extend_from_slice(&bytes);
            last = *tick;
        }
        body.extend_from_slice(&[0x00, 0xFF, 0x2F, 0x00]);
        out.extend_from_slice(b"MTrk");
        out.extend_from_slice(&(body.len() as u32).to_be_bytes());
        out.extend_from_slice(&body);
    }
    Ok(out)
}

/// Saves a tracker project: metadata in a conductor track plus a marked,
/// rendered fallback that non-tracker software can play.
pub fn save_project(
    project: &Project,
    factory: Option<Box<dyn MacroFactory>>,
) -> Result<Vec<u8>, SmfError> {
    let ppq = u16::try_from(project.composition.tpb())
        .map_err(|_| SmfError::Invalid("tpb does not fit a MIDI division".to_string()))?;
    let blob = encode_project(project);
    let conductor: Vec<(Ticks, Event)> = encode_chunks(&blob)
        .into_iter()
        .map(|chunk| (0, Event::Meta(MetaEvent::SequencerSpecific(chunk))))
        .collect();
    let rendered = render_events(&project.composition, factory);
    let fallback = collect_track(
        rendered,
        Some(Event::Meta(MetaEvent::SequencerSpecific(fallback_marker()))),
    );
    write_smf(ppq, &[conductor, fallback])
}

/// Exports standard MIDI: custom behaviour rendered, tracker metadata stripped.
pub fn export_standard(
    composition: &Composition,
    factory: Option<Box<dyn MacroFactory>>,
) -> Result<Vec<u8>, SmfError> {
    let ppq = u16::try_from(composition.tpb())
        .map_err(|_| SmfError::Invalid("tpb does not fit a MIDI division".to_string()))?;
    let rendered = render_events(composition, factory);
    let track = collect_track(rendered, None);
    write_smf(ppq, &[track])
}

/// Validates the SMF container framing before parsing.
///
/// Import is strict: a malformed header or track framing rejects the whole
/// file rather than partially importing it.
fn validate_container(bytes: &[u8]) -> Result<(), SmfError> {
    if bytes.len() < 14 || &bytes[0..4] != b"MThd" {
        return Err(SmfError::Invalid("missing MThd header".to_string()));
    }
    let header_len = u32::from_be_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
    if header_len != 6 {
        return Err(SmfError::Invalid(format!(
            "MThd length {header_len} is not 6"
        )));
    }
    let format = u16::from_be_bytes([bytes[8], bytes[9]]);
    if format > 2 {
        return Err(SmfError::Invalid(format!(
            "unsupported SMF format {format}"
        )));
    }
    let tracks = u16::from_be_bytes([bytes[10], bytes[11]]);
    let mut pos = 8 + header_len as usize;
    for track in 0..tracks {
        if pos + 8 > bytes.len() {
            return Err(SmfError::Invalid(format!(
                "track {track} header is truncated"
            )));
        }
        if &bytes[pos..pos + 4] != b"MTrk" {
            return Err(SmfError::Invalid(format!(
                "track {track} is missing its MTrk header"
            )));
        }
        let len = u32::from_be_bytes([
            bytes[pos + 4],
            bytes[pos + 5],
            bytes[pos + 6],
            bytes[pos + 7],
        ]) as usize;
        if pos + 8 + len > bytes.len() {
            return Err(SmfError::Invalid(format!(
                "track {track} body is truncated"
            )));
        }
        pos += 8 + len;
    }
    Ok(())
}

/// Loads a `.mid` file, detecting tracker metadata automatically.
pub fn load(bytes: &[u8]) -> Result<LoadedFile, SmfError> {
    validate_container(bytes)?;
    let smf = Smf::parse(bytes).map_err(|e| SmfError::Parse(e.to_string()))?;
    let mut chunks: Vec<ProjectChunk> = Vec::new();
    for track in &smf.tracks {
        for event in track {
            if let TrackEventKind::Meta(MetaMessage::SequencerSpecific(data)) = event.kind {
                if let Some(chunk) = parse_project_chunk(data) {
                    chunks.push(chunk);
                }
            }
        }
    }
    if !chunks.is_empty() {
        let blob = assemble_chunks(&chunks)?;
        let project = decode_project(&blob)?;
        return Ok(LoadedFile {
            project,
            was_project: true,
        });
    }
    Ok(LoadedFile {
        project: import_standard(&smf)?,
        was_project: false,
    })
}

/// Imports a standard MIDI file into a fresh tracker project.
pub fn import_standard(smf: &Smf<'_>) -> Result<Project, SmfError> {
    let tpb = match smf.header.timing {
        Timing::Metrical(ppq) => u32::from(ppq.as_int()),
        // SMPTE timing has no exact tick-per-beat equivalent; use a sane default.
        Timing::Timecode(..) => 24,
    };

    let mut events: Vec<(Ticks, Event)> = Vec::new();
    let mut initial_tempo: Option<u32> = None;
    for track in &smf.tracks {
        let mut tick: Ticks = 0;
        for event in track {
            tick += u64::from(event.delta.as_int());
            match &event.kind {
                TrackEventKind::Midi { channel, message } => {
                    events.push((tick, channel_from_midi(*channel, *message)));
                }
                TrackEventKind::SysEx(data) => events.push((tick, Event::SysEx(data.to_vec()))),
                TrackEventKind::Escape(data) => {
                    events.push((tick, Event::SmfEscape(data.to_vec())))
                }
                TrackEventKind::Meta(meta) => {
                    if let Some(event) = meta_from_midly(meta) {
                        if initial_tempo.is_none() {
                            if let Event::Meta(MetaEvent::Tempo(micros)) = &event {
                                initial_tempo = Some(*micros);
                            }
                        }
                        if !matches!(event, Event::Meta(MetaEvent::EndOfTrack)) {
                            events.push((tick, event));
                        }
                    }
                }
            }
        }
    }
    // Stable sort puts events in tick order while preserving source order.
    events.sort_by_key(|(tick, _)| *tick);

    // A MIDI file's PPQ is an export resolution, not a musical quantity, so a
    // file that used TPB=480 or 960 would otherwise drive the engine's clock
    // 20-40x faster than a TPB=24 project for no gain. Reduce it when the
    // reduction is exact (see `normalise_tpb`).
    let (tpb, scale) = normalise_tpb(tpb, events.iter().map(|(tick, _)| *tick));
    if scale > 1 {
        for (tick, _) in &mut events {
            *tick /= scale;
        }
    }
    let ticks: Vec<Ticks> = events.iter().map(|(tick, _)| *tick).collect();
    let max_tick = ticks.last().copied().unwrap_or(0);
    // Lossless import: one tick per row when it fits, so only truly
    // simultaneous events ever collide with each other.
    let tick_len = choose_tick_len(tpb, &ticks);
    let lpb = tpb / tick_len;
    let rows = ((max_tick / u64::from(tick_len)) as usize + 1).clamp(1, MAX_ROWS);

    // Convert every imported event into a macro call: three-byte messages go
    // through the module-`00` bridge, longer ones through a generated `0x40`
    // dispatcher keyed by exact kind and payload.
    let mut long_events = LongEventTable::default();
    let mut calls: Vec<(Ticks, MacroCall)> = Vec::with_capacity(events.len());
    for (tick, event) in &events {
        let call = match short_call(event) {
            Some(call) => call,
            None => long_events.intern(event)?,
        };
        calls.push((*tick, call));
    }

    // Greedy per-row track assignment: events sharing a row need distinct
    // tracks; events in different rows never collide.
    let mut max_tracks = 1usize;
    {
        let mut row_cursor = vec![0usize; rows];
        for (tick, _) in &calls {
            let row = (*tick / u64::from(tick_len)) as usize;
            if row < rows {
                row_cursor[row] += 1;
                max_tracks = max_tracks.max(row_cursor[row]);
            }
        }
    }
    let mut pattern = Pattern::new(PatternId(0), lpb, rows, max_tracks);
    {
        let mut row_cursor = vec![0usize; rows];
        for (tick, call) in calls {
            let row = (tick / u64::from(tick_len)) as usize;
            if row >= rows {
                continue;
            }
            let track = row_cursor[row];
            row_cursor[row] += 1;
            let offset = (tick % u64::from(tick_len)) as u32;
            if let Some(slot) = pattern.slot_mut(row, track) {
                slot.value = Some(call);
                slot.offset = offset;
            }
        }
    }

    let mut composition = Composition::empty();
    if let Some(micros) = initial_tempo {
        if let Some(bpm) = bpm_from_micros(micros) {
            composition.set_bpm(bpm);
        }
    }
    composition
        .set_tpb_raw(tpb)
        .map_err(|e| SmfError::Composition(e.to_string()))?;
    composition
        .place_pattern(pattern)
        .map_err(|e| SmfError::Composition(e.to_string()))?;
    composition.set_selected_main_raw(PatternId(0));

    let mut project = Project::new(composition);
    if !long_events.events.is_empty() {
        project.modules.insert(0x40, long_events.source());
    }
    Ok(project)
}

/// The maximum number of distinct long payloads a MIDI import can represent.
const MAX_LONG_EVENTS: usize = 256;

/// Collects imported events that do not fit in three MIDI bytes.
#[derive(Default)]
struct LongEventTable {
    /// The deduplicated events in first-seen order.
    events: Vec<Event>,
    /// Canonical kind-and-payload keys to their dispatch ID.
    index: std::collections::HashMap<Vec<u8>, u8>,
}

impl LongEventTable {
    /// Returns the dispatch call for `event`, assigning an ID if needed.
    fn intern(&mut self, event: &Event) -> Result<MacroCall, SmfError> {
        let key = canonical_key(event);
        if let Some(id) = self.index.get(&key) {
            return Ok(MacroCall::new(0x40, *id, 0, 0));
        }
        if self.events.len() >= MAX_LONG_EVENTS {
            return Err(SmfError::Invalid(format!(
                "import requires more than {MAX_LONG_EVENTS} distinct long events"
            )));
        }
        let id = self.events.len() as u8;
        self.events.push(event.clone());
        self.index.insert(key, id);
        Ok(MacroCall::new(0x40, id, 0, 0))
    }

    /// Generates the authored user module `0x40` that dispatches on `arg1`.
    fn source(&self) -> String {
        let mut source = String::from(
            ";; Generated by MIDI import: dispatch events that do not fit three bytes.\n\
             (fn run [ctx arg1 arg2 arg3]\n  (match arg1\n",
        );
        for (id, event) in self.events.iter().enumerate() {
            source.push_str(&format!("    {id} {}\n", emit_form(event)));
        }
        source.push_str("    _ nil))\n");
        source
    }
}

/// The canonical kind-and-payload key used to deduplicate long events.
fn canonical_key(event: &Event) -> Vec<u8> {
    let mut key = Vec::new();
    match event {
        Event::SysEx(data) => {
            key.push(2);
            key.extend_from_slice(data);
        }
        Event::Meta(meta) => {
            key.push(3);
            key.push(meta.type_byte());
            key.extend_from_slice(&meta.data_bytes());
        }
        Event::SmfEscape(data) => {
            key.push(5);
            key.extend_from_slice(data);
        }
        Event::Wire(data) => {
            key.push(6);
            key.extend_from_slice(data);
        }
        Event::Channel(message) => {
            key.push(1);
            key.extend_from_slice(&message.encode().unwrap_or_default());
        }
        Event::Empty => key.push(0),
    }
    key
}

/// A module-`00` call for `event`, or `None` when it is too long.
fn short_call(event: &Event) -> Option<MacroCall> {
    let bytes: Vec<u8> = match event {
        Event::Channel(message) => message.encode().ok()?,
        Event::SysEx(data) if data.len() == 1 => vec![0xF0, data[0], 0xF7],
        Event::Wire(data) if data.len() <= 3 => data.clone(),
        _ => return None,
    };
    if bytes.is_empty() || bytes.len() > 3 {
        return None;
    }
    let mut args = [0u8; 3];
    args[..bytes.len()].copy_from_slice(&bytes);
    Some(MacroCall::new(0x00, args[0], args[1], args[2]))
}

/// The Fennel form that re-emits `event` from the generated dispatcher.
fn emit_form(event: &Event) -> String {
    match event {
        Event::SysEx(data) => format!("(emit-sysex {})", byte_array(data)),
        Event::Meta(meta) => format!(
            "(emit-meta 0x{:02X} {})",
            meta.type_byte(),
            byte_array(&meta.data_bytes())
        ),
        Event::SmfEscape(data) => format!("(emit-escape {})", byte_array(data)),
        Event::Wire(data) => format!("(emit-wire {})", byte_array(data)),
        Event::Channel(message) => format!(
            "(emit 0x{:02X} {} {})",
            message
                .encode()
                .unwrap_or_default()
                .first()
                .copied()
                .unwrap_or(0),
            message.data1.unwrap_or(0),
            message.data2.unwrap_or(0)
        ),
        Event::Empty => "nil".to_string(),
    }
}

/// Renders bytes as a Fennel vector literal.
fn byte_array(data: &[u8]) -> String {
    let inner: Vec<String> = data.iter().map(|byte| format!("0x{byte:02X}")).collect();
    format!("[{}]", inner.join(" "))
}

/// Import policy: the TPB we aim for, and the TPB we will not go below.
///
/// 96 is a conventional MIDI resolution and keeps the engine clock at 192 ticks
/// per second at 120 BPM, which is dense enough for sub-row offsets and cheap
/// enough for tick-granular macros. 24 is the default project resolution.
const TARGET_TPB: u32 = 96;
const MIN_TPB: u32 = 24;

fn gcd_u64(mut a: u64, mut b: u64) -> u64 {
    while b != 0 {
        let remainder = a % b;
        a = b;
        b = remainder;
    }
    a
}

/// Yields the divisors of `n` in ascending order.
fn divisors_ascending(n: u64) -> impl Iterator<Item = u64> {
    let mut small = Vec::new();
    let mut large = Vec::new();
    let mut d = 1u64;
    while d * d <= n {
        if n % d == 0 {
            small.push(d);
            if d != n / d {
                large.push(n / d);
            }
        }
        d += 1;
    }
    small.into_iter().chain(large.into_iter().rev())
}

/// Reduces a source TPB to a sane engine clock without disturbing the import.
///
/// The reduction is only taken when it is exact. Dividing the TPB by `k` is
/// lossless when `k` divides every event tick: an event's row is
/// `tick / row_ticks` and its offset is `tick % row_ticks`, and both scale by
/// `1/k`, so every event stays on the row it started on. That is the limit the
/// row grid imposes: normalisation never pushes an event off a row boundary.
/// When no such `k` reaches the target the TPB is reduced as far as the
/// constraint allows, and when nothing is reachable it is left untouched.
///
/// Returns the TPB to use and the factor by which every tick must be scaled.
fn normalise_tpb(source_tpb: u32, ticks: impl Iterator<Item = Ticks>) -> (u32, u64) {
    let mut g = u64::from(source_tpb);
    for tick in ticks {
        g = gcd_u64(g, tick);
        if g == 1 {
            return (source_tpb, 1);
        }
    }
    // `k` ranges over the divisors of the gcd, so `source_tpb / k` is always an
    // integer and the reduction is always exact.
    let mut within_target: Option<(u32, u64)> = None;
    let mut smallest: Option<(u32, u64)> = None;
    let mut k = 1u64;
    while k <= g {
        if g % k == 0 {
            let tpb = source_tpb / (k as u32);
            if tpb < MIN_TPB {
                break;
            }
            smallest = Some((tpb, k));
            if within_target.is_none() && tpb <= TARGET_TPB {
                within_target = Some((tpb, k));
            }
        }
        k += 1;
    }
    within_target.or(smallest).unwrap_or((source_tpb, 1))
}

/// Picks the ticks-per-row for an imported pattern.
///
/// Preference order:
/// 1. One tick per row when the whole file fits the row budget — lossless, and
///    every event lands on a row boundary.
/// 2. The finest divisor of `tpb` that both divides every event tick and fits
///    the budget, so events stay on row boundaries (`offset == 0`).
/// 3. The finest divisor of `tpb` that fits the budget, accepting sub-row
///    offsets rather than dropping events.
fn choose_tick_len(tpb: u32, ticks: &[Ticks]) -> u32 {
    let max_tick = ticks.iter().copied().max().unwrap_or(0);
    if (max_tick as usize + 1) <= MAX_ROWS {
        return 1;
    }
    let fits = |len: u64| ((max_tick / len) as usize) < MAX_ROWS;
    let mut g = u64::from(tpb);
    for tick in ticks {
        g = gcd_u64(g, *tick);
    }
    for len in divisors_ascending(g) {
        if fits(len) {
            return len as u32;
        }
    }
    for len in divisors_ascending(u64::from(tpb)) {
        if fits(len) {
            return len as u32;
        }
    }
    tpb.max(1)
}

fn bpm_from_micros(micros: u32) -> Option<Bpm> {
    if micros == 0 {
        return None;
    }
    let q8_8 = (60_000_000u64 * 256 / u64::from(micros)) as u32;
    Bpm::from_q8_8(q8_8)
}

fn channel_from_midi(channel: u4, message: MidiMessage) -> Event {
    let channel = channel.as_int();
    let message = match message {
        MidiMessage::NoteOff { key, vel } => ChannelMessage {
            kind: ChannelKind::NoteOff,
            channel: Some(channel),
            data1: Some(key.as_int()),
            data2: Some(vel.as_int()),
        },
        MidiMessage::NoteOn { key, vel } => ChannelMessage {
            kind: ChannelKind::NoteOn,
            channel: Some(channel),
            data1: Some(key.as_int()),
            data2: Some(vel.as_int()),
        },
        MidiMessage::Aftertouch { key, vel } => ChannelMessage {
            kind: ChannelKind::PolyAftertouch,
            channel: Some(channel),
            data1: Some(key.as_int()),
            data2: Some(vel.as_int()),
        },
        MidiMessage::Controller { controller, value } => ChannelMessage {
            kind: ChannelKind::ControlChange,
            channel: Some(channel),
            data1: Some(controller.as_int()),
            data2: Some(value.as_int()),
        },
        MidiMessage::ProgramChange { program } => ChannelMessage {
            kind: ChannelKind::ProgramChange,
            channel: Some(channel),
            data1: Some(program.as_int()),
            data2: None,
        },
        MidiMessage::ChannelAftertouch { vel } => ChannelMessage {
            kind: ChannelKind::ChannelAftertouch,
            channel: Some(channel),
            data1: Some(vel.as_int()),
            data2: None,
        },
        MidiMessage::PitchBend { bend } => {
            let value = bend.0.as_int();
            ChannelMessage {
                kind: ChannelKind::PitchBend,
                channel: Some(channel),
                data1: Some((value & 0x7F) as u8),
                data2: Some(((value >> 7) & 0x7F) as u8),
            }
        }
    };
    Event::Channel(message)
}

fn meta_from_midly(meta: &MetaMessage<'_>) -> Option<Event> {
    let meta = match meta {
        MetaMessage::TrackNumber(value) => match value {
            Some(number) => MetaEvent::SequenceNumber(*number),
            None => MetaEvent::Unknown {
                kind: 0x00,
                data: Vec::new(),
            },
        },
        MetaMessage::Text(bytes) => MetaEvent::text(TextKind::Text, bytes.to_vec()),
        MetaMessage::Copyright(bytes) => MetaEvent::text(TextKind::Copyright, bytes.to_vec()),
        MetaMessage::TrackName(bytes) => MetaEvent::text(TextKind::TrackName, bytes.to_vec()),
        MetaMessage::InstrumentName(bytes) => {
            MetaEvent::text(TextKind::InstrumentName, bytes.to_vec())
        }
        MetaMessage::Lyric(bytes) => MetaEvent::text(TextKind::Lyric, bytes.to_vec()),
        MetaMessage::Marker(bytes) => MetaEvent::text(TextKind::Marker, bytes.to_vec()),
        MetaMessage::CuePoint(bytes) => MetaEvent::text(TextKind::CuePoint, bytes.to_vec()),
        MetaMessage::ProgramName(bytes) => MetaEvent::text(TextKind::ProgramName, bytes.to_vec()),
        MetaMessage::DeviceName(bytes) => MetaEvent::text(TextKind::DeviceName, bytes.to_vec()),
        MetaMessage::MidiChannel(channel) => MetaEvent::ChannelPrefix(channel.as_int()),
        MetaMessage::MidiPort(port) => MetaEvent::Unknown {
            kind: 0x21,
            data: vec![port.as_int()],
        },
        MetaMessage::EndOfTrack => MetaEvent::EndOfTrack,
        MetaMessage::Tempo(tempo) => MetaEvent::Tempo(tempo.as_int()),
        MetaMessage::SmpteOffset(time) => {
            let code = match time.fps().as_int() {
                25 => 1u8,
                29 => 2,
                30 => 3,
                _ => 0,
            };
            MetaEvent::SmpteOffset(SmpteOffset([
                (code << 5) | (time.hour() & 0x1F),
                time.minute(),
                time.second(),
                time.frame(),
                time.subframe(),
            ]))
        }
        MetaMessage::TimeSignature(numerator, denominator, clocks, thirty_seconds) => {
            MetaEvent::TimeSignature(TimeSignature {
                numerator: *numerator,
                denominator_pow2: *denominator,
                clocks_per_click: *clocks,
                notated_32nds_per_quarter: *thirty_seconds,
            })
        }
        MetaMessage::KeySignature(sharps_flats, is_minor) => {
            MetaEvent::KeySignature(KeySignature {
                sharps_flats: *sharps_flats,
                is_minor: *is_minor,
            })
        }
        MetaMessage::SequencerSpecific(data) => MetaEvent::SequencerSpecific(data.to_vec()),
        MetaMessage::Unknown(kind, data) => MetaEvent::Unknown {
            kind: *kind,
            data: data.to_vec(),
        },
    };
    Some(Event::Meta(meta))
}

#[cfg(test)]
mod tests {
    use super::*;
    use mtrak_core::event::MacroCall;

    fn note(key: u8, channel: u8) -> Event {
        Event::Channel(ChannelMessage::with_data(
            ChannelKind::NoteOn,
            channel,
            key,
            Some(100),
        ))
    }

    fn note_call(key: u8, channel: u8) -> MacroCall {
        MacroCall::new(0x00, 0x90 | channel, key, 100)
    }

    /// Builds a macro factory from a project's authored modules.
    fn factory_for(project: &Project) -> Option<Box<dyn MacroFactory>> {
        use mtrak_engine::runtime::{MacroLimits, MacroRuntime, RuntimeMacroFactory};
        let runtime = MacroRuntime::new(MacroLimits::default()).ok()?;
        if let Some(source) = project.modules.get(&0) {
            runtime.run_setup(source).ok()?;
        }
        for (id, source) in &project.modules {
            if *id != 0 {
                runtime.set_module_source(*id, source);
            }
        }
        runtime.validate().ok()?;
        Some(Box::new(RuntimeMacroFactory::new(runtime)))
    }

    fn sample_project() -> Project {
        let mut composition = Composition::new();
        {
            let pattern = composition.pattern_mut(PatternId(0)).unwrap();
            pattern.resize_rows(8).unwrap();
            pattern.resize_tracks(2).unwrap();
            pattern.set_value(0, 0, Some(note_call(60, 0)));
            pattern.set_value(2, 0, Some(note_call(62, 0)));
            pattern.slot_mut(1, 0).unwrap().offset = 3;
            pattern.set_value(0, 1, Some(MacroCall::new(0x00, 0xB0, 7, 64)));
            pattern.set_value(3, 1, Some(MacroCall::new(0x41, 1, 2, 3)));
        }
        Project::new(composition)
    }

    #[test]
    fn project_save_and_load_round_trips_without_fallback_duplication() {
        let project = sample_project();
        let bytes = save_project(&project, None).unwrap();
        let loaded = load(&bytes).unwrap();
        assert!(loaded.was_project);
        // The rendered fallback must not appear as composition data.
        assert_eq!(
            loaded.project.composition.pattern_ids(),
            project.composition.pattern_ids()
        );
        let original = project.composition.pattern(PatternId(0)).unwrap();
        let restored = loaded.project.composition.pattern(PatternId(0)).unwrap();
        assert_eq!(original.row_count(), restored.row_count());
        assert_eq!(original.track_count(), restored.track_count());
        assert_eq!(restored.slot(0, 0).unwrap().value, Some(note_call(60, 0)));
        assert_eq!(restored.slot(1, 0).unwrap().offset, 3);
        assert_eq!(
            restored.slot(0, 1).unwrap().value,
            Some(MacroCall::new(0x00, 0xB0, 7, 64))
        );
    }

    #[test]
    fn standard_export_has_no_metadata_and_renders_macros() {
        let mut composition = Composition::new();
        let child = composition.create_pattern(4).unwrap();
        {
            let pattern = composition.pattern_mut(PatternId(0)).unwrap();
            pattern.resize_rows(2).unwrap();
            pattern.set_value(0, 0, Some(note_call(60, 0)));
            pattern.set_value(
                1,
                0,
                Some(MacroCall::new(
                    mtrak_core::macros::BUILTIN_TRIGGER,
                    child.value(),
                    0,
                    0,
                )),
            );
        }
        {
            let pattern = composition.pattern_mut(child).unwrap();
            pattern.resize_rows(1).unwrap();
            pattern.set_value(0, 0, Some(note_call(72, 0)));
        }
        let bytes = export_standard(&composition, None).unwrap();
        let smf = Smf::parse(&bytes).unwrap();
        // No sequencer-specific metadata anywhere.
        let mut has_metadata = false;
        for track in &smf.tracks {
            for event in track {
                if let TrackEventKind::Meta(MetaMessage::SequencerSpecific(data)) = event.kind {
                    if parse_project_chunk(data).is_some() {
                        has_metadata = true;
                    }
                }
            }
        }
        assert!(!has_metadata);
        // The trigger macro is rendered into an ordinary note.
        let mut keys = Vec::new();
        for track in &smf.tracks {
            for event in track {
                if let TrackEventKind::Midi {
                    message: MidiMessage::NoteOn { key, .. },
                    ..
                } = event.kind
                {
                    keys.push(key.as_int());
                }
            }
        }
        assert!(keys.contains(&60));
        assert!(keys.contains(&72));
    }

    #[test]
    fn import_preserves_timing_and_splits_colliding_tracks() {
        // Build a standard SMF with two simultaneous notes in separate tracks
        // and an off-grid note using raw tick 5.
        let ppq = 24u16;
        let mut audio: Vec<(Ticks, Event)> = vec![
            (0, note(60, 0)),
            (0, note(64, 1)),
            (5, note(67, 0)),
            (24, Event::Meta(MetaEvent::Tempo(500_000))),
        ];
        audio.sort_by_key(|(tick, _)| *tick);
        let bytes = write_smf(ppq, &[audio]).unwrap();

        let loaded = load(&bytes).unwrap();
        assert!(!loaded.was_project);
        let composition = &loaded.project.composition;
        assert_eq!(composition.tpb(), 24);
        // Import must not silently quantize: re-render and compare ticks.
        let rendered = render_events(composition, factory_for(&loaded.project));
        let mut ticks: Vec<(Ticks, Event)> = rendered
            .into_iter()
            .filter(|t| !matches!(t.event, Event::Meta(MetaEvent::EndOfTrack)))
            .map(|t| (t.tick, t.event))
            .collect();
        ticks.sort_by_key(|(tick, _)| *tick);
        let mut expected: Vec<(Ticks, Event)> = vec![
            (0, note(60, 0)),
            (0, note(64, 1)),
            (5, note(67, 0)),
            (24, Event::Meta(MetaEvent::Tempo(500_000))),
        ];
        expected.sort_by_key(|(tick, _)| *tick);
        assert_eq!(ticks, expected);
        assert_eq!(composition.pattern(PatternId(0)).unwrap().lpb(), 24);
        assert_eq!(composition.pattern(PatternId(0)).unwrap().track_count(), 2);
    }

    #[test]
    fn normalise_tpb_prefers_the_target_resolution() {
        // 480 -> 96 by dividing by 5: five ticks in, one tick out.
        assert_eq!(normalise_tpb(480, [0, 120, 480].into_iter()), (96, 5));
        assert_eq!(normalise_tpb(960, [0, 960].into_iter()), (96, 10));
        // Tick 7 shares no factor with 480, so nothing is reachable.
        assert_eq!(normalise_tpb(480, [0, 7].into_iter()), (480, 1));
        // Already at or below the target: leave it alone.
        assert_eq!(normalise_tpb(24, [0, 6].into_iter()), (24, 1));
    }

    #[test]
    fn high_tpb_is_reduced_without_moving_events() {
        // A 480 PPQ file whose events sit on 16th-note and beat boundaries.
        let audio: Vec<(Ticks, Event)> =
            vec![(0, note(60, 0)), (120, note(62, 0)), (480, note(64, 0))];
        let bytes = write_smf(480, &[audio]).unwrap();
        let loaded = load(&bytes).unwrap();
        let composition = &loaded.project.composition;
        assert_eq!(composition.tpb(), 96, "480 divides down to 96");
        // Every event must still land on a row boundary.
        let pattern = composition.pattern(PatternId(0)).unwrap();
        assert!(
            pattern.iter_slots().all(|(_, _, slot)| slot.offset == 0),
            "the row grid must capture every event without offsets"
        );
        // Musical positions are unchanged: 0, a quarter beat and one beat.
        let positions: Vec<f64> = render_events(composition, None)
            .iter()
            .filter(|timed| matches!(timed.event, Event::Channel(_)))
            .map(|timed| timed.tick as f64 / f64::from(composition.tpb()))
            .collect();
        assert_eq!(positions, vec![0.0, 0.25, 1.0]);
    }

    #[test]
    fn tpb_is_left_alone_when_reduction_would_move_events() {
        // Tick 7 shares no factor with 480, so any reduction would move the
        // event off its row. The import must keep the file's resolution.
        let audio: Vec<(Ticks, Event)> = vec![(0, note(60, 0)), (7, note(62, 0))];
        let bytes = write_smf(480, &[audio]).unwrap();
        let loaded = load(&bytes).unwrap();
        assert_eq!(loaded.project.composition.tpb(), 480);
    }

    #[test]
    fn tpb_reduces_as_far_as_the_row_grid_allows() {
        // gcd(480, 2) is 2, so only 480 and 240 are reachable resolutions.
        // Neither meets the 96 target, so the import takes the smaller one.
        let audio: Vec<(Ticks, Event)> = vec![(0, note(60, 0)), (2, note(62, 0))];
        let bytes = write_smf(480, &[audio]).unwrap();
        let loaded = load(&bytes).unwrap();
        assert_eq!(loaded.project.composition.tpb(), 240);
    }

    #[test]
    fn project_round_trip_preserves_the_seed() {
        let mut project = sample_project();
        project.composition.set_seed(0xDEAD_BEEF_1234_5678);
        let bytes = save_project(&project, None).unwrap();
        let loaded = load(&bytes).unwrap();
        assert!(loaded.was_project);
        assert_eq!(
            loaded.project.composition.seed(),
            0xDEAD_BEEF_1234_5678,
            "the seed must survive a project save/load"
        );
    }

    #[test]
    fn render_is_deterministic_for_a_fixed_seed() {
        use mtrak_engine::runtime::{MacroLimits, MacroRuntime, RuntimeMacroFactory};

        let mut composition = Composition::new();
        composition.set_seed(4242);
        {
            let pattern = composition.pattern_mut(PatternId(0)).unwrap();
            pattern.resize_rows(4).unwrap();
            pattern.set_value(0, 0, Some(MacroCall::new(0x40, 0, 0, 0)));
        }
        let runtime = MacroRuntime::new(MacroLimits::default()).unwrap();
        runtime
            .load_module(
                0x40,
                r#"
                (fn run [ctx arg1 arg2 arg3]
                  (for [_ 1 6]
                    (emit 0x90 (math.random 0 127) 100)))
                "#,
            )
            .unwrap();

        let render = |composition: &Composition| {
            let factory = Box::new(RuntimeMacroFactory::new(runtime.clone()));
            render_events(composition, Some(factory))
        };

        let first = render(&composition);
        let second = render(&composition);
        assert!(!first.is_empty());
        assert_eq!(first, second, "a fixed seed must render identically");

        let mut other = composition.clone();
        other.set_seed(9999);
        let third = render(&other);
        assert_ne!(first, third, "a different seed must change the render");
    }

    #[test]
    fn strict_import_rejects_malformed_containers() {
        // Missing MThd.
        assert!(load(b"not a midi file").is_err());
        // Truncated track body.
        let mut good = write_smf(24, &[vec![(0, note(60, 0))]]).unwrap();
        good.truncate(good.len() - 2);
        assert!(load(&good).is_err());
        // Bad header length.
        let mut bad_header = write_smf(24, &[vec![(0, note(60, 0))]]).unwrap();
        bad_header[7] = 8;
        assert!(load(&bad_header).is_err());
    }

    #[test]
    fn wire_events_without_a_file_representation_fail_loudly() {
        let track = vec![(0u64, Event::Wire(vec![0xF8]))];
        let error = write_smf(24, &[track]).unwrap_err().to_string();
        assert!(error.contains("tick 0"), "{error}");
        assert!(error.contains("not representable"), "{error}");
    }

    #[test]
    fn smf_escape_events_are_preserved_on_import() {
        let escape = Event::SmfEscape(vec![0x01, 0x02]);
        let bytes = write_smf(24, &[vec![(0, escape.clone())]]).unwrap();
        let loaded = load(&bytes).unwrap();
        // The Escape does not fit three bytes, so it becomes a `0x40` call and
        // the import authors a dispatcher module for it.
        let restored = loaded.project.composition.pattern(PatternId(0)).unwrap();
        assert!(
            restored
                .iter_slots()
                .any(|(_, _, slot)| slot.value == Some(MacroCall::new(0x40, 0, 0, 0))),
            "the Escape must become a dispatcher call"
        );
        assert!(loaded.project.modules.contains_key(&0x40));
        let rendered = render_events(&loaded.project.composition, factory_for(&loaded.project));
        assert!(
            rendered.iter().any(|timed| timed.event == escape),
            "rendering must reproduce the Escape event"
        );
    }

    #[test]
    fn round_trip_playback_equivalence() {
        let bytes = export_standard(&sample_project().composition, None).unwrap();
        let imported = load(&bytes).unwrap();
        let reexported = export_standard(&imported.project.composition, None).unwrap();

        let collect = |bytes: &[u8]| -> Vec<(Ticks, Event)> {
            let smf = Smf::parse(bytes).unwrap();
            let mut out = Vec::new();
            for track in &smf.tracks {
                let mut tick = 0u64;
                for event in track {
                    tick += u64::from(event.delta.as_int());
                    match &event.kind {
                        TrackEventKind::Midi { channel, message } => {
                            out.push((tick, channel_from_midi(*channel, *message)));
                        }
                        TrackEventKind::Meta(MetaMessage::Tempo(t)) => {
                            out.push((tick, Event::Meta(MetaEvent::Tempo(t.as_int()))));
                        }
                        _ => {}
                    }
                }
            }
            out.sort_by_key(|(tick, _)| *tick);
            out
        };
        assert_eq!(collect(&bytes), collect(&reexported));
    }

    #[test]
    fn import_converts_short_messages_to_module_zero_calls() {
        let audio: Vec<(Ticks, Event)> = vec![
            (0, note(60, 3)),
            (
                0,
                Event::Channel(ChannelMessage::with_data(
                    ChannelKind::ProgramChange,
                    0,
                    12,
                    None,
                )),
            ),
        ];
        let bytes = write_smf(24, &[audio]).unwrap();
        let loaded = load(&bytes).unwrap();
        let pattern = loaded.project.composition.pattern(PatternId(0)).unwrap();
        let mut calls: Vec<MacroCall> = pattern
            .iter_slots()
            .filter_map(|(_, _, slot)| slot.value)
            .collect();
        calls.sort_by_key(|call| call.bytes());
        assert!(calls.contains(&MacroCall::new(0x00, 0x93, 60, 100)));
        // Program change pads its unused third argument with zero.
        assert!(calls.contains(&MacroCall::new(0x00, 0xC0, 12, 0)));
    }

    #[test]
    fn import_deduplicates_identical_long_payloads() {
        let payload = vec![0x7D, 0x01, 0x02, 0x03];
        let audio: Vec<(Ticks, Event)> = vec![
            (0, Event::SysEx(payload.clone())),
            (12, Event::SysEx(payload.clone())),
            (24, Event::SysEx(vec![0x7D, 0x09])),
        ];
        let bytes = write_smf(24, &[audio]).unwrap();
        let loaded = load(&bytes).unwrap();
        let pattern = loaded.project.composition.pattern(PatternId(0)).unwrap();
        let ids: Vec<u8> = pattern
            .iter_slots()
            .filter_map(|(_, _, slot)| slot.value)
            .filter(|call| call.id == 0x40)
            .map(|call| call.arg1)
            .collect();
        // Two identical payloads share one ID; the distinct one gets the next.
        assert_eq!(ids.len(), 3);
        assert_eq!(ids[0], ids[1]);
        assert_ne!(ids[0], ids[2]);
        let source = loaded.project.modules.get(&0x40).expect("dispatcher");
        assert!(source.contains("match arg1"), "{source}");
        assert!(source.contains("emit-sysex"), "{source}");
    }

    #[test]
    fn import_rejects_more_than_256_distinct_long_payloads() {
        let audio: Vec<(Ticks, Event)> = (0..257u32)
            .map(|i| {
                (
                    u64::from(i),
                    Event::SysEx(vec![0x7D, (i & 0x7F) as u8, (i >> 7) as u8]),
                )
            })
            .collect();
        let bytes = write_smf(480, &[audio]).unwrap();
        let error = load(&bytes).unwrap_err().to_string();
        assert!(error.contains("distinct long events"), "{error}");
    }

    /// A playback sink that records both streams.
    #[derive(Default)]
    struct RecordingSink {
        events: Vec<TimedEvent>,
        voices: Vec<TimedVoice>,
    }

    impl Sink for RecordingSink {
        fn event(&mut self, event: TimedEvent) -> Result<(), RenderError> {
            self.events.push(event);
            Ok(())
        }
        fn voice(&mut self, voice: TimedVoice) -> Result<(), RenderError> {
            self.voices.push(voice);
            Ok(())
        }
    }

    #[test]
    fn standard_export_omits_internal_voice_commands() {
        let mut composition = Composition::new();
        {
            let pattern = composition.pattern_mut(PatternId(0)).unwrap();
            pattern.resize_rows(2).unwrap();
            // Built-in 0x03 starts an internal voice and emits no MIDI.
            pattern.set_value(0, 0, Some(MacroCall::new(0x03, 60, 100, 0)));
        }
        // No external events are rendered...
        assert!(render_events(&composition, None).is_empty());
        // ...and the standard export writes no channel messages.
        let bytes = export_standard(&composition, None).unwrap();
        let smf = Smf::parse(&bytes).unwrap();
        let has_channel = smf
            .tracks
            .iter()
            .flatten()
            .any(|event| matches!(event.kind, TrackEventKind::Midi { .. }));
        assert!(!has_channel);
    }

    #[test]
    fn playback_and_export_share_the_pipeline() {
        let mut composition = Composition::new();
        {
            let pattern = composition.pattern_mut(PatternId(0)).unwrap();
            pattern.resize_rows(4).unwrap();
            pattern.set_value(0, 0, Some(note_call(60, 0)));
            pattern.set_value(1, 0, Some(MacroCall::new(0x03, 64, 100, 0)));
        }
        let exported = render_events(&composition, None);

        // The same pipeline with a recording sink (the playback side).
        let mut engine = Engine::new(composition.clone());
        assert!(engine.start(composition.selected_main()));
        let mut renderer = Renderer::new(engine, DEFAULT_SAMPLE_RATE);
        renderer.render_all();
        let mut sink = RecordingSink::default();
        renderer.drive(&mut sink).unwrap();

        // External MIDI matches the export exactly...
        assert_eq!(sink.events, exported);
        assert_eq!(sink.events.len(), 1);
        // ...while the internal voice plays back and is dropped by export.
        assert_eq!(sink.voices.len(), 1);
    }
}
