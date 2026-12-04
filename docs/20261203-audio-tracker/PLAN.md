# Real-time audio tracker

## Purpose

This document specifies the milestone for adding real-time audio synthesis to
mtrak. It is the milestone specification: ordered implementation phases,
durable design decisions, and completed-work history belong in `PHASES.md`,
`DECISIONS.md`, and `DIARY.md` respectively.

## 1. Goals

Add a real-time audio path in which Fennel macro modules can define static DSP
graphs and their `run` functions can start voices of those graphs in addition
to emitting external MIDI events.

The first milestone must provide:

- a native PipeWire backend, replacing the existing `midir` backend;
- a PipeWire node with stereo audio output and MIDI output;
- one shared sample timeline for internal synth voices and external MIDI;
- a playback thread that runs macro coroutines ahead of real time;
- an allocation-free, block-based audio process path in the PipeWire callback;
- static Fennel audio graphs compiled to a compact DSP bytecode/IR;
- a built-in `0x03` sine synthesizer using a fixed-duration ADSR envelope;
- fixed-size polyphonic graph wrappers with deterministic voice stealing;
- safe graph/runtime reload while playback continues where possible;
- explicit resource limits and actionable fail-stop diagnostics; and
- one shared rendering/scheduling pipeline for playback and MIDI export.

Mtrak becomes Linux/PipeWire-only for this milestone. PipeWire is a mandatory
runtime dependency; no backend-free or optional-audio mode is required.

“Sample-accurate” means sample-accurate within the PipeWire graph: mtrak’s
internal audio and PipeWire-routed MIDI events share frame positions. Physical
external MIDI hardware may still add interface, transport, and device
latency/jitter that mtrak cannot control.

## 2. Existing-system integration

The existing Fennel macro runtime remains the authoritative macro execution
system. Macro coroutines run on the playback thread, not on the PipeWire audio
thread. Existing external MIDI emission remains available through the macro API
and is separate from internal audio voice triggering.

Pattern slots continue to contain four-byte macro calls. The built-in modules
remain read-only and user modules remain numeric-ID modules. Audio graph source
is ordinary persisted Fennel module source; compiled graph IR and Lua bytecode
are never stored in project files and are rebuilt on load or reload.

The current prerender-and-play path must be refactored behind a shared
scheduler/render pipeline. Playback and MIDI export must use the same macro
execution, musical-time conversion, event ordering, and command generation.
Only the sink differs:

- the PipeWire sink consumes internal voice commands and external MIDI events;
- the standard MIDI export sink writes external MIDI events and silently ignores
  internal audio voice commands;
- project metadata preserves the macro calls and Fennel source that generated
  both kinds of commands.

The scheduler uses an abstract clock interface. Live playback uses a PipeWire
sample clock; offline MIDI export uses a deterministic virtual sample clock.

## 3. User-facing audio graph language

### 3.1 Static graph construction

Graphs are constructed only while a module is loaded/reloaded. Graph values may
be returned by ordinary Fennel helper functions, allowing modules to act as DSP
libraries. Graph constructors called from `run` are invalid and produce a
visible runtime error; they must not partially mutate the active runtime.
Such a runtime misuse stops playback, retains the last valid runtime, and leaves
playback stopped until explicitly restarted.

The compiler/build context recognizes graph values and lowers them to DSP IR.
The first version does not need to prevent a user from attempting a graph
constructor call in `run`, but it must detect the invalid context and report it.

### 3.2 Initial vocabulary

The first version contains only:

- numeric literals, automatically treated as scalar constants;
- `input`, declaring named per-voice scalar inputs;
- `sine`, which accepts a scalar frequency in Hz;
- `adsr`, with fixed attack, decay, sustain level, sustain duration, and
  release values;
- `mul`, for scalar/audio and matching audio-signal multiplication; and
- `graph`, which defines the graph output from its signal expression.

The initial `adsr` form is:

