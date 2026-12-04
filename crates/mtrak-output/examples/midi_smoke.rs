//! Manual smoke test: create a PipeWire MIDI source and emit notes.
//!
//! Run with a PipeWire daemon available, then link it to `pw-mididump`:
//!
//! ```sh
//! cargo run -p mtrak-output --example midi_smoke &
//! pw-link midi-smoke:output_1 midi-dump:input
//! ```

use std::sync::Arc;

use pipewire as pw;
use pw::spa;
use pw::spa::pod::Pod;
use pw::spa::utils::Direction;

use mtrak_output::midi_pod::{encode_events, MidiEvent};

const MIDI_QUANTUM: usize = 1024;

struct State {
    frame: u64,
    note: u8,
}

fn main() {
    pw::init();
    let mainloop = pw::main_loop::MainLoopRc::new(None).unwrap();
    let context = pw::context::ContextRc::new(&mainloop, None).unwrap();
    let core = context.connect_rc(None).unwrap();

    let stream = pw::stream::StreamRc::new(
        core.clone(),
        "midi-smoke",
        pw::properties::properties! {
            *pw::keys::MEDIA_TYPE => "Midi",
            *pw::keys::MEDIA_CATEGORY => "Playback",
        },
    )
    .unwrap();

    let state = State { frame: 0, note: 60 };
    let _listener = stream
        .add_local_listener_with_user_data(state)
        .process(|stream, state| {
            let Some(mut buffer) = stream.dequeue_buffer() else {
                return;
            };
            let datas = buffer.datas_mut();
            let Some(data) = datas.first_mut() else {
                return;
            };
            let Some(bytes) = data.data() else {
                return;
            };
            let mut events: Vec<MidiEvent> = Vec::new();
            // Emit a Note On roughly once per quantum, cycling the pitch.
            if state.frame > 0 && state.frame % (MIDI_QUANTUM as u64) < 16 {
                events.push(MidiEvent::new(0, &[0x90, state.note, 100]).unwrap());
                events.push(MidiEvent::new(512, &[0x90, state.note + 7, 100]).unwrap());
                state.note = 60 + (state.note - 59) % 4;
            }
            let len = encode_events(&events, 0, bytes).unwrap_or(0);
            let chunk = data.chunk_mut();
            *chunk.offset_mut() = 0;
            *chunk.stride_mut() = 1;
            *chunk.size_mut() = len as u32;
            state.frame += MIDI_QUANTUM as u64;
        })
        .register()
        .unwrap();

    let values: Vec<u8> = spa::pod::serialize::PodSerializer::serialize(
        std::io::Cursor::new(Vec::new()),
        &spa::pod::Value::Object(spa::pod::Object {
            type_: spa::sys::SPA_TYPE_OBJECT_Format,
            id: spa::sys::SPA_PARAM_EnumFormat,
            properties: vec![
                spa::pod::Property {
                    key: spa::sys::SPA_FORMAT_mediaType,
                    flags: spa::pod::PropertyFlags::empty(),
                    value: spa::pod::Value::Id(spa::utils::Id(
                        spa::sys::SPA_MEDIA_TYPE_application,
                    )),
                },
                spa::pod::Property {
                    key: spa::sys::SPA_FORMAT_mediaSubtype,
                    flags: spa::pod::PropertyFlags::empty(),
                    value: spa::pod::Value::Id(spa::utils::Id(spa::sys::SPA_MEDIA_SUBTYPE_control)),
                },
            ],
        }),
    )
    .unwrap()
    .0
    .into_inner();

    let mut params = [Pod::from_bytes(&values).unwrap()];
    stream
        .connect(
            Direction::Output,
            None,
            pw::stream::StreamFlags::AUTOCONNECT | pw::stream::StreamFlags::MAP_BUFFERS,
            &mut params,
        )
        .unwrap();

    let _ = Arc::new(());
    mainloop.run();
}
