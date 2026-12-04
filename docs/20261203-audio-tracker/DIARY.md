# Implementation diary

## Purpose

This file is the append-only, timestamped log of completed implementation
work. Earlier entries must never be edited. Pending work is maintained in one
`HANDOFF` section at the end of the file and updated before every context
flush. Ordered work belongs in `PHASES.md`, and durable design choices belong
in `DECISIONS.md`.

## 2026-12-04 — Phase 1 complete: fixed-point sample timeline

Crates: `mtrak-core`.

- Added `mtrak_core::audio` with `AudioFrame(u64)` and `SamplePos`, an absolute
  fractional sample position stored as fixed-point `i128` with a 32-bit
  fraction (D1). `SamplePos` supports construction from frames, saturating
  add/sub, comparison, and a single round-to-frame operation.
- Added `TimeSpec`/`TimeUnit`, the unit-tagged value behind `seconds`, `beats`,
  and `ticks`, stored as fixed-point so a fractional spec is exact once
  captured.
- Added `SampleTimeline`, which turns musical ticks and time specs into
  `SamplePos` values. `position_at` integrates the tempo map in exact integer
  arithmetic; `duration` converts a spec relative to a voice's activation,
  using the sample rate for seconds and the tempo/TPB at the activation tick
  for beats and ticks.
- Added `TempoMap::weighted_micros`, an exact (division-free) tick-microsecond
  integral so the sample conversion rounds exactly once.
- 12 new tests cover rounding, origin, beat/seconds/ticks conversion, tempo
  changes, activation-time capture, and zero-rate/TPB rejection.

Proof: `cargo test -p mtrak-core` (54 passed).

## 2026-12-04 — Phase 2 complete: audio configuration and fail-stop resources

Crates: `mtrak-core`.

- Added `mtrak_core::audio::config` with `AudioConfig { lookahead_ms, buffers,
  queue }` and the defaults `20` / `256` / `4096` (D2).
- Added `AudioResource` (Lookahead/Buffers/Queue), which carries each resource's
  accepted range, command-line option, and colon command in one place.
- Added shared parsing (`parse_value`), get/set (`AudioConfig::get`/`set`/
  `set_text`), formatting, and `AudioConfigError` for the `--audio-*` and
  `:audio-*` surfaces.
- Added `ResourceExhausted`, the fail-stop report that names the limit and both
  ways to raise it.
- 8 new tests cover defaults, get/set, zero rejection, range rejection, parsing,
  round-tripping, the stable names, and the exhaustion diagnostic.

Proof: `cargo test -p mtrak-core` (62 passed).

## 2026-12-04 — Phase 3 complete: DSP primitives and IR compiler

Crates: `mtrak-dsp` (new).

- Added the `mtrak-dsp` crate. `graph.rs` records the low-level primitives —
  `constant`, `input`, `seconds`/`beats`/`ticks`, `sine`, `adsr`, and `mul` —
  over the explicit scalar/mono/stereo signal types plus the non-audio time
  category (D3). Each primitive infers its result type and rejects an
  incompatible connection immediately.
- `compile.rs` lowers a recorded graph into a compact IR: topological order,
  folded scalar/time parameter programs, deduplicated parameters, ADSR range
  validation, per-voice state-word layout, and liveness-based scratch-buffer
  reuse (D4). Mono values occupy one buffer and stereo two; every instruction
  fully overwrites its output, so reuse never needs clearing.
- The graph vocabulary and its user-facing verification are still destined for
  the Fennel DSP library (D10). The Rust builder keeps type *inference* because
  IR buffer allocation needs it, and the compiler re-checks connections as
  defence in depth; the DSL surface, range checks, schema assembly, and
  messages land in Phase 8.
- 15 tests cover construction, helper composition, scalar/mono/stereo type
  checks, constant folding, input-dependent scalar programs, ADSR rejection,
  IR lowering, buffer reuse, stereo output, and output liveness.

Proof: `cargo test -p mtrak-dsp` (15 passed); `cargo check --workspace` clean.

## 2026-12-04 — Node dispatch refactor (Phase 3 refinement)

Crates: `mtrak-dsp`.

Before building Phase 4 on top of the Phase 3 enums, the DSP nodes were moved
to a trait/registry design so a new node is added without touching a central
switch:

- `registry::NodeKind` describes a node kind: its name, arity, `infer` (type
  rules) and `lower` (to a scalar program or an `ExecOp`). `Registry` maps
  names to kinds, and `GraphBuilder` records nodes as `(Arc<dyn NodeKind>,
  operands, payload)`.
