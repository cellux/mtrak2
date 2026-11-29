# Design decisions

## Purpose

This file records the durable design decisions that shape implementation
across multiple phases. Decisions are never deleted: when an answer changes,
the old decision is marked `superseded by Dn` and a new decision is added.
Ordered work belongs in `PHASES.md`, and completed-work history belongs in
`DIARY.md`.

## D1 — Slot stores an optional four-byte macro call

`mtrak_core::composition::Slot` is `{ event: Option<MacroCall>, offset: u32 }`.
An empty slot has `event: None` and `offset: 0`; a non-empty slot always has a
four-byte call. Pattern storage never holds a typed runtime `Event`.

## D2 — `Event` is the runtime/import/export model only

`Event::Macro` is removed. `Event` still describes channel events, system
events, metadata, SysEx, wire data, and runtime output, and it remains the type
of `MacroAction::Emit` and `TimedEvent`. Pattern persistence, the grid model,
and the REPL slot API expose `MacroCall`/`Option<MacroCall>` exclusively.

## D3 — Macro ID ranges

`0x00` is the setup/library module and the implicit raw-MIDI bridge;
`0x01`–`0x3F` are built-ins; `0x40`–`0xFF` are user modules. No ID is reserved
merely because it is `0x80` or greater, so the old `is_reserved` predicate and
the `0x80` ceiling are gone.

## D4 — Uniform macro signature `[ctx arg1 arg2 arg3]`

Every macro `run` (and optional `display`) receives the context first, then
three argument bytes. Module `0x00` supplies a default `run` equivalent to
`(emit arg1 arg2 arg3)` and a default `display` rendering MIDI arguments; an
authored module `0x00` may override either independently.

## D5 — `emit` is a direct runtime effect

The Fennel `(emit status data1 data2)` queues `MacroAction::Emit(Event)`
directly. It never constructs a pattern `MacroCall` and never re-enters the
macro dispatcher.

## D6 — Display results are six cells wide and cached

The grid always draws the macro ID as two raw uppercase hex characters. A
module's `display` result controls the following six cells; results shorter
than six are right-padded with `·`, and a result whose terminal width exceeds
six cells is invalid. Display is pure; results are cached by macro call plus
the exposed context values and invalidated on runtime reload. A missing
non-`0x00` display falls back to raw argument bytes. An error or invalid result
becomes an internal fire-marker sentinel that is never persisted.

## D7 — Imported long events become an authored `0x40` dispatcher

MIDI events whose complete encoding fits three bytes import as `[0x00, ...]`
calls. Longer events are deduplicated by exact kind and payload, assigned
first-seen dispatch IDs, and stored as `[0x40, dispatch-id, 0x00, 0x00]`. Import
generates an authored user module `0x40` that dispatches on `arg1` using the
high-level emission APIs. More than 256 distinct payloads fails the import with
no partial project committed.

## D8 — Metadata version 2

The metadata format is bumped to version 2 to carry four-byte macro calls and
the expanded module range. Compatibility with version-1 three-byte chunks is
not required; authoritative chunks always win over the rendered fallback.
