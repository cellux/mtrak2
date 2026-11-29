# All pattern slots are macro calls

## Purpose

This document specifies the redesign that makes every non-empty pattern-grid
slot a four-byte `MacroCall`: one macro ID followed by three argument bytes.
It describes the intended behavior, implementation boundaries, persistence
rules, and verification strategy. Ordered implementation phases,
design decisions, and completed-work history belong in `PHASES.md`,
`DECISIONS.md`, and `DIARY.md` respectively.

## 1. Goals

Implement a unified event model for pattern data:

- represent every non-empty pattern slot as `Option<MacroCall>`;
- use the four-byte layout `[macro-id, arg1, arg2, arg3]`;
- reserve macro `0x00` for the setup/library module and the default MIDI
  bridge;
- have the default module `0x00` `run` invoke the existing `(emit ...)` API,
  turning its three arguments into a runtime MIDI event without recursively
  creating another macro call;
- allow module `0x00` to override that default `run` implementation;
- change all built-in and user macro functions to
  `[ctx arg1 arg2 arg3]`;
- retain runtime `MacroAction::Emit(Event)` as an execution-time effect,
  separate from pattern-slot storage;
- expand user macro IDs to `0x40`–`0xFF`, leaving built-ins in `0x01`–`0x3F`;
- convert ordinary MIDI imports into macro calls;
- collect imported events that cannot fit into three MIDI bytes and generate
  a user module `0x40` that dispatches them by a one-byte argument;
- reject ordinary MIDI imports requiring more than 256 distinct long-event
  payloads;
- ignore rendered MIDI events when an input file contains authoritative mtrak
  metadata chunks;
- continue saving mtrak metadata together with a complete rendered MIDI
  fallback;
- keep standard MIDI export as a render-only operation;
- expand the pattern grid's event portion from six to eight nibbles;
- remove the `:event` command and its Enter-key event editor;
- add an optional pure `display` function to macro modules;
- keep the macro ID's two hexadecimal characters visible and let `display`
  control only the six argument characters;
- provide an implicit default `display` for module `0x00` that renders MIDI
  arguments according to their status and shows unused MIDI bytes as `·`;
- cache display results so normal frame rendering does not repeatedly execute
  Fennel code; and
- make invalid display results visibly obvious with a fire-marker rendering
  that remains inside the fixed six-terminal-cell argument field.

## 2. Scope and representation

### 2.1 Pattern slots

Change `mtrak-core::composition::Slot` from an `Event` field to:

```rust
pub struct Slot {
    pub event: Option<MacroCall>,
    pub offset: u32,
}
```

An empty slot has `event: None` and offset zero. A non-empty slot always has
exactly four bytes. Pattern mutation, timing, copying, undo, metadata
serialization, and grid editing operate on this representation.

`mtrak-core::event::Event` remains the runtime/import/export event model. It
continues to represent typed channel events, system events, metadata, SysEx,
wire data, and runtime output. `MacroAction::Emit(Event)` remains the
scheduler's runtime emission effect. Pattern storage no longer stores direct
channel or complex `Event` values.

`MacroCall` gains a third argument and four-byte helpers. Its public byte and
argument APIs, equality, formatting, and tests must reflect
`[id, arg1, arg2, arg3]`.

### 2.2 Macro ID ranges and modules

The ranges become:

- `0x00`: setup/library module plus implicit raw-MIDI bridge;
- `0x01`–`0x3F`: built-in modules;
- `0x40`–`0xFF`: user modules;
- no macro ID is reserved merely because it is `0x80` or greater.

The setup module is still implicitly loaded and executed once for command
registration and other initialization. If module `0x00` does not define
`run`, the runtime supplies the default MIDI bridge. If it does not define
`display`, the runtime supplies the default MIDI display. A module `0x00`
source may override either function independently. Other modules without
`run` are invalid when invoked and produce a runtime diagnostic.

The default module template therefore contains no `run` or `display`
function. Built-in and user module sources use:

```fennel
(fn run [ctx arg1 arg2 arg3] ...)
```

and may optionally define:

```fennel
(fn display [ctx arg1 arg2 arg3] ...)
```

### 2.3 MIDI bridge and runtime effects

The existing Fennel global `(emit status data1 data2)` remains the public
macro API. It directly queues a `MacroAction::Emit` runtime effect. It does
not create a pattern `MacroCall` and does not invoke the macro dispatcher.

