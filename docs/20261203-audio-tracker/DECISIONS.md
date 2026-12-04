# Design decisions

## Purpose

This file records the durable design decisions that shape implementation
across multiple phases. Decisions are never deleted; when an answer changes,
the previous decision is marked `superseded by Dn` and a new decision records
its replacement. Ordered work belongs in `PHASES.md`, and completed-work
history belongs in `DIARY.md`.

## D1 — Absolute fixed-point sample timeline

Time is represented as absolute fractional sample positions, not as rounded
increments. `mtrak_core::audio` defines `AudioFrame(u64)` for integer frames
and `SamplePos`, a fixed-point value with an `i128` bit pattern and a 32-bit
fraction. Musical positions are converted to a `SamplePos` and rounded to a
frame exactly once, when a command is queued. Rounded deltas are never summed,
so rounding error cannot accumulate.

A `TimeSpec` (produced by `seconds`, `beats`, and `ticks`) is unit-tagged.
`seconds` converts through the negotiated sample rate; `beats` and `ticks`
convert through the tempo/TPB in force at the voice's activation position. A
time spec is captured once when the voice starts; later tempo changes do not
stretch an already-active envelope.

**Status:** Accepted.

## D2 — Audio configuration and fail-stop resources

`mtrak_core::audio::AudioConfig` carries the three bounded resources:
`lookahead_ms` (default `20`), `buffers` (default `256` mono channel buffers),
and `queue` (default `4096` timestamped commands). Parsing and formatting are
shared by the `--audio-*` flags and `:audio-*` commands, and a config value
carries the metadata a fail-stop diagnostic needs: the offending value, the
command-line option, and the colon command that raises the limit.

**Status:** Accepted.

## D3 — Explicit signal types and conversion rules

Graph signals are explicitly typed: scalar parameter, mono audio, or stereo
audio. Numeric literals and named inputs are scalar. A scalar may multiply a
mono or stereo signal. Scalar-only expressions are legal: literal-only
expressions are constant-folded at graph compilation, input-dependent ones are
evaluated once per voice at activation. Mono and stereo never convert
implicitly. The only implicit conversion is at the final mixer, where a mono
graph output is duplicated to left and right. Arbitrary multichannel layouts
and up/downmix nodes are deferred.

**Status:** Accepted.

## D4 — Liveness-based scratch-buffer reuse

The compiler computes scratch-buffer liveness for the acyclic graph language
and reuses buffers whose live ranges do not overlap. Every instruction fully
overwrites its output, so a reused buffer is never cleared on checkout. A graph
runtime's total buffer requirement is statically known and reserved before
publication. Feedback and side-effecting branches are deferred.

**Status:** Accepted.

## D5 — Block processing and the stereo mixer

PipeWire supplies audio quanta; graphs execute in blocks, not sample by sample.
Each command carries an absolute frame timestamp and is applied at its frame
offset within the block. Graph blocks honor activation and completion offsets
without physically splitting the quantum.

The final mixer produces stereo. Mono output is duplicated to both channels;
stereo output is mixed directly. Voices are summed with conservative fixed
master headroom and an emergency clamp to `[-1.0, 1.0]`. A configurable limiter
is deferred.

**Status:** Accepted.

## D6 — Polyphony and deterministic voice stealing

`poly` is a compile-time combinator that builds a fixed-size voice pool over a
single-voice graph. Stealing modes: `:oldest` terminates the oldest active
voice immediately, `:quietest` terminates the lowest-RMS voice from the
previous rendered quantum, and `:reject` drops the new voice without error or
playback stop. Immediate termination preserves the replacement voice's exact
timestamp. Equal RMS is resolved by oldest voice first. A new graph version
never steals voices belonging to an older version. `:reject` is an intentional
policy, not resource exhaustion, and is never reported as an error.

**Status:** Accepted.

## D7 — Timestamped SPSC command queue