```fennel
(adsr attack decay sustain-level sustain-duration release)
```

Durations use a time-specification API. The scheduler represents time as
absolute fractional sample positions using fixed-point arithmetic; event
boundaries are rounded once to integer sample frames. The DSP process itself
operates on those discrete sample frames. Built-in constructors such as
`seconds`, `beats`, and `ticks` produce time specifications:

- `seconds` uses the negotiated PipeWire sample rate;
- `beats` and `ticks` use the musical tempo/TPB at the voice’s scheduled
  activation position;
- the resulting values are captured once when the voice starts;
- later tempo changes do not stretch already-active envelopes.

The scheduler uses an absolute fixed-point sample timeline. Musical positions
are converted to absolute fractional sample positions and rounded once when a
command is queued; incremental rounded deltas are not used, so rounding error
does not accumulate.

The envelope begins on voice activation, runs through attack/decay/sustain,
then release, and marks the voice complete after the derived fixed duration.
There is no note-off or user-visible voice stop operation in this milestone.
Invalid ADSR durations or sustain levels outside the accepted range are graph
compile errors; values are rejected rather than clamped.

Graph signals have explicit internal types:

- scalar parameter;
- mono audio signal; or
- stereo audio signal.

Numeric literals and named voice inputs are scalar parameters. Scalars may be
used by `mul` with mono or stereo signals. Scalar-only expressions are allowed;
literal-only scalar expressions are constant-folded during graph compilation,
while input-dependent scalar expressions are evaluated once when each voice
starts. Mono and stereo audio signals are otherwise not implicitly converted;
incompatible graph connections are compile errors. The only implicit
conversion is at the final mixer, where a mono graph output is duplicated to
left and right. Stereo graph output is mixed directly. Arbitrary
multichannel layouts and automatic upmix/downmix nodes are deferred.

A graph may define any number of named inputs, but the first synth uses:

- `:freq`, an explicit MIDI-note-to-Hz result supplied by `run`; and
- `:amp`, a normalized velocity supplied by `run`.

The oscillator itself knows only about frequency and does not perform MIDI-note
conversion.

### 3.3 Example built-in macro

Built-in macro `0x03` is the first audio example. It defines a single-voice
graph and wraps it in an eight-voice polyphonic graph using `:oldest` stealing:

```fennel
(def sine-voice
  (graph
    (mul
      (sine (input :freq))
      (mul
        (input :amp)
        (adsr
          (seconds 0.01)
          (seconds 0.08)
          0.7
          (seconds 0.12)
          (seconds 0.1))))))

(def poly-sine (poly 8 :oldest sine-voice))

(fn run [ctx note velocity _]
  (voice poly-sine
    {:freq (midi->hz note)
     :amp (/ velocity 127)}))
```

The macro uses its first two arguments as MIDI note and velocity. The third
argument is ignored. Note and velocity values above the MIDI ranges are
rejected as runtime errors. `voice` accepts a readable parameter/option table.
Graph compilation records and validates the graph's declared input schema;
when the Lua bytecode calls `voice`, playback-thread code validates the dynamic
table's keys and values and maps them to fixed input slots in the queued voice
command. Table construction is allowed on the playback thread; the audio
thread receives only a compact fixed-slot command, never Fennel tables or graph
objects.

The graph-building API is available to all authored modules. A later built-in
DSP library may be added as another numeric built-in module, but is not part of
this milestone. Numeric `require` remains the module-loading mechanism.

### 3.4 Graph references

A compiled graph global is represented internally by an opaque, runtime-local
`GraphHandle`, not by a transferable Lua graph object. A handle identifies its
runtime version and graph ID. A `voice` command carries that version/ID and its
resolved inputs. Existing voices retain their old runtime handle after reload;
new invocations use handles from the new runtime.

## 4. DSP compilation and execution

### 4.1 Compiled representation

