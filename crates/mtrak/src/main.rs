//! The mtrak MIDI tracker application entry point.

use std::process::ExitCode;
use std::sync::mpsc;
use std::sync::Arc;
#[cfg(feature = "pipewire")]
use std::time::Duration;

use mtrak_core::audio::{AudioConfig, AudioResource};
use mtrak_output::{AudioEngine, Faults, MidiBridgeSink, SharedClock};
use mtrak_repl::{ReplRequest, ReplService, ReplSession};
use mtrak_tui::{App, MacroHost};

/// Default REPL port.
const DEFAULT_REPL_PORT: u16 = 6069;

fn main() -> ExitCode {
    let cli = match parse_args() {
        Ok(cli) => cli,
        Err(error) => {
            eprintln!("mtrak: {error}");
            return ExitCode::FAILURE;
        }
    };

    let mut app = match build_app(cli.file, cli.audio) {
        Ok(app) => app,
        Err(error) => {
            eprintln!("mtrak: {error}");
            return ExitCode::FAILURE;
        }
    };

    let repl = if cli.repl {
        match start_repl(cli.repl_port) {
            Ok(repl) => Some(repl),
            Err(error) => {
                eprintln!("mtrak: {error}");
                return ExitCode::FAILURE;
            }
        }
    } else {
        None
    };

    match run_app(&mut app, repl) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("mtrak: {error}");
            ExitCode::FAILURE
        }
    }
}

/// Parsed command-line arguments.
#[derive(Debug)]
struct Cli {
    repl: bool,
    repl_port: u16,
    file: Option<String>,
    audio: AudioConfig,
}

fn parse_args() -> Result<Cli, String> {
    parse_args_from(std::env::args().skip(1))
}

fn parse_args_from<I: Iterator<Item = String>>(mut args: I) -> Result<Cli, String> {
    let mut repl = false;
    let mut repl_port = DEFAULT_REPL_PORT;
    let mut repl_port_set = false;
    let mut file = None;
    let mut audio = AudioConfig::default();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--help" | "-h" => {
                print_help();
                std::process::exit(0);
            }
            "--version" | "-V" => {
                println!("mtrak {}", env!("CARGO_PKG_VERSION"));
                std::process::exit(0);
            }
            "--repl" => repl = true,
            "--repl-port" => {
                let port = args
                    .next()
                    .ok_or_else(|| "--repl-port requires a port".to_string())?;
                repl_port = port.parse().map_err(|_| format!("invalid port: {port}"))?;
                repl_port_set = true;
            }
            "--audio-lookahead-ms" => {
                let value = args
                    .next()
                    .ok_or_else(|| "--audio-lookahead-ms requires a value".to_string())?;
                audio
                    .set_text(AudioResource::Lookahead, &value)
                    .map_err(|error| error.to_string())?;
            }
            "--audio-buffers" => {
                let value = args
                    .next()
                    .ok_or_else(|| "--audio-buffers requires a value".to_string())?;
                audio
                    .set_text(AudioResource::Buffers, &value)
                    .map_err(|error| error.to_string())?;
            }
            "--audio-queue" => {
                let value = args
                    .next()
                    .ok_or_else(|| "--audio-queue requires a value".to_string())?;
                audio
                    .set_text(AudioResource::Queue, &value)
                    .map_err(|error| error.to_string())?;
            }
            _ if arg.starts_with('-') => return Err(format!("unknown option: {arg}")),
            _ => {
                if file.is_some() {
                    return Err("too many file arguments".to_string());
                }
                file = Some(arg);
            }
        }
    }
    if repl_port_set && !repl {
        return Err("--repl-port requires --repl".to_string());
    }
    Ok(Cli {
        repl,
        repl_port,
        file,
        audio,
    })
}

fn print_help() {
    println!("usage: mtrak [--repl] [--repl-port PORT] [--audio-* N] [FILE]");
    println!("  FILE            a tracker project or standard MIDI file to open");
    println!("  --repl          start the localhost Fennel REPL");
    println!("  --repl-port N   REPL port (default {DEFAULT_REPL_PORT})");
    println!("  --audio-lookahead-ms N   playback lookahead in ms (default 20)");
    println!("  --audio-buffers N        mono channel buffer budget (default 256)");
    println!("  --audio-queue N          command queue capacity (default 4096)");
}

/// A started REPL service and its application-thread session.
struct ReplRuntime {
    service: ReplService,
    receiver: mpsc::Receiver<ReplRequest>,
    session: ReplSession,
}

fn start_repl(port: u16) -> Result<ReplRuntime, String> {
    let listener = std::net::TcpListener::bind(("127.0.0.1", port))
        .map_err(|error| format!("cannot bind REPL port {port}: {error}"))?;
    let (sender, receiver) = mpsc::channel();
    let service = ReplService::start(listener, sender).map_err(|error| error.to_string())?;
    let session = ReplSession::new().map_err(|error| error.to_string())?;
    Ok(ReplRuntime {
        service,
        receiver,
        session,
    })
}

