# Implementation phases

## Purpose

This file turns `PLAN.md` into an ordered set of implementable,
independently testable phases. A phase is finished and then never changed;
implementation progress belongs in the append-only `DIARY.md`, while durable
design decisions belong in `DECISIONS.md`.

## How to read a phase

Each phase names the crates it changes and the command that proves it is done.
Because the plan changes a core type that every crate depends on, the workspace
does not compile as a whole until the final integration phase. Intermediate
phases therefore prove themselves at crate scope:

- Rust: `cargo test -p <crate>`
- The phase's own notes list the exact commands.

A phase is not finished until its proof command is green and the phase is
recorded in `DIARY.md`.

## Phase 1 — Core macro-call representation

Crates: `mtrak-core`.

Work:

- `MacroCall` becomes `{ id, arg1, arg2, arg3 }` with `new`, `args() -> [u8;3]`,
  `bytes() -> [u8;4]`, and `from_bytes([u8;4])`.
- `Slot.event` becomes `Option<MacroCall>`; empty means `None` and offset zero.
- Macro ID ranges: setup/bridge `0x00`, built-ins `0x01`–`0x3F`, user
  `0x40`–`0xFF`; `is_reserved` no longer exists and `USER_MAX` is `0xFF`.
- Remove `Event::Macro`, `EventClass`, `Event::class`, `Event::inline_hex`,
  `Event::to_event_bytes`, `Event::from_event_bytes`; `Event` is the
  runtime/import/export model only.
- `modules.rs` user-module range becomes `0x40`–`0xFF`; no reserved range.
- Update `composition.rs`, `event.rs`, and their tests.

Proof: `cargo test -p mtrak-core`.

## Phase 2 — Engine scheduling and macro runtime

Crates: `mtrak-engine`.

Work:

- Scheduler carries `MacroCall` in a call-only `Due` representation; slots feed
  the dispatcher, never `Event`.
- Macro modules use the uniform `[ctx arg1 arg2 arg3]` signature, including
  built-ins `01`/`02`.
- `MacroCtx` exposes the four arguments to the runtime.
- Module `0x00` is the implicit raw-MIDI bridge: when it does not define `run`,
  the runtime supplies `(emit arg1 arg2 arg3)`; when it does, the authored
  `run` overrides it.
- `emit` queues `MacroAction::Emit` directly and never recurses into the
  dispatcher.
- Add a cached `display` invocation boundary (`MacroRuntime::display`) with a
  restricted environment, an implicit module-`0x00` default display, a
  missing-display raw fallback, and an invalid-display sentinel.
- `RuntimeMacroFactory` and built-in dispatch resolve `0x00` and the whole
  `0x40`–`0xFF` user range.

Proof: `cargo test -p mtrak-engine`.

## Phase 3 — MIDI I/O and metadata

Crates: `mtrak-midi-io`.

Work:

- Metadata version 2; patterns serialize four-byte macro calls and the expanded
  module range.
- Ordinary MIDI import converts each event into a pattern macro call: messages
  whose complete wire encoding fits three bytes become `[0x00, ...]` calls;
  longer events are deduplicated by exact kind/payload into
  `[0x40, dispatch-id, 0x00, 0x00]` calls and an authored user module `0x40`
  dispatcher is generated.
- More than 256 distinct long payloads fails the import with no partial commit.
- Loading prefers authoritative mtrak metadata over the rendered fallback.
- Saving still writes metadata plus a rendered fallback; standard export stays
  render-only.

Proof: `cargo test -p mtrak-midi-io`.

## Phase 4 — TUI pattern grid and display

Crates: `mtrak-tui`.

Work:

- Event field grows from six to eight nibbles (`EVENT_NIBBLES = 8`); the offset
  stays four nibbles.
- The grid stores/edits generic four-byte macro calls with no status/type
  validation; incomplete edits zero-fill on commit.
- Remove the `:event` command, its parser and tests, `OpenEventEditor`, its
  Enter binding, and the opaque complex-event rendering.
- Add display rendering: macro ID always two raw hex characters, then the
  module display result (or raw argument bytes), padded with `·`; invalid
  displays render as a fire-marker sentinel inside six cells.
- Add a display cache keyed by macro call plus exposed context, invalidated on
  runtime reload.
- Note recording writes `[0x00, 0x90, note, velocity]` and derives channel and
  velocity defaults from preceding `0x00` calls.
- Render offsets in dim gray, distinct from event characters.

Proof: `cargo test -p mtrak-tui`.

## Phase 5 — REPL pattern/event API

Crates: `mtrak-repl`.

Work:

- The slot API exposes `MacroCall`/`Option<MacroCall>` only.
- Lua event tables for patterns describe macro calls; the runtime `Event`
  constructors remain available only on execution/export paths.

Proof: `cargo test -p mtrak-repl`.

## Phase 6 — Integration, docs, and full verification

Crates: `mtrak`, workspace, docs.

Work:

- Update the binary's `MacroSource` implementation for display and the expanded
  ranges.
- Update end-to-end tests and any remaining `Event::Macro`/three-byte
  assumptions.
- Run `cargo fmt --check`, `cargo clippy --workspace --all-targets`, and
  `cargo test --workspace`.
- Reconcile `PLAN.md`'s verification checklist and record the result in
  `DIARY.md`.

Proof: `cargo test --workspace && cargo clippy --workspace --all-targets`.