Fennel graph values are lowered at module reload into a compact, typed,
allocation-free DSP IR/bytecode. Instructions invoke DSP blocks implemented in
Rust. The first implementation may use an interpreter over this bytecode; it
does not require native machine-code generation or LLVM/JIT.

The compiler artifact contains:

- Lua 5.4 bytecode for macro module chunks;
- original/generated source metadata for diagnostics;
- DSP graph IR and graph handles;
- graph signal types and validated connections;
- scalar input names and fixed input-slot indices;
- static node topology and instruction order;
- per-voice persistent-state requirements;
- scratch-buffer requirements for mono and stereo blocks; and
- fixed envelope/sample-time behavior.

Lua bytecode is an in-memory artifact only. It is tied to the embedded Lua 5.4
build and is regenerated from persisted Fennel source on load. The compiler
thread passes Rust-owned bytecode bytes, graph IR, schemas, and diagnostics;
Lua values, functions, threads, and userdata are never transferred between Lua
states or threads.

Graph construction and compilation never occur in the PipeWire callback or in a
normal `run` invocation. Every graph runtime has a statically known state and
buffer requirement and is rejected before publication if its resources cannot
be reserved.

The compiler performs basic liveness-based scratch-buffer reuse for the initial
acyclic graph language. Each instruction fully overwrites its output buffer, so
reused buffers do not need to be cleared on checkout. More advanced graph
features such as feedback and side-effecting branches are deferred.

### 4.2 Block processing and sample-exact activation

PipeWire supplies audio quanta. The audio process callback executes graphs in
blocks, not one sample at a time. Timestamped commands may fall within a
quantum; each command carries an absolute audio-frame timestamp and is applied
at its frame offset within the block. Graph blocks honor activation and
completion offsets without physically splitting the quantum.

Internal voice starts and external MIDI output events share one timestamp-ordered
single-producer/single-consumer lock-free command queue. The playback thread is
the sole producer and the PipeWire audio thread is the sole consumer. Commands
at the same sample preserve playback-thread emission order as their deterministic
tie-break.

The final mixer produces stereo output. Mono graph output is duplicated into
both channels. Voices are summed with conservative fixed master headroom and an
emergency clamp to `[-1.0, 1.0]`. A configurable/proper limiter is deferred.

## 5. Threading, clocks, and runtime reload

### 5.1 Playback thread

A dedicated playback thread owns macro coroutine execution and runs ahead of
the PipeWire audio clock by a configurable lookahead. It converts musical
positions to absolute audio-frame timestamps and fills the command queue. The
initial default lookahead is 20 ms, configurable in milliseconds; the effective
lookahead is rounded up to at least one complete PipeWire quantum.

The playback thread must process every logical scheduler tick. It must never
skip coroutine execution or silently discard macro side effects. If it cannot
maintain the required lookahead and falls behind its audio deadline, playback
stops with a scheduling-underrun diagnostic.

### 5.2 Audio thread

The native PipeWire process callback owns the audio sample clock, graph voice
state, buffer arena access, command application, mixing, and MIDI event writing
for the current quantum. It must not execute Fennel, allocate, block on locks,
or perform filesystem/network operations.

The audio callback publishes the current PipeWire frame position through a
real-time-safe shared clock record. The playback thread derives future command
timestamps from this clock. Clock discontinuities and xruns are reported as
fail-stop errors.

When playback is stopped, the PipeWire node remains connected and renders
silence. Playback restart is explicit after a fail-stop error.

### 5.3 Incremental rendering

The old whole-song `Vec<TimedEvent>` prerender is replaced by an incremental
lookahead-window renderer. The playback thread maintains coroutine and scheduler
state, renders commands until the configured future horizon is filled, then
continues extending the window as the audio clock advances. Commands already in
the queue remain valid even if the runtime is later reloaded.

### 5.4 Runtime versions and reload

