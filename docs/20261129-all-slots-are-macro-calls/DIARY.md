# Implementation diary

## Purpose

This file is the append-only, timestamped log of completed implementation
work. Earlier entries must never be edited. Pending work is maintained in one
`HANDOFF` section at the end of the file and updated before every context
flush. Ordered work belongs in `PHASES.md`, and durable design choices belong
in `DECISIONS.md`.

## 2026-11-29 — Phase 1 complete: core macro-call representation

Crates: `mtrak-core`.

- `MacroCall` now carries `{ id, arg1, arg2, arg3 }` with `new`, `from_bytes`,
  `args() -> [u8; 3]`, and `bytes() -> [u8; 4]`.
- `Slot.event` is `Option<MacroCall>`; empty slots have `None` and offset zero.
  `Pattern::set_event` became `Pattern::set_call`.
- Macro ranges: setup/bridge `0x00`, built-ins `0x01`–`0x3F`, user
  `0x40`–`0xFF`; `is_reserved` is gone and `USER_MAX` is `0xFF`.
- Removed `Event::Macro`, `EventClass`, `Event::class`, `Event::inline_hex`,
  `Event::to_event_bytes`, and `Event::from_event_bytes`; `Event` is now the
  runtime/import/export model only.
- `modules.rs` user range is `0x40`–`0xFF`; `is_reserved_module` is gone.
  `MODULE_TEMPLATE` (module `00`) defines neither `run` nor `display`;
  `USER_MODULE_TEMPLATE` supplies a `run` for lazily created user modules.

Proof: `cargo test -p mtrak-core` (42 passed).

## HANDOFF

Phases 2–6 remain. The workspace as a whole does not compile until Phase 6;
`mtrak-engine`, `mtrak-midi-io`, `mtrak-tui`, `mtrak-repl`, and `mtrak` still
reference the old three-byte/`Event::Macro` model.

## 2026-11-29 — Phase 2 complete: engine scheduling and macro runtime

Crates: `mtrak-engine`.

- The scheduler's due queue carries `MacroCall` directly; pattern slots are
  dispatched as macro calls and never as typed `Event`s.
- Every macro `run` uses `[ctx arg1 arg2 arg3]`; the built-ins `01.fnl`/`02.fnl`
  and the Lua invocation wrapper were updated, and `LuaMacro` carries the third
  argument.
- Module `0x00` is the implicit raw-MIDI bridge. When it authors no `run`, a
  `BridgeMacro` turns its three bytes into one `MacroAction::Emit`; when it does,
  the authored `run` wins.
- `emit` now infers the exact wire length from the status (`wire_event`) and
  pushes a diagnostic for malformed forms instead of constructing a recursive
  call.
- `MacroRuntime::display` invokes a module's optional `display`, supplies the
  implicit module-`00` MIDI display (`903C64`, `C005··`, `F8····`), reports
  `NoDisplay`/`Error`, and caches results by call plus exposed context. Module
  source changes and `reload` invalidate the cache. Display runs in the normal
  environment as a documented best-effort fallback, discarding collected actions.
- `create_macro` accepts `0x00`, defined built-ins, and the whole `0x40`–`0xFF`
  user range; undefined built-ins are rejected.

Proof: `cargo test -p mtrak-engine` (71 passed).

## HANDOFF

Phases 3–6 remain. `mtrak-midi-io`, `mtrak-tui`, `mtrak-repl`, and `mtrak` still
reference the old three-byte/`Event::Macro` model and do not compile.

## 2026-11-29 — Phase 3 complete: MIDI I/O and metadata

Crates: `mtrak-midi-io`.

- Metadata format version is 2; slots serialize as an optional four-byte macro
  call (`write_call`/`read_call`), and `MODULE_TEMPLATE` remains the module-`00`
  default.
- Ordinary MIDI import converts each event into a macro call. Channel, one-byte
  SysEx, and short wire events become module-`00` calls with zero padding;
  longer events are deduplicated by exact kind/payload into
  `[0x40, dispatch-id, 0x00, 0x00]` calls.
- Import authors a user module `0x40` whose `run` dispatches on `arg1` and
  re-emits through `emit-sysex`/`emit-meta`/`emit-escape`/`emit-wire`. The engine
  gained the `emit-escape` and `emit-wire` APIs.