- `ir::ExecOp` is the runtime half: `output_type`, `state_words`, an optional
  `voice_frames`, and `process`. `nodes::standard_registry` registers `const`,
  `input`, `seconds`/`beats`/`ticks`, `sine`, `adsr`, and `mul`.
- The compiler dispatches through `NodeKind::lower` and `ExecOp`, and the
  interpreter calls `ExecOp::process`; neither matches on an enum.
- ADSR range validation moved into `AdsrKind::lower`. Intermediate scalar nodes
  are inlined and only become a parameter when an audio instruction consumes
  them, so literal folding still yields a single parameter.

Proof: `cargo test -p mtrak-dsp` (33 passed).

## 2026-12-04 — Phase 4 complete: interpreter, voices, and mixer

Crates: `mtrak-dsp`.

- `arena::Scratch` is a preallocated mono channel arena with disjoint
  `read_write` borrowing, so block execution never allocates.
- `voice::Voice` evaluates the graph's scalar/time parameters once at
  activation (time specs converted to frames through `SampleTimeline`), then
  renders the compiled graph in blocks at an activation offset without
  splitting the quantum. A voice completes after its derived fixed envelope
  duration; a graph with no bounding op is an unbounded drone. It also
  accumulates squared stereo energy and reduces it to a previous-quantum RMS
  for the `:quietest` policy.
- `mixer::Mixer` sums voices into a stereo master with fixed headroom, mono
  duplication, direct stereo mixing, and an emergency `[-1.0, 1.0]` clamp.
- Tests cover sine frequency, ADSR stages, voice completion, activation
  offsets, `mul` scaling, RMS reduction, arena borrowing, and stereo mixing.

Proof: `cargo test -p mtrak-dsp` (33 passed); `cargo check --workspace` clean.

## 2026-12-04 — Phase 5 complete: polyphony and voice stealing

Crates: `mtrak-dsp`.

- `poly::Poly` is a fixed-size pool of `n` voices over one compiled graph
  (D6). `StealingMode` is `Oldest`, `Quietest`, or `Reject`, parsed from
  `:oldest`/`:quietest`/`:reject`.
- A start fills a free or finished slot first; when the pool is busy,
  `:oldest` replaces the lowest-sequence voice, `:quietest` replaces the
  lowest previous-quantum-RMS voice (ties broken by oldest first), and
  `:reject` returns `Rejected` without error.
- `render_quantum` renders every active voice over one quantum, honoring each
  voice's activation offset and derived duration, mixes it into the master, and
  reduces RMS once per quantum.
- Tests cover pool fill and rejection, oldest/quietest stealing, equal-RMS
  tie-breaking, mid-quantum activation offsets, finished-voice slot reuse, and
  mode-name parsing.

Proof: `cargo test -p mtrak-dsp` (40 passed).

## 2026-12-04 — Phase 6 complete: commands, queue, and runtime publication

Crates: `mtrak-dsp`.

- Added the `runtime` module (decision D16). `GraphHandle { version, id }`
  identifies a graph in a runtime version.
- `VoiceCommand` is a compact fixed-slot command (`MAX_INPUTS` values) and
  `MidiCommand` carries raw live-MIDI bytes (`MAX_MIDI_BYTES`); `Command`
  unites them and `TimedCommand` adds an absolute `AudioFrame` timestamp.
- `command_queue(capacity)` returns a `CommandSender`/`CommandReceiver` pair
  over `rtrb`, a real-time-safe single-producer/single-consumer ring buffer
  (D7). It is lock-free and allocation-free after construction, preserves FIFO
  order, and reports `AudioResource::Queue` exhaustion naming `:audio-queue`.
- `Runtime` owns a version's compiled graphs and one scratch arena sized to the
  largest graph and zeroed at construction. `RuntimeManager` publishes through
  an `ArcSwapOption` (D8), checks the `--audio-buffers` budget before replacing
  anything, retires the previous version, and reclaims a retired version only
  once no external `Arc` references it.
- Added `rtrb` and `arc-swap` as dependencies because the crate forbids
  `unsafe`, so a safe RT queue and lock-free publication are needed.
- Tests cover input-slot mapping, MIDI round-tripping, FIFO ordering, queue
  exhaustion, peek, arena sizing/zeroing, budget rejection without replacement,
  old/new coexistence, and reference-deferred reclamation.

Proof: `cargo test -p mtrak-dsp` (52 passed); `cargo check --workspace` clean.

## 2026-12-04 — Phase 7 complete: abstract clock and incremental renderer