`F5` rebuilds and validates the complete macro runtime, including all module
sources, dependencies, and audio graphs, off the audio and playback threads.
The compiler thread produces Rust-owned bytecode/IR artifacts and diagnostics.
A prepared artifact is adopted by the playback thread at a scheduler boundary
and published atomically without replacing existing coroutine or voice state.

Existing macro coroutines, queued commands, and audio voices retain references
to their old runtime/graph versions. New macro invocations and newly generated
commands use the new version. Already queued commands play normally. Old
versions are reclaimed only after no coroutine, queued command, or voice
references them.

A compile/load/reload failure leaves the existing runtime and graphs active and
allows current playback to continue uninterrupted; the error is shown in the
Code screen. A runtime misuse such as graph construction from `run`, an
unknown/missing graph input, or invalid voice input stops playback, shows the
error, and retains the last valid runtime. Playback remains stopped until
explicitly restarted.

If PipeWire renegotiates sample rate or quantum, mtrak stops playback, rebuilds
sample-dependent runtime buffers/arenas, and reports that playback must be
restarted. The source graphs and macro sources remain intact. A temporary
PipeWire disconnect likewise stops playback and reports the connection error;
the node/runtime remains available for an explicit later restart or
reconnection.

## 6. Polyphony and voice management

`poly` is a compile-time graph combinator. It creates a fixed-size voice pool
for the wrapped single-voice graph, for example:

```fennel
(poly 8 :oldest sine-voice)
```

The initial stealing modes are:

- `:oldest` — terminate the oldest active voice immediately;
- `:quietest` — terminate the voice with the lowest RMS from the previous
  rendered quantum immediately;
- `:reject` — reject the new voice without an error or playback stop.

Immediate termination preserves the replacement voice’s exact timestamp and
avoids delaying it for a release phase. Quietest RMS is calculated while each
voice renders by accumulating squared stereo energy and reducing once per
quantum. Equal RMS values are resolved by oldest voice first.

Each graph runtime version has independent polyphonic voice state. A new graph
version never steals voices belonging to an older version. The shared global
buffer budget may be occupied by all graph versions simultaneously.

No user-facing `stop`/voice-handle API is included yet. Internal identities and
control boundaries should be designed so later stop and parameter-update APIs
can be added without changing the scheduler/audio command model.

## 7. PipeWire backend

Replace the existing `midir` backend with a native PipeWire backend. The first
node negotiates a stereo audio output and one MIDI output port. If the native
API supports a single stereo port cleanly, use it; otherwise expose two linked
channel ports with `FL`/`FR` positions. The exact port layout is a backend
detail, while stereo semantics are fixed.

Audio and MIDI are processed in the same PipeWire graph cycle. External MIDI
messages generated by the common render pipeline are written to the MIDI port
with the corresponding frame offsets. Internal voice commands remain audio-only.

The backend must handle startup failure clearly when no usable PipeWire
connection can be established. It must keep the node connected and silent when
mtrak is not playing. A PipeWire disconnect or MIDI-port buffer overflow
publishes an atomic real-time fault; the control/playback side stops playback
and reports the specific error. The audio callback itself does not perform UI
work or blocking control operations.

PipeWire integration is isolated behind a backend boundary so the scheduler,
DSP IR, and fake audio-process tests remain hardware-independent even though
production mtrak is Linux/PipeWire-only.

## 8. Runtime buffers and configuration

Each published runtime version owns a distinct preallocated buffer arena. The
arena is allocated and initialized off the audio thread after PipeWire’s sample
rate and quantum are known. All required buffers for every graph and fixed
polyphonic voice are reserved before publication; old and new runtime arenas
may coexist during reload.

The global `--audio-buffers` budget counts mono channel buffers. A mono signal
uses one entry and a stereo signal uses two. Allocation uses fallible
reservation; if the old and new arenas cannot fit within the budget, reload or
reconfiguration fails without replacing the active runtime. Buffers are zeroed
before publication. DSP blocks fully overwrite outputs, so buffers do not need
clearing on reuse.