- More than 256 distinct long payloads fails the import before any project is
  committed.
- Authoritative metadata still wins over the rendered fallback; saving still
  writes metadata plus the rendered fallback, and standard export stays
  render-only.

Proof: `cargo test -p mtrak-midi-io` (22 passed).

## HANDOFF

Phases 4–6 remain. `mtrak-tui`, `mtrak-repl`, and `mtrak` still reference the
old three-byte/`Event::Macro` model and do not compile.

## 2026-11-29 — Phase 4 complete: TUI grid and display

Crates: `mtrak-tui`.

- The event field is eight nibbles (`EVENT_NIBBLES = 8`); the offset stays
  four. `CellEdit` edits generic four-byte calls with no status/type
  validation, zero-filling incomplete commits.
- The `:event` command, its parser/tests, the `OpenEventEditor` action, its
  Enter binding, and the opaque complex-event rendering are removed.
- Cells render two raw macro-ID characters plus six argument cells: the
  module `display` result, the raw argument bytes when it has no display, or a
  `🔥🔥🔥` sentinel (exactly six cells) for an invalid result. A display cache
  lives in the runtime.
- Note recording writes `[0x00, 0x90, note, velocity]` and derives channel and
  velocity defaults from preceding module-`00` calls.
- The brush stages were renamed `Eight`/`Twelve` and expanded to the eight- and
  twelve-nibble cell/offset spans; offsets render dim gray; selection, cursor,
  and brush columns follow the wider cells.
- `MacroSource` gained a `display` hook; the REPL test source and the binary
  implement it.

Proof: `cargo test -p mtrak-tui` (179 passed).

## 2026-11-29 — Phase 5 complete: REPL slot API

Crates: `mtrak-repl`.

- `mtrak.events` now builds macro-call tables (`empty`, `macro`, and the
  channel shorthands `note-on`/`note-off`/`control-change`/`program-change`).
- `patterns.get-slot`, `patterns.set-slot`, `patterns.events`, and
  `patterns.set-slots` read and write `Option<MacroCall>` only.

Proof: `cargo test -p mtrak-repl` (82 passed).

## HANDOFF

Phase 6 remains: the `mtrak` binary, end-to-end tests, formatting, and the
final workspace-wide suite.

## 2026-11-29 — Phase 6 (in progress): integration and full verification

- The `mtrak` binary's `MacroRuntimeSource` now implements the `display` hook by
  delegating to `MacroRuntime::display`, so the TUI grid shows module display
  output.
- End-to-end tests, the MIDI backend tests, and the remaining three-byte
  assumptions were migrated to macro calls; `cargo test --workspace` is green
  (all crates) with no warnings from `cargo build --workspace --all-targets`.
- Updated stale comments/range checks: REPL user-module creation accepts
  `0x40`–`0xFF`, and module-range docs say `40`–`FF`.
- Added engine coverage for short system-common/realtime/sysex `emit` forms and
  malformed-status diagnostics.

Remaining: run `cargo fmt --check` and `cargo clippy --workspace --all-targets`
once the rebuilt sandbox image provides them, then reconcile `PLAN.md`'s
verification checklist and close Phase 6.

Follow-up on Phase 4/6: the `+` offset separator now shares the dim-gray
foreground of the offset nibbles (and the invalid-offset red), and a UI test
(`offsets_render_dim_gray_and_keep_their_separator`) covers it. TUI suite is
now 180 passing.

## 2026-11-29 — Phase 6 complete: verification gate

- `cargo fmt --all -- --check` is clean (sources reformatted once).
- `cargo clippy --workspace --all-targets -- -D warnings` is clean.
- `cargo test --workspace` is green: 42 core, 72 engine, 22 midi-io, 5 midi,
  180 tui, 62 repl, 20 repl-http, 12 e2e, 3 update-fennel, 11 binary.
- `make verify` passes end to end.

The plan in `PLAN.md` is implemented. Every checklist item is covered by a
test:

- 4-byte macro calls, optional slots, zero-filled commits, offsets — core,
  `edit`, `composition`.
