# mtrak

A MIDI tracker implemented in Rust. The v1 design is specified in
[`docs/20261120-v1/PLAN.md`](docs/20261120-v1/PLAN.md); the ordered
implementation work lives in
[`docs/20261120-v1/PHASES.md`](docs/20261120-v1/PHASES.md) and the enduring
choices in [`docs/20261120-v1/DECISIONS.md`](docs/20261120-v1/DECISIONS.md).
The follow-up milestone that closes the remaining v1 gaps (nibble editing,
offset editing, workspaces, the chooser, the Code screen, and the module
workflow) lives in
[`docs/20261120-remaining-gaps/PLAN.md`](docs/20261120-remaining-gaps/PLAN.md).
The milestone that migrates macro authoring from Lua source to Fennel source
(while keeping Lua 5.4 as the execution VM) lives in
[`docs/20261127-fennel/PLAN.md`](docs/20261127-fennel/PLAN.md). The real-time
audio milestone — a native PipeWire output path, static Fennel DSP graphs, and
an internal sine synthesizer — lives in
[`docs/20261203-audio-tracker/PLAN.md`](docs/20261203-audio-tracker/PLAN.md).

## Workspace layout

| Crate | Role |
|-------|------|
| `mtrak-core` | Composition model, typed events, timing, and global settings. No backend or terminal dependencies. |
| `mtrak-dsp` | Hardware-independent DSP core: graph compiler, IR interpreter, voices, mixer, polyphony, and the scheduler→output contract. |
| `mtrak-engine` | Deterministic scheduler and sandboxed Fennel macro runtime. |
| `mtrak-midi-io` | Standard MIDI File import/export and tracker project metadata. |
| `mtrak-output` | Output boundary: the allocation-free process callback and the native PipeWire audio + MIDI node. |
| `mtrak-tui` | Terminal user interface and command layer. |
| `mtrak` | The application binary. |

Dependencies point inward toward `mtrak-core`. The core, DSP, and engine crates
never depend on PipeWire, `midly`, or a terminal library.

## Real-time audio

The real-time audio path is split into two new crates: `mtrak-dsp` (the
hardware-independent DSP core — graph compiler, IR interpreter, voices, mixer,
polyphony, and the command/runtime contract) and `mtrak-output` (the backend
boundary, the allocation-free process callback, and the native PipeWire node,
behind the default `pipewire` feature). Fennel macro modules build static DSP
graphs at load time and start voices of them from `run`; the built-in `0x03`
module is an eight-voice sine synthesizer.

The application thread owns the Fennel runtime and renders each scheduler tick
ahead of the PipeWire sample clock; the process callback consumes a bounded,
lock-free command queue and renders voices without allocating. `F5` publishes a
new graph version atomically and keeps sounding voices on their old version.
The native node is Linux/PipeWire-only: when no usable PipeWire connection can
be established, playback runs silently and the failure is reported. It creates
both a stereo audio stream and an `application/control` MIDI stream, so
external MIDI and internal voices share one sample-accurate timeline; connect
the MIDI output with `pw-link` (the in-app `:port` commands are gone).

Three bounded real-time resources are configurable on the command line and at
the colon prompt:

| Option | Command | Default | Meaning |
|--------|---------|---------|---------|
| `--audio-lookahead-ms` | `:audio-lookahead` | `20` | playback lookahead, rounded up to a whole quantum |
| `--audio-buffers` | `:audio-buffers` | `256` | mono channel scratch-buffer budget |
| `--audio-queue` | `:audio-queue` | `4096` | timestamped command-queue capacity |

Each colon command reports its current value when called without an argument
and sets a new one when given one. Exhausting a resource is fail-stop and names
the option and command that raise the limit.

## Building and testing

The workspace targets Rust 1.85 (2021 edition) and is pinned by
`rust-toolchain.toml`.

```sh
cargo build --workspace
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --all -- --check
```

A `Makefile` wraps the common commands; `make` (or `make help`) lists them:
`make build`, `make release`, `make test`, `make verify`, and more.

The application is Linux/PipeWire-only. Building `mtrak-output` needs the
PipeWire development headers; `cargo build --workspace --no-default-features`
skips the native node for the rest of the workspace.

See [`CONTRIBUTING.md`](CONTRIBUTING.md) for the phase/decision workflow.

## Running

```sh
cargo run -p mtrak -- [FILE]
```

`FILE` is either a tracker project or a standard MIDI file to import. Macros
are authored in Fennel and compiled to Lua; the engine embeds the standalone
Fennel compiler and always compiles the vendored Lua 5.4 execution runtime, so
normal builds need neither a network connection nor an installed Fennel
command. Output goes to PipeWire (both audio and MIDI); without a usable
PipeWire connection the application still runs but plays silently. Build with
`--no-default-features` to drop the native node.

The checked-in compiler asset is refreshed with
`make update-fennel FENNEL_VERSION=1.6.1`.

## Tests and fixtures

`cargo test --workspace` runs unit tests plus the end-to-end suite in
`crates/mtrak/tests/e2e.rs`, which exercises the `PLAN.md` §5 targets without
MIDI hardware. MIDI fixtures are committed under
`crates/mtrak/tests/fixtures/` and embedded into the tests.
