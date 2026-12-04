# Implementation phases

## Purpose

This file turns `PLAN.md` into an ordered set of implementable,
independently testable phases. A phase is finished and then never changed;
implementation progress belongs in the append-only `DIARY.md`, while durable
design decisions belong in `DECISIONS.md`.

## How to read a phase

Each phase names the crates it changes, the durable decisions it depends on,
the work it performs, and the command that proves it is done.

Because the milestone adds two new crates and changes how the engine renders,
the workspace does not compile as a whole until the integration phases. Where a
phase crosses a crate boundary it proves itself at crate scope:

- Rust: `cargo test -p <crate>`
- The phase's own notes list the exact commands.

A phase is not finished until its proof command is green and the phase is
recorded in `DIARY.md`.

## New crates

Prereq decisions: D16.

The milestone introduces two crates and retires one:

- `mtrak-dsp` — the hardware-independent audio core. It holds the typed DSP IR,
  the IR compiler, the block interpreter, voice state, the buffer arena, the
  mixer, and polyphony. It also owns the scheduler↔output contract that both
  sides must name: the timestamped command types, the single-producer /
  single-consumer queue, the abstract clock, and runtime-version publication.
  That contract lives in a `runtime` module so the pure DSP and the runtime
  boundary stay visually separate. It depends only on `mtrak-core`.
- `mtrak-output` — the backend boundary: the allocation-free process callback,
  the fake process backend used by tests, and the native PipeWire node (stereo
  audio + MIDI) behind a default feature. It depends on `mtrak-core` and
  `mtrak-dsp`.
- `mtrak-midi` is retired: its `MidiBackend`/`OutputManager` role is subsumed by
  `mtrak-output`'s PipeWire node. Standard MIDI *file* import/export stays in
  `mtrak-midi-io`.

A built-in **Fennel DSP library** (not a crate) carries the graph-building DSL
and its verification. Rust exposes only the low-level DSP primitives and the
engine; the graph vocabulary, type checking, constant folding, input-schema
validation, and diagnostics are authored in Fennel, as ordinary inspectable
source.

## Phase 1 — Fixed-point sample timeline and time specifications

Crates: `mtrak-core`.

Prereq decisions: D1.

Work:

- Add a `mtrak_core::audio` module with an absolute fixed-point sample timeline:
  `AudioFrame(u64)` (integer frames) and `SamplePos` (fractional sample
  position, fixed-point `i128` with a documented 32-bit fraction), with
  construction from frames, addition, comparison, and a single
  round-to-frame operation.
- Add `TimeSpec`, the value produced by the `seconds`, `beats`, and `ticks`
  built-ins. It carries a unit and a magnitude and is unit-tagged, not a bare
  float.
- Add conversion from a `TimeSpec` to a `SamplePos` given a sample rate, a
  tempo map, TPB, and a voice activation tick. `seconds` uses the negotiated
  sample rate; `beats`/`ticks` use the tempo/TPB at the activation position.
  Conversion rounds exactly once.
- Tests cover seconds/beats/ticks conversion, a single rounding, tempo-map
  changes between voices, and that no incremental rounded deltas accumulate
  error.

Proof: `cargo test -p mtrak-core`.

## Phase 2 — Audio configuration and fail-stop resources

Crates: `mtrak-core`.

Prereq decisions: D2.

Work:

- Add `AudioConfig { lookahead_ms, buffers, queue }` with defaults `20` ms,
  `256` mono channel buffers, and `4096` timestamped commands.
- Add validation and the parsing/formatting shared by `--audio-*` command-line
  flags and `:audio-*` colon commands, including the metadata a fail-stop
  diagnostic needs (the offending value, its command-line option, and its colon
  command).
- Tests cover the defaults, accepted and rejected values, and the diagnostic
  text.

Proof: `cargo test -p mtrak-core`.

## Phase 3 — DSP primitives and IR compiler

Crates: `mtrak-dsp` (new).

Prereq decisions: D3, D4.

Work:

- Add the Rust-side IR node/op model and the low-level DSP primitives the Fennel
  library builds on: a scalar constant, a named scalar input, a sine
  oscillator, an ADSR envelope, and signal multiplication, over an explicit
  signal type of scalar / mono / stereo. Each primitive records a typed node in
  the runtime's graph builder and returns an opaque node handle.
- Implement the compiler that lowers a recorded node graph to a compact typed
  IR: instruction order, declared input schema with fixed slot indices,
  per-voice persistent-state requirements, and mono/stereo scratch-buffer
  requirements. It structurally validates the graph (acyclic, arity, and
  type-consistent) as defence in depth against a buggy library.
- Implement liveness-based scratch-buffer reuse. Every instruction fully
  overwrites its output, so reused buffers are not cleared on checkout.