Internal voice starts and external MIDI events share one timestamp-ordered,
bounded, single-producer/single-consumer lock-free command queue. The playback
thread is the sole producer and the PipeWire audio thread the sole consumer.
Commands at the same sample preserve producer emission order as their
deterministic tie-break. Queue exhaustion is a fail-stop diagnostic naming the
`--audio-queue` limit. The queue is never blocked on by either side.

**Status:** Accepted.

## D8 — Runtime versions, graph handles, and arenas

A published runtime version owns a distinct preallocated buffer arena and its
fixed voice pools. An opaque `GraphHandle` identifies a runtime version and
graph ID. Existing coroutines, queued commands, and voices retain their old
version's handle after reload; new invocations use the new version. Arenas are
allocated and zeroed off the audio thread, reserved with fallible allocation
inside the `--audio-buffers` budget; if old and new arenas cannot fit, reload
fails without replacing the active runtime. Old versions are reclaimed only
after no coroutine, queued command, or voice references them. Buffer exhaustion
is a fail-stop diagnostic naming the `--audio-buffers` limit.

**Status:** Accepted.

## D9 — Abstract clock and incremental lookahead renderer

The scheduler renders against an abstract clock (`now_frames` plus quantum
size). Live playback uses the PipeWire sample clock; offline MIDI export uses a
deterministic virtual sample clock. The whole-song prerender is replaced by an
incremental renderer that preserves coroutine and scheduler state, fills a
future horizon, and extends it as the clock advances. The lookahead defaults to
`20` ms and is rounded up to at least one complete quantum. Every logical
scheduler tick must run; missing an audio deadline is a fail-stop
scheduling-underrun diagnostic. Commands already queued stay valid across a
later reload.

**Status:** Accepted.

## D10 — Fennel DSP library over Rust primitives

The graph-building DSL and its verification are authored in Fennel, shipped as
a built-in library, not in Rust. Rust exposes only the low-level DSP primitives
(scalar constant, named scalar input, sine, ADSR, multiplication) plus the IR
compiler and engine. The Fennel library implements `graph`, `input`, `sine`,
`adsr`, `mul`, `poly`, `voice`, `midi->hz`, `seconds`, `beats`, and `ticks`,
along with type inference and checking, constant folding, input-schema
validation, ADSR range rejection, and user-facing diagnostics. This supersedes
the `PLAN.md` §3.3 note that a built-in DSP library is "not part of this
milestone."

A compiled graph global is an opaque, runtime-local `GraphHandle`, not a
transferable Lua object; the handle carries its runtime version and graph ID.

**Status:** Accepted.

## D11 — Graph construction context and fail-stop misuse

Graph constructors run only while a module is loaded or reloaded. A graph value
may be returned by ordinary Fennel helper functions. Calling a graph
constructor from `run` is an invalid-context runtime error: it stops playback,
retains the last valid runtime, and leaves playback stopped until explicitly
restarted. A compile/load/reload failure, by contrast, keeps the existing
runtime and playback running and shows the error in the Code screen. A missing
or unknown voice input is likewise a fail-stop runtime error.

**Status:** Accepted.

## D12 — One render pipeline, two sinks

Playback and MIDI export share one macro-execution, musical-time-conversion,
event-ordering, and command-generation pipeline. Only the sink differs: the
PipeWire sink consumes internal voice commands and external MIDI events; the
standard MIDI export sink writes external MIDI events and silently ignores
internal voice commands. Project files persist only Fennel source, module data,
macro calls, and existing project state; compiled IR, bytecode, arenas, clocks,
voices, and version state are rebuilt from source on load.

**Status:** Accepted.

## D13 — Output backend boundary and real-time rules

PipeWire integration is isolated behind an output backend boundary so the
scheduler, DSP IR, and fake process tests stay hardware-independent. The
process callback consumes the command queue, applies commands at their frame
offsets, renders and mixes voices, writes external MIDI events at their
offsets, and publishes real-time faults atomically. It never executes Fennel,
allocates, blocks on locks, or performs filesystem or network work. A fake
process clock/callback exercises the same command-application and DSP code as
the real backend.