fn run_app(app: &mut App, repl: Option<ReplRuntime>) -> std::io::Result<()> {
    match repl {
        Some(ReplRuntime {
            service,
            receiver,
            mut session,
        }) => {
            let result = mtrak_tui::ui::run_with(app, move |app| {
                mtrak_repl::drain_requests(&mut session, app, &receiver);
            });
            drop(service);
            result
        }
        None => mtrak_tui::ui::run(app),
    }
}

fn build_app(path: Option<String>, audio: AudioConfig) -> Result<App, String> {
    let (project, path) = match path {
        Some(path) => {
            let bytes = std::fs::read(&path).map_err(|e| e.to_string())?;
            let loaded = mtrak_midi_io::smf::load(&bytes).map_err(|e| e.to_string())?;
            let canonical =
                std::fs::canonicalize(&path).map_err(|e| format!("cannot resolve {path}: {e}"))?;
            (loaded.project, Some(canonical))
        }
        None => (
            mtrak_midi_io::Project::new(mtrak_core::composition::Composition::new()),
            None,
        ),
    };

    let mut app = App::new(project);
    app.set_audio_config(audio);
    if let Some(path) = path {
        if let Some(parent) = path.parent() {
            std::env::set_current_dir(parent)
                .map_err(|e| format!("cannot change directory to {}: {e}", parent.display()))?;
        }
        app.set_path(path);
    }

    // The real-time audio output. External MIDI shares the command queue and is
    // written by the native PipeWire MIDI stream.
    let sample_rate = 48_000;
    let tpb = app.project().composition.tpb();
    let (midi_bridge, midi_sink) = mtrak_output::midi_bridge(mtrak_output::MIDI_BRIDGE_CAPACITY);
    let (control, engine) = mtrak_output::audio_channels(
        sample_rate,
        tpb,
        mtrak_output::MAX_QUANTUM,
        audio.queue,
        audio.buffers,
        Box::new(midi_bridge),
    );
    let clock = control.clock();
    let faults = control.faults_handle();
    app.set_audio(control);

    if let Some((host, commands)) = macro_support::MacroRuntimeHost::build(app.project()) {
        app.set_project_commands(commands);
        if let Some(runtime) = host.runtime(1) {
            let _ = app.publish_runtime(runtime);
        }
        app.set_macro_host(Box::new(host));
    }

    start_audio_backend(engine, faults, clock, midi_sink);

    Ok(app)
}

/// Starts the native PipeWire node on its own thread.
///
/// The node is created on the audio thread (the PipeWire bindings are `!Send`),
/// so a failure is reported back through a channel; a startup timeout leaves the
/// application running silently rather than blocking the UI.
#[cfg(feature = "pipewire")]
fn start_audio_backend(
    engine: AudioEngine,
    faults: Arc<Faults>,
    clock: Arc<SharedClock>,
    midi: MidiBridgeSink,
) {
    let (ready_tx, ready_rx) = mpsc::channel();
    let spawned = std::thread::Builder::new()
        .name("mtrak-audio".to_string())
        .spawn(
            move || match mtrak_output::PipeWireNode::start(engine, faults, clock, midi) {
                Ok(node) => {
                    let _ = ready_tx.send(Ok(()));
                    node.run();
                }
                Err(error) => {
                    let _ = ready_tx.send(Err(error.to_string()));
                }
            },
        );
    if let Err(error) = spawned {
        eprintln!("mtrak: could not start the audio thread: {error}");
        return;
    }
    match ready_rx.recv_timeout(Duration::from_secs(2)) {
        Ok(Ok(())) => {}
        Ok(Err(error)) => eprintln!("mtrak: {error}"),
        Err(_) => {}
    }
}

#[cfg(not(feature = "pipewire"))]
fn start_audio_backend(
    _engine: AudioEngine,
    _faults: Arc<Faults>,
    _clock: Arc<SharedClock>,
    _midi: MidiBridgeSink,
) {
    eprintln!("mtrak: built without the pipewire backend; audio output is disabled");
}

mod macro_support {
    use std::collections::BTreeMap;

    use mtrak_core::event::MacroCall;
    use mtrak_core::macros::SETUP;
    use mtrak_engine::macros::MacroFactory;
    use mtrak_engine::runtime::{
        DisplayCtx, DisplayResult, MacroLimits, MacroRuntime, RuntimeMacroFactory,
    };
    use mtrak_midi_io::Project;
    use mtrak_tui::{MacroHost, ProjectCommand};

    /// A macro host that renders user macros through a Fennel runtime.
    pub struct MacroRuntimeHost {
        runtime: MacroRuntime,
    }