Crates: `mtrak-engine`, `mtrak-midi-io`.

- Added `mtrak_engine::render` (decision D9). `Clock` is the audio clock trait
  (`now_frames`, `quantum`); `VirtualClock` is the deterministic offline clock.
- `effective_lookahead(lookahead_ms, sample_rate, quantum)` rounds the lookahead
  up to a whole quantum and never below one quantum.
- `Renderer` wraps an `Engine` and renders incrementally: `advance` extends the
  window to `now + lookahead`, stepping the scheduler one tick at a time (so no
  tick is skipped) and converting ticks to frames through the engine's evolving
  tempo map. `render_all` renders a whole composition for export.
- A clock that has advanced past the rendered horizon latches
  `RenderError::Underrun`, the fail-stop scheduling-underrun diagnostic.
- `Engine` gained `is_idle` and `take_output`; `smf::render_events` now drives
  the `Renderer` on the virtual clock, so export behaviour is unchanged.
- Tests cover lookahead rounding, contiguous tick processing, underrun
  detection, whole-song equivalence with a direct engine run, and draining
  incremental events exactly once.

Proof: `cargo test -p mtrak-engine -p mtrak-midi-io` (77 + 22 passed).

## 2026-12-04 — Phase 8 complete: Fennel DSP library and graph language

Crates: `mtrak-engine`, `mtrak-core`.

- `mtrak-engine` now depends on `mtrak-dsp`. `MacroAction::Voice(VoiceCommand)`
  and `MacroCtx::voice` let a macro start an internal voice; the engine collects
  these as `TimedVoice { tick, command }`, separate from external MIDI events.
- `mtrak_engine::dsp` owns `DspContext`: the graph builder, the compiled
  `GraphSpec`s (`Single` or `Poly`), the load/runtime context flag, and `voice`
  validation against a graph's declared input schema (unknown and missing keys
  are errors). `GraphSpec` reports its pool size and stealing mode.
- The runtime injects a low-level `dsp` table of primitives; nodes and graphs
  cross the Lua boundary as opaque tagged tables (`{__node=..}` / `{__graph=..}`)
  so a literal number is never confused with a node handle. The user-facing
  vocabulary is the embedded Fennel library `dsp_library.fnl`, which is compiled
  by the Fennel compiler and injected into every module env: `input`, `seconds`,
  `beats`, `ticks`, `sine`, `adsr`, `mul`, `graph`, `poly`, `voice`, and
  `midi->hz`, plus number-to-literal coercion.
- Graph construction is allowed only while a module is loaded; a constructor
  called from `run` raises a visible runtime error and produces a diagnostic.
- Built-in `0x03` (`crates/mtrak-core/src/builtins/03.fnl`) defines the sine
  voice, wraps it in an eight-voice `:oldest` pool, converts note to Hz and
  velocity to amplitude, and rejects out-of-range MIDI arguments.
- Tests cover graph construction/compilation, invalid-context rejection, poly
  wrapping, schema validation, the `0x03` voice end-to-end, out-of-range note
  rejection, and a user module that builds a graph.

Proof: `cargo test -p mtrak-engine` (87 passed); `cargo test --workspace`,
`cargo clippy --workspace --all-targets -- -D warnings` clean.

## 2026-12-04 — Phase 8 refinement: every graph is triggerable (D17)

Crates: `mtrak-engine`.

- Unified `dsp::GraphSpec` into a struct `{ inner, voices, mode }`. A bare
  `graph` is `GraphSpec::single` = one voice, `:oldest` (a retriggering
  monophonic synth); `poly n mode` is `GraphSpec::poly`. `compiled`, `voices`,
  and `mode` are the runtime materialization inputs, so it needs no special
  case for the monophonic form.
- `DspContext::voice` now accepts any graph, so `(voice mono {...})` works
  without a `poly` wrapper. Removed `DspError::NotPolyphonic` and the unused
  `DspError::BadInput`.
- Tests: a bare graph reports one voice and `:oldest`; `voice` accepts a bare
  graph; and an end-to-end test runs a user module whose `run` triggers a bare
  monophonic graph.

Proof: `cargo test -p mtrak-engine` (88 passed).

## 2026-12-04 — Phase 9 complete: one pipeline, two sinks

Crates: `mtrak-engine`, `mtrak-midi-io`.

- `TimedEvent` and `TimedVoice` now carry a shared emission `seq`, so the two
  streams can be merged back into one deterministic command order — a voice and
  an event at the same tick keep the order the macro produced them (D7).