**Status:** Accepted.

## D14 — Native PipeWire node

The native backend exposes one node with stereo audio output and one MIDI
output port, processed in the same PipeWire graph cycle. If a single stereo
port is not clean, two linked channel ports with `FL`/`FR` positions are used.
The node stays connected and silent while playback is stopped. A missing
connection at startup reports clearly. Sample-rate or quantum renegotiation
stops playback and reports that it must be restarted; a disconnect or
MIDI-buffer overflow publishes a real-time fault that the control side turns
into a fail-stop error.

**Status:** Accepted.

## D15 — Configuration surface

`--audio-lookahead-ms`, `--audio-buffers`, and `--audio-queue` are command-line
flags; `:audio-lookahead`, `:audio-buffers`, and `:audio-queue` are the matching
colon commands. Each reports its current value when called without an argument
and sets it when given one. Changing a limit may stop playback and reconfigures
the live runtime when possible; it never invalidates source graphs. All
real-time resource exhaustion is fail-stop and names the resource, its
command-line option, and its colon command.

**Status:** Accepted.

## D16 — Crate layout and the scheduler↔output contract

Two crates are added and one retired. `mtrak-dsp` is the hardware-independent
audio core: IR, compiler, interpreter, voices, mixer, polyphony, and the buffer
arena, plus a `runtime` module holding the scheduler↔output contract (command
types, SPSC queue, abstract clock, runtime-version publication). `mtrak-output`
is the backend boundary: process callback, fake backend, and the feature-gated
PipeWire node. `mtrak-midi` is retired; its real-time backend role is subsumed
by `mtrak-output`, while standard MIDI *file* import/export stays in
`mtrak-midi-io`.

The contract lives in `mtrak-dsp` because both the playback thread (the engine)
and the audio thread (the output) must name the same types, and `mtrak-dsp` is
the innermost crate both already depend on. Putting the contract in
`mtrak-output` would force the engine and the export path to depend on the
backend crate; putting it in the engine would force the output to depend on the
Fennel runtime. If the contract outgrows one module, it can be split into its
own crate without changing the boundary.

**Status:** Accepted.

## D17 — Every graph is triggerable; a bare graph is a one-voice pool

`voice` accepts any graph handle. A bare `graph` is implicitly a one-voice
`:oldest` pool — a retriggering monophonic synth: a new `voice` immediately
steals the sounding one. `poly n mode` re-wraps a graph with an explicit pool
size and mode. Internally a graph is always `(compiled, voices, mode)`, so the
runtime materializes exactly one voice pool per graph per version and needs no
special case for the monophonic form.

The pool is created once per graph per runtime version — never per `run`
invocation and never per `voice` call. `voice` only validates the parameter
table, builds a fixed-slot command, and starts a voice in the existing pool.
This extends D6 without replacing it: `poly` stays the explicit polyphony knob,
and a bare graph is simply `poly 1 :oldest` by default.

**Status:** Accepted.

## D18 — The playback thread is the application (TUI) thread

PLAN §5.1 calls for a dedicated playback thread that owns macro coroutine
execution. The embedded Fennel/Lua runtime is `!Send` (`mlua::Lua` plus the
`Rc`/`RefCell`-based `MacroRuntime`), so macro coroutines cannot move to a
separate OS thread without changing the whole runtime design. The application
thread therefore *is* the playback thread: it owns the macro runtime, runs each
declared macro tick, renders ahead of the audio clock, and fills the command
queue. The PipeWire callback stays the separate, allocation-free audio thread,
so the playback/audio separation the plan requires is preserved; only the "one
more OS thread beyond the UI" reading is dropped.

**Status:** Accepted. The Fennel runtime's thread-affinity is the constraint;
revisiting it would mean making the macro runtime `Send`, which is a separate,
much larger change.

## D19 — Runtime reload is a lock-free handoff with multi-version voices