- macro-ID ranges and user-module validation — core, engine.
- `[ctx arg1 arg2 arg3]` for built-ins/user modules, module-`00` default and
  overridden `run`, direct `emit` — engine.
- MIDI status length/padding/malformed diagnostics, all short forms — engine.
- default/custom/missing/invalid display, shared context, dot padding, width
  alignment, cache invalidation — engine, tui.
- import conversion, dedup, generated `0x40`, overflow, event-kind
  preservation — midi-io.
- metadata precedence, 4-byte save/load, render-only export — midi-io, e2e.
- 8-nibble grid, cursor/selection/clipboard, dim offsets, note recording,
  `:event`/Enter removal — tui.
- end-to-end playback/save/load/render — e2e.

## HANDOFF

No pending work. All six phases are complete and the verification gate passes.

## 2026-11-29 — Cleanup/simplification pass

Removed code that the redesign left unused, and tightened a few names:

- `mtrak-core`: dropped `EventError::InvalidWire`, `Event::is_empty`,
  `ChannelMessage::new`, `ChannelMessage::inline_hex` (+ `push_hex_byte`),
  `ChannelKind::name`, `modules::is_setup`, and `modules::is_user_module`.
- `mtrak-engine`: dropped `MacroRuntime::fennel_version`, `Engine::set_max_tick`,
  and the unused engine `Sink` trait/`Engine::set_sink`/`sink` field; renamed
  `MacroError::ReservedMacro` to `MacroError::UndefinedMacro`; collapsed the
  duplicate `pattern_with_macro` test helper onto `pattern_with_call`.
- `mtrak-midi`: dropped `EngineSink` (and its `manager`/`manager_mut`
  accessors); moved the now test-only `mtrak-engine` dependency to
  `[dev-dependencies]`.
- `mtrak-midi-io`: dropped `smf::is_fallback`.
- `mtrak-repl`: dropped the leftover `channel_kind_name`/`channel_kind_from_name`
  and the `_event_type_marker` dead-code shim.
- `mtrak-tui`: dropped `App::{set_record_step, note_chromatic, set_code_scroll,
  repl_stop_playback, repl_select_pattern, repl_delete_module}`,
  `CellEdit::nibble_count`, and `UndoStack::{capacity, redo_len}`; renamed a
  stale `event` local in `cell_display` to `field`.

`make verify` (fmt-check + clippy `-D warnings` + workspace tests) is green.

## 2026-11-29 — Terminology unification

Applied the agreed term review (see D9). The mechanical renames were:

- `mtrak_core::macros` now merges `event::macro_id` + `modules`; `SETUP` exists
  once, and `is_builtin`/`builtin_source` replace their `*_module` twins.
- `Instance` → `PatternInstance`; `RegisteredCommand` → `ProjectCommand` (TUI
  re-exports the engine type); `MacroSource` → `MacroHost`;
  `MacroRuntimeSource` → `MacroRuntimeHost`.
- `Slot.event`/`CellEdit.event`/`EVENT_NIBBLES`/`try_call`/`finalize_call`/
  `event_text`/`call_nibbles`/`slot_event` → `value`/`VALUE_NIBBLES`/
  `try_value`/`finalize_value`/`value_text`/`value_nibbles`/`slot_value`.
- `TrackerProject` → `Project`; `metadata` → `project_metadata`;
  `MetadataChunk`/`MetadataError`/`parse_metadata_chunk` → `ProjectChunk`/
  `ProjectMetadataError`/`parse_project_chunk`.
- `LongDispatcher` → `LongEventTable`; `cell_display` → `cell_text`;
  `play_row`/`play_current_row` → `playhead_row`/`playhead`.
- `Code` → `KeyCode` (crossterm's is aliased `CtKeyCode`); `modal_degree` →
  `shift`, `:mode`/`:m` → `:shift`/`:sh`, `SettingChange::ModalDegree` →
  `Shift`.
- `EffectiveSettings`/`effective_settings` removed in favour of
  `Settings`/`global_settings()`; "workspace" prose → "screen"; slot/cell,
  main/root, track, and LPB docs clarified.

`make verify` (fmt-check + clippy `-D warnings` + workspace tests) is green.