- `Renderer` collects both streams, and `drive(sink)` feeds a `Sink` the merged
  stream. `Sink` is the one boundary playback and export differ at: `event` and
  `voice`. `RenderError` gained `Resource(ResourceExhausted)` and `Sink(String)`.
- `smf::render_events` now drives the shared pipeline through an `ExportSink`
  that keeps external MIDI events and silently ignores voice commands (D12).
  Project metadata still persists only macro calls and Fennel source; load
  rebuilds the runtime and graphs from source.
- Tests: the recording sink sees `[event, voice]` in emission order; the export
  sink drops the voice; a `0x03`-only composition renders no events and its
  standard export contains no channel messages; and playback and
  `render_events` produce identical external MIDI while playback also has the
  voice.

Proof: `cargo test -p mtrak-engine -p mtrak-midi-io` (90 + 24 passed); full
workspace green.

## 2026-12-04 — Phase 10 complete: output boundary, fake backend, process callback

Crates: `mtrak-output` (new), `mtrak-dsp`, `mtrak-core`, `mtrak-engine`.

- Moved the pool descriptor into `mtrak-dsp`: `GraphRuntime { graph, voices,
  mode }`, and `Runtime` is now an immutable, shareable spec of graphs + pool
  descriptors (no arena). `RuntimeManager` budget is derived from it.
- Made voice starts allocation-free: `Poly` preallocates one `Voice` per slot
  (`Voice::empty`), and `Voice::reset_from_inputs` re-evaluates parameters and
  clears state in place. `Poly::start(inputs, timeline, offset)`.
- `VoiceCommand` now carries the activation `tempo_micros`, so beats/ticks
  durations are captured against the tempo the playback thread scheduled the
  voice with. Added `TempoMap::set_single` and `SampleTimeline::set_single_tempo`
  (both allocation-free) for the audio thread to retune per voice.
- New crate `mtrak-output`: the `OutputNode`/`FakeClock` backend boundary, the
  `MidiPort` trait with `RecordingMidi`/`NullMidi`, an atomic `Faults` record,
  the allocation-free `AudioEngine::process`, and the `FakeBackend`.
- `process` clears the master, applies due commands at their frame offsets
  (voices start at the offset, MIDI writes at the offset), renders and mixes
  every pool, and clamps. A command beyond the quantum is deferred; an unknown
  or mismatched graph raises a fault.
- Tests cover voice offsets, MIDI offsets, deferred commands, mono duplication
  and headroom, unknown-graph faults, and a zero-allocation check via the
  `allocation-counter` global allocator.

Proof: `cargo test -p mtrak-output` (6 passed); full workspace and clippy green.

Deferred to Phase 12: the audio engine adopts a single runtime version for now
(a command for another version raises `UnknownGraph`); multi-version voice
retention and control-side reclamation, plus the playback-layer tick→frame
conversion and queue filling, arrive with the reload wiring.

## 2026-12-04 — Phase 11 complete (audio node): native PipeWire backend

Crates: `mtrak-output`.

- Added the `pipewire` feature (default on) and `pipewire_backend`: a native
  audio output stream (F32LE stereo, `FL`/`FR`) whose real-time process callback
  writes straight into the PipeWire buffer by driving `AudioEngine::process`.
  The node stays connected and silent while playback is stopped.
- Fault handling (D14): a stream `Error` state publishes `Fault::Disconnected`;
  a rate change received after streaming publishes `Fault::Renegotiated`;
  failing to reach PipeWire returns `OutputError::Unavailable`.
- Added `FailingMidi` and mapped MIDI errors to faults: `MidiError::Overflow`
  raises `Fault::MidiOverflow`, other send errors raise `Fault::MidiOutput`.
  `Faults` now has tests for the bitfield and messages.

Proof: `cargo test -p mtrak-output` (9 passed); full workspace and clippy green.

**Known gap:** the native **PipeWire MIDI output stream is not implemented.**
The `libspa` crate exposes `MediaSubtype::Midi` but no SPA control-midi pod
helper, so writing a correct MIDI stream is a substantial, hardware-only path.
External MIDI still flows through the `MidiPort` boundary (a real port is `!
allocating`, a test double records); routing it onto a PipeWire MIDI stream is
recorded here as the remaining piece of D14. The audio node itself is exercised
manually against the running daemon; the automated tests stay
hardware-independent per the milestone.

## 2026-12-04 — Phase 12 partial: CLI flags, `:audio-*` commands, playback layer

Crates: `mtrak-engine`, `mtrak-tui`, `mtrak`.

