//! Manual smoke test: start the native node (audio + MIDI), queue a couple of
//! external MIDI messages, and idle.
//!
//! ```sh
//! timeout 6 cargo run -p mtrak-output --example pipewire_smoke &
//! pw-link mtrak-midi:output_1 midi-dump:input
//! ```

use mtrak_core::audio::AudioFrame;
use mtrak_output::{
    audio_channels, midi_bridge, Command, MidiCommand, PipeWireNode, TimedCommand,
    MIDI_BRIDGE_CAPACITY,
};

fn main() {
    let (midi_bridge, midi_sink) = midi_bridge(MIDI_BRIDGE_CAPACITY);
    let (mut control, engine) = audio_channels(
        48_000,
        24,
        mtrak_output::MAX_QUANTUM,
        64,
        64,
        Box::new(midi_bridge),
    );
    for (frame, note) in [(0u64, 60u8), (48_000, 64)] {
        control
            .push(TimedCommand::new(
                AudioFrame(frame),
                Command::Midi(MidiCommand::new(&[0x90, note, 100]).unwrap()),
            ))
            .unwrap();
    }
    // Report the clock behaviour and any real-time fault, then exit.
    let faults = control.faults_handle();
    let clock = control.clock();
    std::thread::spawn(move || {
        use mtrak_output::OutputNode;
        use std::time::Instant;
        let start = Instant::now();
        std::thread::sleep(std::time::Duration::from_secs(3));
        let elapsed = start.elapsed().as_secs_f64();
        let frames = clock.now_frames().value() as f64;
        println!(
            "faults: {:?} | quantum: {} | frames: {:.0} | frames/sec: {:.0}",
            faults.peek(),
            clock.quantum(),
            frames,
            frames / elapsed,
        );
        std::process::exit(0);
    });

    let node = PipeWireNode::start(engine, control.faults_handle(), control.clock(), midi_sink)
        .expect("start the native node");
    node.run();
}