A runtime version carries only its compiled graphs (immutable, `Arc`-shared).
The audio-thread execution state — the prepared voice pools and the scratch
arena for a version — is built entirely on the control side and handed to the
audio thread through a bounded `rtrb` ring of `PreparedState` values
(`RuntimePublisher`). The audio thread adopts at most one version per quantum;
the superseded version is returned through a second ring for the control thread
to drop. Nothing on the audio thread allocates, locks, or frees.

Superseded versions keep rendering their already-active voices, so a reload
never cuts a sounding voice (D8's "old and new coexist"). A draining version is
retired once its last voice finishes. A voice command naming a version older
than the current one is dropped silently as stale; only a current/future
version with an unknown graph raises `Fault::UnknownGraph`.

**Status:** Accepted. The buffer budget (`RuntimeManager`) counts every version
still referenced by the audio thread, so `--audio-buffers` still bounds total
coexistence.

## D20 — External MIDI stays on the control side for this milestone

The unified queue can carry external MIDI commands, and the audio engine can
write them through a `MidiPort` (with `Fault::MidiOutput`/`MidiOverflow`). The
native PipeWire MIDI output stream is still unimplemented (it needs the SPA
control-midi pod encoding that `libspa` does not wrap), so the only working MIDI
backend is the existing `mtrak-midi` / `midir` one, which is not real-time-safe
and is not `Send`.

Rather than move a non-RT backend onto the audio thread, the application renders
external MIDI from the playback sink on the control thread (audition and
rendered playback events) while internal voice commands go to the audio queue.
`mtrak-midi` is therefore *not* retired yet. When the native PipeWire MIDI
stream lands, the audio engine's `MidiPort` becomes the single MIDI path and
`mtrak-midi` can be removed.

**Status:** Accepted, with the native PipeWire MIDI stream outstanding (D14).

## D21 — The wall-clock playback path renders the backlog

`Renderer::advance` treats "the clock outran the horizon" as a fail-stop
scheduling underrun, which is right for a live audio clock. The no-backend
(wall-clock) path has no such deadline, so `Playback::advance_virtual` renders
whatever backlog a stalled UI left behind instead of stopping. The application
uses the guarded path whenever an audio clock is connected and the unguarded
path otherwise (which is also what the TUI tests exercise).

**Status:** Accepted.

## D22 — The native PipeWire MIDI stream, and `mtrak-midi` is retired

D20 deferred the native MIDI stream and kept `mtrak-midi`/`midir` on the control
side. That is now superseded: the native node owns both streams.

PipeWire MIDI is an `application/control` stream. Its buffer data is a
`spa_pod_sequence` of `SPA_CONTROL_Midi` controls whose value is a
`SPA_TYPE_Bytes` pod; each control's offset is in sample frames. `libspa` does
not wrap the sequence layout, and the crate forbids `unsafe`, so
`mtrak-output::midi_pod` lays the bytes out by hand. This was validated against
a running daemon: the node negotiates `Stream/Output/Midi`, and `pw-mididump`
decodes byte-MIDI events — including sub-quantum offsets — correctly. (Modern
PipeWire also accepts UMP; byte-MIDI is still the documented, compatible form
for MIDI 1.0 and is what the engine carries.)

Audio and MIDI need separate streams (one format each), so the two process
callbacks share a bounded `rtrb` ring: the audio callback pushes each external
message with its sample offset (`MidiBridge`, a `MidiPort`), and the MIDI
callback drains it and encodes the sequence (`MidiBridgeSink`). Nothing in
either callback allocates or locks. A full ring or oversized buffer raises the
existing `Fault::MidiOverflow`; the audio-thread path is otherwise unchanged.

With this, `mtrak-midi` has no remaining role and is removed from the workspace:
external MIDI (audition, panic, and rendered playback events) travels the same
command queue as internal voices, exactly like D12's unified pipeline. The
`:port list` / `:port select` commands are removed with it — under PipeWire,
MIDI routing is graph management (`pw-link`), not an in-application port list.

**Status:** Accepted. Supersedes the "not retired yet" clause of D20.