- Added the playback layer `mtrak_engine::playback::Playback`: given a clock and
  lookahead it renders ahead through the `Renderer`, converts each item's tick
  to an absolute frame (new `Renderer::frame_at` / `FrameSink` /
  `drive_framed`), and fills the command queue. Underrun and queue exhaustion
  surface as `RenderError` fail-stops.
- `MacroRuntime::runtime(version)` stamps a version and returns a publishable
  `mtrak_dsp::Runtime` from the current graphs.
- `mtrak` gained `--audio-lookahead-ms`, `--audio-buffers`, and `--audio-queue`,
  parsed and validated into an `AudioConfig` and installed on the app; `--help`
  documents them.
- `mtrak-tui` gained the `:audio-lookahead` / `:audio-buffers` / `:audio-queue`
  commands: they report the current value and set a new one, reusing the shared
  parser so out-of-range values are rejected.
- Tests cover the playback queue (frame timestamps and emission order), CLI
  parsing and rejection, and `:audio-*` parsing and rejection.

Proof: full workspace green; `clippy -D warnings` clean.

**Deferred (still Phase 12):** the app still plays through the existing
`OutputManager`/`mtrak-midi` path. The remaining work is to replace `App`'s
playback with the `Playback` loop + `AudioEngine` + `CommandSender`, publish a
new `Runtime` on load and `F5` (adopting at a scheduler boundary and keeping old
voices on their version), stop playback on the invalid-context/runtime-misuse
diagnostic (the fail-stop hook), build the PipeWire node at startup, and retire
`mtrak-midi`. Also still open from Phase 11: the native PipeWire MIDI stream.
The `--audio-*`/`:audio-*` surface, the playback layer, and the publication
helper they build on are all in place and tested.

## 2026-12-04 — Phase 13: docs and full verification

Crates: workspace, docs.

- README now documents the two new crates, the `--audio-*` / `:audio-*` surface,
  and the fail-stop policy.
- The full gate passes: `cargo fmt --all -- --check`,
  `cargo clippy --workspace --all-targets -- -D warnings`, and
  `cargo test --workspace` (544 tests across 20 binaries), including the
  zero-allocation audio-path test and the shared-pipeline/export tests.

### PLAN §10 reconciliation

Covered by tests today: graph construction/lowering/type checking/buffer reuse;
scalar folding and per-voice scalar evaluation; seconds/beats/ticks → frames;
block processing with activation/completion offsets; mono duplication and the
stereo mixer; polyphony with oldest/quietest/reject and RMS tie-breaking;
built-in `0x03` note/velocity validation and internal-vs-external separation;
shared command ordering; lookahead rounding, incremental rendering, contiguous
ticks, and underrun detection; command/buffer-budget exhaustion diagnostics;
runtime-version arenas, publication, old/new coexistence, and
reference-deferred reclamation; and project save/load from source only plus
standard export omitting internal voices.

Not yet covered: the app-level wiring (playback through the audio runtime,
`F5` adopt/reload, fail-stop stop-playback, retiring `mtrak-midi`), the native
PipeWire MIDI output stream, and the PipeWire renegotiation/disconnect paths
against a live daemon (the fault record itself is tested).

## 2026-12-04 — Phase 12 complete: the application plays through the audio runtime

Crates: `mtrak-output`, `mtrak-engine`, `mtrak-tui`, `mtrak`.

- `mtrak-output` gained the control-side boundary. `AudioControl` bundles the
  command-queue producer, the shared `SharedClock`, the `Faults` record, and the
  runtime handoff; `audio_channels` builds it together with the `AudioEngine`.
  `RuntimePublisher` builds a prepared version (pools + arena) off the audio
  thread and parks it in a bounded `rtrb` ring; `AudioEngine` adopts at a
  quantum boundary and returns the superseded state for the control side to drop
  (D19). Superseded versions keep rendering their active voices.
- The audio engine now holds `Vec<PreparedState>` (all live versions), renders
  every one each quantum, and retires a drained version. A stale (older-version)
  voice command is dropped rather than faulting; an unknown current-version
  graph still raises `Fault::UnknownGraph`.
- `mtrak-engine`: `Renderer::seek`/`advance_unguarded`/`last_event_tick` and
  `Playback::advance_virtual`, plus a public `CommandSink` and a clock-agnostic
  `Playback::advance(clock, lookahead, &mut dyn FrameSink)`.