- Tests cover primitive construction, IR lowering, structural type rejection,
  input-schema capture, and buffer reuse.

Proof: `cargo test -p mtrak-dsp`.

## Phase 4 — DSP interpreter, voices, and mixer

Crates: `mtrak-dsp`.

Prereq decisions: D5.

Work:

- Implement the block interpreter: execute a graph's IR over a PipeWire-quantum
  block, honoring an activation offset and a completion offset without
  physically splitting the block.
- Implement per-voice state (oscillator phase, ADSR state, counters, RMS) and
  the fixed-duration envelope: attack, decay, sustain, release, then voice
  completion.
- Render voices into preallocated arena buffers and mix the final stereo output
  with conservative fixed headroom and an emergency `[-1.0, 1.0]` clamp; mono
  graph output is duplicated to both channels.
- Tests cover sine/ADSR/`mul` block values, arbitrary activation/completion
  offsets within a quantum, block boundaries, mono duplication, stereo mixing,
  and buffer reuse across blocks.

Proof: `cargo test -p mtrak-dsp`.

## Phase 5 — Polyphony and voice stealing

Crates: `mtrak-dsp`.

Prereq decisions: D6.

Work:

- Implement `poly n mode` as a compile-time combinator over a single-voice
  graph: a fixed pool of `n` voices with statically known state and buffers.
- Implement `:oldest` (terminate the oldest active voice immediately),
  `:quietest` (terminate the lowest-RMS voice from the previous quantum), and
  `:reject` (drop the new voice without error).
- Accumulate squared stereo energy per voice during rendering and reduce once
  per quantum; break equal RMS by oldest voice first.
- Tests cover fixed pool size, each stealing mode, immediate replacement at the
  exact timestamp, previous-quantum RMS, deterministic tie-breaking, and that
  `:reject` is not reported as resource exhaustion.

Proof: `cargo test -p mtrak-dsp`.

## Phase 6 — Commands, queue, and runtime publication

Crates: `mtrak-dsp`.

Prereq decisions: D7, D8.

Work:

- Define the compact fixed-slot `VoiceCommand` and the timestamped
  `Command::{VoiceStart, Midi}` with a `SamplePos` timestamp.
- Implement the bounded single-producer/single-consumer lock-free command
  queue: the playback thread is the sole producer, the audio thread the sole
  consumer, and commands at the same sample preserve producer emission order.
  Queue exhaustion is a fail-stop diagnostic naming the `--audio-queue` limit.
- Implement runtime versions and opaque `GraphHandle { version, id }`. Each
  published version owns a distinct preallocated buffer arena, reserved with
  fallible allocation inside the `--audio-buffers` budget, zeroed before
  publication, with old and new arenas coexisting during reload and old versions
  reclaimed only after no coroutine, command, or voice references them.
- Tests cover queue ordering and exhaustion, fallible arena reservation,
  zero-filled publication, and old/new version coexistence.

Proof: `cargo test -p mtrak-dsp`.

## Phase 7 — Abstract clock and incremental renderer

Crates: `mtrak-engine`.

Prereq decisions: D9.

Work:

- Add an abstract `Clock` (`now_frames` and a quantum size) with a
  deterministic virtual sample clock for offline rendering.
- Replace the whole-song `Vec<TimedEvent>` prerender with an incremental
  lookahead renderer that preserves coroutine and scheduler state, renders
  commands until the configured future horizon is filled, and extends the
  window as the clock advances. The effective lookahead is rounded up to at
  least one complete quantum.
- Guarantee every logical scheduler tick runs; a missed audio deadline is a
  fail-stop scheduling-underrun diagnostic.
- Drive the existing `render_events` path through the new renderer on the
  virtual clock so export behaviour is unchanged.
- Tests cover lookahead rounding, incremental rendering, no skipped ticks,
  underrun detection, and continued validity of already-queued commands.

Proof: `cargo test -p mtrak-engine`.

## Phase 8 — Fennel DSP library and graph language

Crates: `mtrak-engine`.

Prereq decisions: D10, D11.

Work:

- Inject only the Rust primitives into module environments, under a namespaced
  table, and ship a built-in Fennel DSP library that wraps them. The library
  implements the user-facing vocabulary — `graph`, `input`, `sine`, `adsr`,
  `mul`, `poly`, `voice`, `midi->hz`, `seconds`, `beats`, and `ticks` — plus the
  graph-building machinery: type inference and checking, constant folding of
  literal-only scalar expressions, input-schema validation, ADSR range
  rejection, and actionable error messages.
- Graph constructors build `mtrak-dsp` graphs and return an opaque
  runtime-local `GraphHandle`; construction happens only during load/reload and
  graphs may be returned by ordinary helper functions, so modules act as DSP
  libraries. Graph construction from `run` is an invalid-context runtime error
  that stops playback, retains the last valid runtime, and leaves playback
  stopped until explicitly restarted.