The raw-MIDI conversion used by `emit` must infer the exact wire length from
the status and event framing. Every valid MIDI/wire event whose complete wire
encoding fits in three bytes—including short system-common, realtime, short
SysEx, and short SMF-escape forms—is represented through `0x00`. Anything
whose complete encoding exceeds three bytes is represented through the
import-generated `0x40` dispatcher. For shorter messages, pattern calls use
zero-filled unused arguments; `emit` ignores padding according to the status
or framing rules and rejects malformed forms through the diagnostic path.

The default module-`0x00` run is equivalent to calling `(emit arg1 arg2
arg3)`. A pattern call `[0x00, status, data1, data2]` therefore enters the
normal macro dispatch path, invokes module `0x00`'s resolved `run`, and emits
runtime MIDI through `MacroAction::Emit`.

### 2.4 Display contract

The display function receives the same context shape as `run`:
`track`, `tick`, `seed`, and `settings`. Context construction must be shared;
there must not be a display-only context type. In the grid, `tick` is the
slot's absolute tick derived from row and offset, and `track` is the slot's
track.

A successful `display` result controls the six-character argument portion.
The grid always renders the macro ID as two raw uppercase hexadecimal
characters, producing an eight-terminal-cell event field. Results shorter than
six characters are right-padded with `·`; results whose terminal width would
exceed six cells are invalid. The default `0x00` display returns uppercase
MIDI bytes and `·` for data bytes not required by the status, for example:

- `00903C64` for Note On;
- `00C005··` for Program Change.

Display is required to be pure/deterministic. Results are cached by the macro
call and the complete context values exposed to display. The cache is
invalidated whenever macro modules or the runtime are reloaded. Missing
`display` on non-`0x00` modules means raw eight-nibble rendering. A display
runtime error or invalid-width/invalid-character result becomes an internal
invalid-display sentinel. The UI renders that sentinel with fire markers in
the six-cell argument field, truncating/padding marker output as needed so
track alignment is never broken; the sentinel is never stored in project data.
The macro ID remains visible even for invalid cells.

Incomplete active edit buffers are rendered from their temporary nibble
buffers rather than invoking `display`, so editing remains responsive and
preserves the distinction between populated and unpopulated nibbles.

## 3. MIDI and SMF import/export

### 3.1 Ordinary MIDI import

`mtrak-midi-io` must convert each imported event into a pattern macro call.
Channel and wire events whose complete MIDI representation fits in three bytes
become module-`0x00` calls with status and data bytes as arguments; unused
arguments are zero-filled.

Events that do not fit into three bytes are collected by exact event kind and
payload. Identical long payloads reuse one dispatch ID. IDs are assigned in
first-seen order. Each occurrence becomes:

```text
[0x40, dispatch-id, 0x00, 0x00]
```

The import generates an authored user module `0x40` whose run function has the
uniform signature `[ctx arg1 arg2 arg3]` and dispatches on `arg1`. The generated
branches use existing high-level emission APIs such as `emit-sysex`,
`emit-meta`, and equivalent APIs where practical, preserving the original
runtime event kind and payload. The generated source is part of the in-memory
project and is persisted in mtrak metadata.

If more than 256 distinct long payloads are required, import fails with a load
error. No partial imported project is committed.

### 3.2 mtrak project loading

If any valid authoritative mtrak metadata chunks are present, load restores
the project and ignores the ordinary rendered MIDI event stream, including the
fallback track. Metadata must encode four-byte macro calls and the expanded
module-ID range. The metadata format version is advanced; compatibility with
older three-byte mtrak chunks is not required.

If no authoritative chunks are present, the file is treated as an ordinary
MIDI file and imported using the conversion above.

### 3.3 Saving and standard export

Saving an mtrak project continues to:

1. serialize authoritative project metadata, patterns, offsets, and module
   sources into sequencer-specific chunks; and
2. render the complete composition through the macro engine and write those
   runtime MIDI events as a marked fallback track.

Standard export continues to omit mtrak chunks and writes only the rendered
MIDI events.

## 4. Engine and runtime changes

- Adapt scheduling/rendering so pattern slots yield `MacroCall`s to the macro
  dispatcher rather than direct `Event` values.