- `mtrak-tui`: `App` now owns `Playback` and `AudioControl`, renders ahead each
  `tick_playback`, and feeds a `PlaybackSink` (voices to the audio queue,
  external MIDI to the output manager). `MacroHost::runtime` publishes graphs;
  `F5`/first-load republishes a new version, swaps the live renderer's macro
  factory (existing coroutines keep running), and keeps the previous version on
  a compile failure. `:audio-buffers` now reconfigures the live budget.
- `mtrak`: `build_app` creates the audio channels, publishes the initial
  runtime, and starts the `PipeWireNode` on its own thread (the bindings are
  `!Send`), reporting a startup failure back before the UI takes over.
- Tests: the app has an integration test that drives `start_playback` + a
  `FakeBackend` and asserts the sine voice produced audio; the output crate has
  reload/retire/clock/budget tests; `Playback` and `Renderer` have their own.

Proof: `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets --
-D warnings`, and `cargo test --workspace` (551 passed).

**Not done in this phase (moved to HANDOFF):** `mtrak-midi` retirement and the
native PipeWire MIDI stream (D20); runtime-misuse (invalid-context `graph` from
`run`) as a playback fail-stop; `:audio-queue` reconfiguration (the queue is
sized at startup).

## 2026-12-04 — Native MIDI stream, retire `mtrak-midi`, runtime fail-stop

Crates: `mtrak-output`, `mtrak-tui`, `mtrak`.

- **Native PipeWire MIDI output.** `mtrak-output::midi_pod` encodes the
  `spa_pod_sequence` of `SPA_CONTROL_Midi` controls by hand (the crate forbids
  `unsafe` and `libspa` does not wrap the layout). `midi_bridge` moves messages
  from the audio callback to the MIDI callback through a bounded `rtrb` ring.
  `PipeWireNode::start` now creates both an audio and an `application/control`
  MIDI stream on one main loop. This was validated against a running PipeWire
  1.6 daemon: the node appears as `Stream/Output/Midi` and `pw-mididump` decodes
  the byte-MIDI events, including sub-quantum offsets, with the right sample
  positions (`examples/midi_smoke.rs`, `examples/pipewire_smoke.rs`).
- **`mtrak-midi` retired.** The crate and its `midir` backend are removed from
  the workspace. External MIDI (audition, panic, and rendered playback) now
  travels the same command queue as voices: `App::send`/`all_notes_off` push
  `Command::Midi` through `AudioControl::send_midi`, and the playback sink does
  the same at each event's frame. The `:port list`/`:port select` commands are
  gone; PipeWire graph management (`pw-link`) replaces them. A control-side
  `MidiSink` remains only so tests can observe outbound MIDI without a backend.
- **Runtime misuse is now a fail-stop.** After each render window the app checks
  the scheduler's diagnostics and stops playback with the message (for example
  a `graph` built from `run`). Tested.
- **`:audio-buffers` reconfigures the live budget; `:audio-lookahead` applies
  live; `:audio-queue` stops playback and reports that the capacity applies on
  restart** (the SPSC ring is fixed at startup).

Proof: `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets --
-D warnings`, `cargo test --workspace` (559 passed), plus the two manual
PipeWire smoke examples against a live daemon.

## 2026-12-04 — Fix: autoconnect error misreported as a lost connection

Crates: `mtrak-output`, `mtrak-tui` (found during the user's manual pass).

Pressing play immediately stopped with "the PipeWire connection was lost". The
cause, reproduced against a local daemon with `PIPEWIRE_DEBUG=4`, is that
`pw_stream`'s autoconnect reports a *routing* failure — `pw_core` sends "no
target node available" when it cannot find a sink yet (a startup race with the
session manager, or no MIDI destination) — through `on_core_error`, which sets
the stream to `Error`. The audio callback's `state_changed` handler treated any
`Error` as `Fault::Disconnected`, and the fault sat latched until the first
`advance_playback` read it and stopped the just-started playback.

- `is_connection_loss` ignores the "no target" autoconnect failure; other stream
  errors still raise `Fault::Disconnected`.
- A stream that reaches `Streaming` now clears a latched `Disconnected` fault
  (`Faults::clear_fault`), so a recovered stream self-heals.
- Starting playback clears the stale status message.
- Tested by a fault watchdog in `examples/pipewire_smoke.rs`: the run that used
  to report `Some(Disconnected)` now reports `None`.

Proof: `cargo test --workspace` (561 passed), fmt, clippy clean.

**New gap found while investigating:** a genuine daemon death does *not*
surface a fault even after several seconds of idling — the client library does
not proactively report the lost core connection, so the plan's "a PipeWire
disconnect stops playback" is not yet met. Detecting it needs an explicit core
connection listener or a periodic round-trip, not just the stream's state.