- Compile and reserve every graph at load: signal types, input schema, and
  buffer/state resources. `voice` accepts a readable parameter table, validates
  keys and values against the graph's input schema, rejects MIDI note/velocity
  values above range, and maps them to fixed input slots in a queued
  `VoiceCommand`. Time specs are captured once when the voice starts.
- Add built-in module `0x03` (`src/builtins/03.fnl`): the single-voice sine
  graph wrapped in an eight-voice `:oldest` polyphonic graph, converting note to
  Hz and velocity to amplitude.
- Tests cover graph construction from helpers, the Fennel library's type and
  range errors, invalid-context detection, input validation, note/velocity
  rejection, time-spec capture, and the `0x03` macro's internal-voice versus
  external-MIDI separation.

Proof: `cargo test -p mtrak-engine`.

## Phase 9 — Shared playback/export pipeline

Crates: `mtrak-engine`, `mtrak-midi-io`.

Prereq decisions: D12.

Work:

- Make playback and MIDI export one rendering/scheduling pipeline whose only
  difference is the sink: the PipeWire sink consumes internal voice commands and
  external MIDI events; the MIDI export sink writes external MIDI events and
  silently ignores internal voice commands.
- Ensure project metadata preserves the macro calls and Fennel source that
  generated both kinds of commands, and that load rebuilds the runtime and
  graphs from source only.
- Tests cover identical scheduler/render output between playback and export,
  with internal audio commands omitted from standard MIDI export.

Proof: `cargo test -p mtrak-midi-io`.

## Phase 10 — Output backend boundary, fake backend, and process callback

Crates: `mtrak-output` (new).

Prereq decisions: D13.

Work:

- Add the backend boundary and abstract audio clock, plus a fake process
  clock/callback that drives the exact command-application and DSP block code
  the real backend uses.
- Implement the allocation-free process callback: consume the command queue,
  apply each command at its frame offset within the quantum, render and mix
  voices, write external MIDI events to the MIDI output at their offsets, and
  publish real-time faults atomically. It never executes Fennel, allocates,
  blocks on locks, or touches the filesystem.
- Tests cover command application at offsets, MIDI event offsets, mixing, and
  RT-safety (no allocation and no Fennel execution in the audio path).

Proof: `cargo test -p mtrak-output`.

## Phase 11 — Native PipeWire backend

Crates: `mtrak-output`.

Prereq decisions: D14.

Work:

- Implement the native PipeWire node behind a default feature: a stereo audio
  output and one MIDI output port, processed in the same graph cycle. If the
  native API cannot expose a single stereo port cleanly, expose two linked
  `FL`/`FR` ports.
- Keep the node connected and silent while mtrak is not playing. A startup
  failure with no usable PipeWire connection reports clearly.
- On sample-rate or quantum renegotiation, stop playback, rebuild
  sample-dependent buffers/arenas, and report that playback must be restarted.
  A disconnect or MIDI-buffer overflow publishes a real-time fault that the
  control/playback side turns into a fail-stop error.
- Tests remain hardware-independent and exercise negotiation/disconnect/overflow
  handling through the fake backend and the fault record.

Proof: `cargo test -p mtrak-output`.

## Phase 12 — TUI, CLI, and reload integration

Crates: `mtrak-tui`, `mtrak`.

Prereq decisions: D15.

Work:

- Add `--audio-lookahead-ms`, `--audio-buffers`, and `--audio-queue` command-line
  flags and the matching `:audio-lookahead`, `:audio-buffers`, and `:audio-queue`
  colon commands, which report their current value and set a new one.
- `F5` rebuilds and validates the complete runtime and all audio graphs off the
  audio and playback threads, adopts the artifact at a scheduler boundary, and
  keeps existing coroutines, queued commands, and voices on their old versions.
  A compile/load failure keeps the existing runtime and playback running and
  shows the error in the Code screen; a runtime misuse stops playback.
- Rewire the application from `OutputManager<Box<dyn MidiBackend>>` to the new
  output runtime and retire `mtrak-midi`.
- Tests cover CLI parsing, `:audio-*` get/set, fail-stop diagnostics with their
  option and colon command, and the reload success/failure policy.

Proof: `cargo test -p mtrak-tui -p mtrak`.

## Phase 13 — Integration, docs, and full verification

Crates: workspace, docs.

Prereq decisions: none.

Work:

- Update the end-to-end suite and README for the PipeWire-only build and the
  `--audio-*` configuration.
- Reconcile `PLAN.md` §10–§11 and record the result in `DIARY.md`.
- Run the full gate.

Proof: `cargo fmt --all -- --check && cargo clippy --workspace --all-targets -- -D warnings && cargo test --workspace`.