- Remove `Event::Macro` from the runtime event enum. The scheduler's due queue
  carries macro calls in a dedicated call-only representation; emitted runtime
  events remain `MacroAction::Emit(Event)` and `TimedEvent` output values.
- Retain runtime `Event` handling for emissions, MIDI sinks, SMF writing, tempo
  changes, and diagnostics.
- Update the macro factory/runtime to pass `[ctx arg1 arg2 arg3]` in the new
  order.
- Supply module-`0x00` defaults for `run` and `display` when the source does
  not provide them, while still executing setup initialization.
- Add cached display invocation to the runtime/source boundary used by the
  TUI; reloads must atomically replace runtime state and invalidate display
  cache entries. Prefer a read-only display environment in which `emit`,
  `wait`, `trigger`, `stop-track`, and setting mutation are unavailable while
  preserving the normal context shape. If a separate restricted environment
  would materially complicate the runtime or make rendering slow, use the
  normal environment as a documented best-effort fallback and rely on the
  purity contract.
- Update built-in modules, generated module templates, runtime tests, and
  module-ID validation for `0x40`–`0xFF` user modules.
- Keep `MacroAction` as the post-resume effect collection mechanism so macro
  callbacks do not mutate the scheduler while it is iterating active macros.

## 5. Pattern-grid and editing changes

- Increase the event nibble count from six to eight and keep the optional
  offset field at four nibbles.
- Store and edit generic four-byte macro calls; no status-byte/type validation
  is performed by the grid editor beyond zero-filling incomplete edits on
  commit.
- Render committed cells as raw macro ID plus either module display output or
  raw argument bytes.
- Keep cursor, selection, brush, clipboard, copy/paste, undo, and redo mapped
  to eight event nibbles.
- Record keyboard notes as `[0x00, 0x90, note, velocity]`; audition remains a
  direct runtime Note On.
- Derive note-entry channel and velocity defaults from preceding module-`0x00`
  MIDI calls; non-MIDI macro calls do not provide note defaults.
- Render offsets in a dim gray style distinct from event characters, while
  preserving cursor, invalid-offset, selection, brush, and playback styling.
- Remove `:event` parsing, command execution, completion/help text, the
  `OpenEventEditor` action, its Enter binding, and related tests.
- Remove old opaque-event cell rendering because every non-empty slot is now a
  macro call.

## 6. Persistence and API surface updates

Update all code that assumes three-byte inline events or direct slot `Event`
values, including:

- `mtrak-core` event and composition helpers;
- metadata encoding/decoding and format versioning;
- MIDI import/export and rendering;
- engine scheduling and macro runtime;
- TUI app state, edit buffers, clipboard, commands, keymap, and UI;
- built-in module and setup templates;
- the REPL pattern/event API; and
- documentation/comments/tests describing event sizes, module ranges, and
  event storage.

The public runtime event API may continue to expose typed `Event` values for
sinks and exporters. The persistent pattern API, grid model, and REPL slot API
must expose only `MacroCall`/`Option<MacroCall>`; runtime event constructors
remain internal to execution and export paths.

## 7. Verification strategy

The implementation is complete only when tests cover:

- four-byte macro-call construction, byte round trips, and three arguments;
- empty and populated optional slots, zero-filled edit commits, and offsets;
- all updated macro-ID range predicates and user-module validation;
- uniform `[ctx arg1 arg2 arg3]` invocation for built-ins and user modules;
- default and overridden module-`0x00` run behavior;
- direct `emit` runtime effects without recursive macro invocation;
- MIDI status-length handling, padding, malformed status diagnostics, and all
  three-byte message forms;
- default and custom display functions, shared context values, short-result
  dot padding, terminal-width alignment, display cache invalidation,
  missing-display raw fallback, and invalid-display fire markers;
- ordinary MIDI import conversion, deterministic deduplication, generated
  `0x40` dispatch source, long-payload overflow, and event-kind preservation;
- authoritative mtrak metadata taking precedence over rendered fallback MIDI;
- four-byte metadata save/load round trips and standard export behavior;
- grid rendering, cursor/selection/clipboard behavior across eight nibbles,
  dim offsets, note recording, and removal of `:event`/Enter editing; and
- end-to-end playback, saving, loading, and rendering of imported and authored
  projects.

All Rust code should remain formatted and pass the repository's lint, unit,
and integration test suites before implementation is considered complete.