## 2026-12-04 — Fix: the stream produced the whole buffer, not the quantum

Crate: `mtrak-output` (found in the user's manual pass: live audition in PLAY
mode was audibly quantised to a coarse grid, and `clock.force-quantum` did not
change it).

The process callback computed the frame count from the buffer *allocation*:

```rust
let frames = bytes.len() / FRAME_BYTES; // data().len() == the whole buffer
```

`data()` is the mapped buffer, which PipeWire sizes to the maximum (here 8192
frames), not the frames the graph asks for this cycle. Claiming to have produced
the whole allocation made PipeWire pace our stream at 8192 frames — a 170 ms
period — independent of the real quantum, which is why the graph's quantum
setting had no effect on playback.

Diagnosed with a temporary status-bar + stderr readout of the audio frame at each
key press, its deltas since the previous press, and the emitted MIDI frame: `df`
was always a multiple of 8192 and `rate` ≈ 48 000, i.e. one 8192-frame step per
cycle in real time.

- The `pipewire` dependency now enables `v0_3_49` so `Buffer::requested()` (the
  frames the graph asks for) is available; the callback produces exactly that
  (falling back to the allocation when the server reports 0).
- Both streams set `node.pause-on-idle = false` (the plan requires the node to
  keep rendering silence while stopped) and request `node.latency =
  "256/48000"` for low-latency live audition.
- The temporary diagnostic (status-bar/`eprintln`) and the `SharedClock`
  `last_midi` hook it used were removed afterwards.

Proof: `cargo test --workspace` (562 passed), fmt, clippy clean; the user
confirmed the audible grid is gone.

## 2026-12-04 — Testing the modular synth through the REPL

Driving the synth end to end from the live REPL (a release build with `--repl`)
needed two things: a way to *see* what the audio thread is doing, and a fix for
the path that gets a REPL-authored module there.

### `mtrak.audio`, a read-only diagnostic namespace

Triggering synthesis is only half a test; without observability a missing sound
is indistinguishable from a silent one. The REPL gained `(mtrak.audio.connected?)`,
`(mtrak.audio.status)`, `(mtrak.audio.graphs)`, `(mtrak.audio.faults)`, and
`(mtrak.audio.clear-faults)`. They are backed by `Fault::kind()`,
`Faults::raised()` (read-only, does not consume), a per-quantum peak level
published into `SharedClock`, and `AudioControl::current_runtime()`.

`AudioStatus` reports the **published** runtime — the one the audio thread is
using — falling back to the host when no backend is attached. The host can hold a
newer build that was never handed over, so reading the host would have hidden the
bug below.

### Bug: REPL module edits never reached the audio thread

`macros.create`/`update`/`replace-form`/`reload-all` reloaded the host's runtime
but never called `adopt_reloaded_runtime`, so the new runtime was not published
and the renderer's macro factory was not swapped. `macros.delete` removed the
module without republishing at all. A REPL-authored module could therefore never
be triggered: the renderer dropped the unknown macro and no fault was raised.

`repl_apply_module_source` and `repl_reload_all` now publish, and a new
`repl_publish_runtime` covers the delete path. Regression test
`a_repl_module_edit_publishes_the_new_runtime`. The bug was found by comparing the
built-in `0x03` sine (peak 0.19) with a freshly created module `0x40` (peak 0.0,
no faults) — exactly the silent failure the peak meter exists to expose.

Verified through the REPL: a six-voice plucked-sine module compiles, publishes
(runtime version and graph count both move), and sounds (`peak` ≈ 0.18);
`update`, `delete`, and re-`create` all republish, dropping the graph count from
4 to 2 and back. An AM variant with a bipolar `(sine 7)` in the gain path rings
the tone and was audibly a tremolo, confirming `mul` on two signals.

### Observations from the pass

- `mtrak.macros.validate` is a *syntax/global* check (Fennel→Lua only). Graph
errors such as `(mul x)` with a missing operand surface from `create`, which runs
the module; errors inside `run` only surface when a voice is triggered.
- The DSL vocabulary is `const, input, seconds, beats, ticks, sine, adsr, mul`.
With no summing node, the only structure beyond a plain voice is amplitude/ring
modulation. A `add`/mix node would unlock additive patches.
- A slot naming a module that does not exist is silently ignored (no fault),
consistent with the renderer dropping unknown macros. Worth a diagnostic if it
ever matters.

## 2026-12-04 — Driving the modular synth from the REPL