Persistent voice state—oscillator phase, ADSR state, counters, and RMS state—is
allocated separately with each runtime’s fixed voice pools. The buffer budget
covers scratch audio buffers, not persistent state.

The first configurable resources are:

- `--audio-lookahead-ms` / `:audio-lookahead` — default `20` ms;
- `--audio-buffers` / `:audio-buffers` — default `256` mono channel buffers;
- `--audio-queue` / `:audio-queue` — default `4096` timestamped commands.

Commands report their current value when called without an argument and set the
value when given one. Changing an audio limit may stop playback and should
reconfigure the live runtime immediately when possible. A limit change may
therefore stop playback, but it does not invalidate source graphs.

All real-time resource exhaustion uses a fail-stop policy. Queue exhaustion,
buffer-budget exhaustion, PipeWire MIDI-buffer overflow, scheduling underruns,
and other bounded-resource failures stop playback and show which resource was
exhausted together with the corresponding command-line option and colon command
to increase its limit. Intentional `:reject` polyphony policy is not resource
exhaustion and does not report an error.

## 9. Persistence and export

Project files persist only Fennel source code, module data, macro calls, and
existing project state. Compiled DSP IR, Lua bytecode, PipeWire state, buffer
arenas, audio clock epochs, active voices, and runtime version state are not
serialized.

On load, the complete macro runtime and all audio graphs are rebuilt from
source. A failed rebuild preserves the currently valid runtime according to the
reload policy.

Standard MIDI export uses the same scheduler/rendering logic as playback through
the virtual clock. It writes external MIDI events and silently omits internal
audio voice commands. It remains a simple MIDI-sequencer export and does not
render audio.

## 10. Testing and acceptance criteria

Tests must remain hardware-independent. A fake PipeWire process clock/callback
must exercise the same audio command application and DSP block code used by the
real backend.

At minimum, tests cover:

- graph construction, helper-function composition, numeric literal constants,
  named inputs, scalar/mono/stereo type checking, and invalid graph-building
  context;
- DSP IR lowering, liveness-based buffer reuse, and deterministic block
  execution for sine, ADSR, and mul;
- constant folding, input-dependent scalar evaluation at voice start,
  seconds/beats/ticks conversion to sample frames, and capture at scheduled
  voice activation;
- absolute fixed-point sample mapping, arbitrary activation/completion offsets
  within a quantum, and tempo-map changes;
- mono duplication at the final stereo mixer and stereo mixing;
- fixed polyphony, oldest/quietest/reject policies, immediate stealing,
  deterministic RMS tie-breaking, and previous-quantum RMS calculation;
- built-in macro `0x03`, eight-voice wrapping, MIDI note/velocity validation,
  note-to-Hz conversion, velocity normalization, and internal voice/API
  separation from external MIDI emission;
- shared ordering of internal voice and external MIDI commands at equal sample
  timestamps;
- playback lookahead, effective-quantum rounding, incremental rendering, no
  skipped coroutine ticks, scheduling-underrun detection, and fail-stop
  diagnostics;
- command and buffer-budget exhaustion diagnostics, fallible runtime arena
  publication, and no allocation/blocking/Fennel execution in the audio path;
- runtime reload success, atomic graph/runtime publication, old-version voice
  lifetime, queued-command behavior, dependency failures, and continued
  playback after reload failure;
- PipeWire sample-rate/quantum renegotiation, disconnects, and MIDI-buffer
  overflow handling;
- project save/load from source only;
- identical scheduler/render behavior between playback and MIDI export, with
  internal audio commands omitted from standard MIDI export; and
- command-line parsing, `:audio-*` commands, and existing MIDI sequencer
  behavior.

The milestone is complete when the built-in sine synth plays through PipeWire
with sample-accurate internal timing, external MIDI continues to work through
the same event timeline, safe reload and resource diagnostics work as
specified, the export path shares playback rendering, and the full workspace
formatting, lint, and test suite passes.

## 11. Verification commands

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```