    impl MacroRuntimeHost {
        /// Builds a runtime from the project's macro modules, returning the
        /// host and the project-defined commands it registered.
        pub fn build(project: &Project) -> Option<(MacroRuntimeHost, Vec<ProjectCommand>)> {
            let mut host = MacroRuntimeHost {
                runtime: MacroRuntime::new(MacroLimits::default()).ok()?,
            };
            let commands = host.reload(&project.modules).ok()?;
            Some((host, commands))
        }
    }

    impl MacroHost for MacroRuntimeHost {
        fn factory(&self) -> Option<Box<dyn MacroFactory>> {
            Some(Box::new(RuntimeMacroFactory::new(self.runtime.clone())))
        }

        fn display(&self, call: MacroCall, ctx: DisplayCtx) -> DisplayResult {
            self.runtime.display(call, ctx)
        }

        fn runtime(&self, version: u32) -> Option<mtrak_dsp::Runtime> {
            Some(self.runtime.runtime(version))
        }

        fn reload(
            &mut self,
            modules: &BTreeMap<u8, String>,
        ) -> Result<Vec<ProjectCommand>, String> {
            let runtime = MacroRuntime::new(MacroLimits::default()).map_err(|e| e.to_string())?;
            if let Some(source) = modules.get(&SETUP) {
                runtime.run_setup(source).map_err(|e| e.to_string())?;
            }
            for (id, source) in modules {
                if *id != SETUP {
                    runtime.set_module_source(*id, source);
                }
            }
            runtime.validate().map_err(|e| e.to_string())?;
            let commands = runtime.commands();
            self.runtime = runtime;
            Ok(commands)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(values: &[&str]) -> impl Iterator<Item = String> {
        values
            .iter()
            .map(|value| value.to_string())
            .collect::<Vec<_>>()
            .into_iter()
    }

    #[test]
    fn defaults_to_no_repl_and_default_port() {
        let cli = parse_args_from(args(&[])).unwrap();
        assert!(!cli.repl);
        assert_eq!(cli.repl_port, DEFAULT_REPL_PORT);
        assert!(cli.file.is_none());
    }

    #[test]
    fn parses_repl_flag() {
        let cli = parse_args_from(args(&["--repl"])).unwrap();
        assert!(cli.repl);
        assert_eq!(cli.repl_port, DEFAULT_REPL_PORT);
    }

    #[test]
    fn parses_repl_port_override() {
        let cli = parse_args_from(args(&["--repl", "--repl-port", "7070"])).unwrap();
        assert!(cli.repl);
        assert_eq!(cli.repl_port, 7070);
    }

    #[test]
    fn rejects_repl_port_without_repl() {
        let error = parse_args_from(args(&["--repl-port", "7070"])).unwrap_err();
        assert!(error.contains("--repl-port requires --repl"), "{error}");
    }

    #[test]
    fn parses_file_argument() {
        let cli = parse_args_from(args(&["--repl", "project.mid"])).unwrap();
        assert!(cli.repl);
        assert_eq!(cli.file.as_deref(), Some("project.mid"));
    }

    #[test]
    fn parses_audio_flags() {
        let cli = parse_args_from(args(&[
            "--audio-lookahead-ms",
            "40",
            "--audio-buffers",
            "512",
            "--audio-queue",
            "8192",
        ]))
        .unwrap();
        assert_eq!(cli.audio.lookahead_ms, 40);
        assert_eq!(cli.audio.buffers, 512);
        assert_eq!(cli.audio.queue, 8192);
    }

    #[test]
    fn rejects_invalid_audio_flags() {
        assert!(parse_args_from(args(&["--audio-queue", "0"])).is_err());
        assert!(parse_args_from(args(&["--audio-buffers"])).is_err());
    }

    #[test]
    fn rejects_unknown_option() {
        let error = parse_args_from(args(&["--nope"])).unwrap_err();
        assert!(error.contains("unknown option"), "{error}");
    }

    #[test]
    fn rejects_too_many_files() {
        let error = parse_args_from(args(&["a.mid", "b.mid"])).unwrap_err();
        assert!(error.contains("too many file arguments"), "{error}");
    }

    #[test]
    fn rejects_invalid_port() {
        let error = parse_args_from(args(&["--repl", "--repl-port", "nope"])).unwrap_err();
        assert!(error.contains("invalid port"), "{error}");
    }

    #[test]
    fn occupied_port_fails_startup() {
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        match start_repl(port) {
            Ok(_) => panic!("start_repl should fail when the port is occupied"),
            Err(error) => assert!(error.contains("cannot bind"), "{error}"),
        }
    }

    #[test]
    fn start_repl_binds_loopback() {
        let runtime = start_repl(0).unwrap();
        drop(runtime);
    }

    #[test]
    fn rejects_missing_port_value() {
        let error = parse_args_from(args(&["--repl", "--repl-port"])).unwrap_err();
        assert!(error.contains("--repl-port requires a port"), "{error}");
    }
}