Testing "a tune inside a macro's `run` using one poly voice" against the live
release build exercised the whole chain and produced a new diagnostic surface
plus one lasting clarification of the REPL/transport contract.

### The test

One user module, one slot, one `poly` pool; `run` sequences the notes itself:

```fennel
(local pluck (graph (mul (sine (input :freq))
                         (mul (input :amp)
                              (adsr (seconds 0.004) (seconds 0.08) 0.6
                                    (seconds 0.1) (seconds 0.25))))))
(local synth (poly 6 :oldest pluck))
(local tune [60 62 64 65 67 69 71 72])
(fn run [ctx _ _ _]
  (each [i n (ipairs tune)]
    (voice synth {:freq (midi->hz n) :amp (- 0.85 (* 0.1 i))})
    (wait 1)))
```

Sampling `/status` at 25 ms shows eight plucks one beat apart (0.0 … 3.5 s) with
a strictly descending peak — the per-note amplitude ramp — so the notes played
in order from the one call. `wait` counts beats and resumes the coroutine once
per beat (TPB 24). Pinned deterministically in `mtrak-engine` by
`a_macro_plays_a_tune_inside_run_with_waits` (voices at ticks 0, 24, 48 with the
right frequencies).

### `/status` is the diagnostic endpoint; `/eval` stops the transport

Sampling with `/eval` made the tune look like it stopped after one note: the
already-started voice kept rendering its envelope while the transport was
already down. The cause is D6 — `/eval` stops playback first, deliberately — and
the probes built on it were themselves the bug.

A first attempt made only *mutating* evals stop playback by comparing
`App::project_revision()`. It worked, but it decided "did the project change"
after the fact and rested on every mutator remembering to bump the revision. The
settled design encodes intent in the endpoint instead:

- `/eval` stops the transport first, always. A form's effects are not inferred:
  static side-effect analysis of Fennel is unsound, and a post-hoc check needs a
  marker every future mutator must remember.
- `/status` never touches the transport and carries the complete snapshot:
  transport (`playing`, `row`, `start-row`, `tick`, `end-tick`, `armed`,
  `stop-reason`, `message`, `error`), the audio runtime (`peak`, `frames`,
  `quantum`, `rate`, `queue-*`, `runtime-version`, `faults`), and `graphs`
  (voices/mode/inputs/operations per graph).

`docs/20261127-repl/DECISIONS.md` D6 records that reasoning.

### New read-only surface

- `mtrak.audio`: `connected?`, `status`, `graphs`, `faults`, `clear-faults`.
- `Fault::kind()`, `Faults::raised()` (read-only, non-consuming).
- A per-quantum peak level on `SharedClock`, published from the audio callback.
- `AudioControl::current_runtime()`; `App::audio_status()` reports the
  **published** runtime, so it cannot claim a graph the audio thread lacks.
- `App::{playback_tick, playback_end_tick, playback_armed, stop_reason}` for the
  transport half of `/status`.

The eval-based `mtrak.repl.status` / `mtrak.repl.message` added along the way
were removed again: an eval stops playback, so a "read playback" call through one
always reported stopped.

## HANDOFF

The milestone is built end to end and the full gate is green (570 tests,
`clippy -D warnings`, `fmt --check`). What remains:

- **Real disconnect detection.** Killing the daemon does not raise a fault today;
  the stream never transitions to `Error` on its own. Needs a core listener or a
  keepalive round-trip.
- **Live-device checks.** The native audio and MIDI nodes, sample-rate/quantum
  renegotiation, and the startup timeout against a real daemon/session manager.
  The fault record and pod encoding are unit-tested, and the engine→bridge→stream
  path was verified against a local `pipewire` daemon.
- **Audition latency is a graph-wide decision.** `node.latency = "256/48000"` on
  our streams asks PipeWire to run the graph at ~5 ms; if that ever causes xruns
  on a slow device it can be relaxed.
- **Anything else the manual pass turns up** in the audio path — the seams to
  look at are `pipewire_backend.rs` and the app's `advance_playback`.

Resume pointers. Playback: `crates/mtrak-tui/src/app.rs`
(`App::{start_playback_at, arm_playback, advance_playback, tick_playback}`,
`PlaybackSink`/`FixedClock`, `MacroHost::runtime`/`adopt_reloaded_runtime`).
Output: `crates/mtrak-output/src/{control,engine,clock,pipewire_backend}.rs` and
`midi_{pod,bridge}.rs`. The audio thread starts in
`crates/mtrak/src/main.rs::start_audio_backend`.
