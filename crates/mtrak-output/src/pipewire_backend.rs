//! The native PipeWire backend (feature-gated, default on).
//!
//! It creates two streams on one main loop: a stereo F32LE audio output whose
//! process callback drives the [`AudioEngine`], and an `application/control`
//! MIDI output whose process callback drains the audio callback's MIDI bridge.
//! The node stays connected and silent while playback is stopped. Sample-rate
//! renegotiation, a connection loss, and a MIDI-buffer overflow publish
//! real-time faults (decision D14).
//!
//! The streams themselves need a running daemon; the format pods and the MIDI
//! pod encoding are unit-tested, and the process path is covered through the
//! fake backend.

use std::sync::Arc;

use pipewire as pw;
use pw::spa;
use pw::spa::pod::{Pod, Property, PropertyFlags, Value};
use pw::spa::utils::{Direction, Id};

use crate::backend::OutputError;
use crate::clock::SharedClock;
use crate::engine::AudioEngine;
use crate::fault::{Fault, Faults};
use crate::midi_bridge::MidiBridgeSink;
use crate::MAX_QUANTUM;

const FRAME_BYTES: usize = 8;

/// The latency requested from the graph ("frames/rate"): a small quantum so
/// live audition is not quantised to a coarse fallback period.
const LATENCY: &str = "256/48000";

struct AudioState {
    engine: AudioEngine,
    left: Vec<f32>,
    right: Vec<f32>,
    faults: Arc<Faults>,
    clock: Arc<SharedClock>,
    rate: u32,
    started: bool,
}

struct MidiState {
    sink: MidiBridgeSink,
    faults: Arc<Faults>,
}

fn unavailable(error: pw::Error) -> OutputError {
    OutputError::Unavailable(error.to_string())
}

/// Whether a `pw_stream` error means the connection was actually lost.
///
/// `pw_stream` also reports a *routing* failure as a stream error: with
/// autoconnect, `pw_core` sends "no target node available" when it cannot find
/// a sink (a startup race with the session manager, or no MIDI destination).
/// The stream keeps running, so that must not be treated as a lost connection.
fn is_connection_loss(message: &str) -> bool {
    !message.contains("no target")
}

/// Serializes a `SPA_TYPE_OBJECT_Format` object with the given properties.
fn format_pod(properties: Vec<Property>) -> Result<Vec<u8>, OutputError> {
    let value = Value::Object(spa::pod::Object {
        type_: spa::sys::SPA_TYPE_OBJECT_Format,
        id: spa::sys::SPA_PARAM_EnumFormat,
        properties,
    });
    let bytes =
        spa::pod::serialize::PodSerializer::serialize(std::io::Cursor::new(Vec::new()), &value)
            .map_err(|error| OutputError::Unavailable(error.to_string()))?
            .0
            .into_inner();
    Ok(bytes)
}

fn property(key: u32, value: Value) -> Property {
    Property {
        key,
        flags: PropertyFlags::empty(),
        value,
    }
}

/// The stereo F32LE audio format at `rate`.
fn audio_format_pod(rate: u32) -> Result<Vec<u8>, OutputError> {
    let mut info = spa::param::audio::AudioInfoRaw::new();
    info.set_format(spa::param::audio::AudioFormat::F32LE);
    info.set_rate(rate);
    info.set_channels(2);
    let mut position = [0; spa::param::audio::MAX_CHANNELS];
    position[0] = spa::sys::SPA_AUDIO_CHANNEL_FL;
    position[1] = spa::sys::SPA_AUDIO_CHANNEL_FR;
    info.set_position(position);
    format_pod(info.into())
}

/// The `application/control` format a PipeWire MIDI source negotiates.
fn midi_format_pod() -> Result<Vec<u8>, OutputError> {
    format_pod(vec![
        property(
            spa::sys::SPA_FORMAT_mediaType,
            Value::Id(Id(spa::sys::SPA_MEDIA_TYPE_application)),
        ),
        property(
            spa::sys::SPA_FORMAT_mediaSubtype,
            Value::Id(Id(spa::sys::SPA_MEDIA_SUBTYPE_control)),
        ),
    ])
}

/// A started native node. Call [`PipeWireNode::run`] to pump the graph.
pub struct PipeWireNode {
    mainloop: pw::main_loop::MainLoopRc,
    _context: pw::context::ContextRc,
    _core: pw::core::CoreRc,
    _stream: pw::stream::StreamRc,
    _listener: pw::stream::StreamListener<AudioState>,
    _midi_stream: pw::stream::StreamRc,
    _midi_listener: pw::stream::StreamListener<MidiState>,
}

impl PipeWireNode {
    /// Connects to PipeWire and starts the audio and MIDI output streams.
    ///
    /// A failure to reach a usable PipeWire connection returns
    /// [`OutputError::Unavailable`] so the caller can report it clearly.
    pub fn start(
        engine: AudioEngine,
        faults: Arc<Faults>,
        clock: Arc<SharedClock>,
        midi: MidiBridgeSink,
    ) -> Result<PipeWireNode, OutputError> {
        pw::init();
        let mainloop = pw::main_loop::MainLoopRc::new(None).map_err(unavailable)?;
        let context = pw::context::ContextRc::new(&mainloop, None).map_err(unavailable)?;
        let core = context.connect_rc(None).map_err(unavailable)?;

        let rate = engine.sample_rate();

        // --- Audio stream ----------------------------------------------------
        let state = AudioState {
            engine,
            left: vec![0.0; MAX_QUANTUM],
            right: vec![0.0; MAX_QUANTUM],
            faults: faults.clone(),
            clock: clock.clone(),
            rate,
            started: false,
        };
        // `pw_stream_new`'s name argument becomes `media.name`, and qpwgraph
        // labels a node as `node.name [media.name]`. Both streams therefore
        // share the node name `mtrak` and use the media name to show the role,
        // so the boxes read `mtrak [audio]` and `mtrak [midi]`. PipeWire does
        // not require node names to be unique; `pw-link` still resolves them
        // because the port names differ.
        let stream = pw::stream::StreamRc::new(
            core.clone(),
            "audio",
            pw::properties::properties! {
                *pw::keys::MEDIA_TYPE => "Audio",
                *pw::keys::MEDIA_ROLE => "Music",
                *pw::keys::MEDIA_CATEGORY => "Playback",
                *pw::keys::AUDIO_CHANNELS => "2",
                *pw::keys::NODE_NAME => "mtrak",
                // Keep the node processing while playback is stopped, so the
                // sample clock keeps running and live audition is not timestamped
                // against a frozen clock.
                *pw::keys::NODE_PAUSE_ON_IDLE => "false",
                // Declare a low latency so the graph runs our node at a small
                // quantum rather than the 8192-frame fallback period.
                *pw::keys::NODE_LATENCY => LATENCY,
            },
        )
        .map_err(unavailable)?;
        let listener = stream
            .add_local_listener_with_user_data(state)
            .state_changed(|_stream, state, _old, new| match new {
                pw::stream::StreamState::Error(message) if is_connection_loss(&message) => {
                    state.faults.raise(Fault::Disconnected);
                }
                pw::stream::StreamState::Streaming => {
                    state.started = true;
                    // A recovered stream clears a previously latched loss.
                    state.faults.clear_fault(Fault::Disconnected);
                }
                _ => {}
            })
            .param_changed(|_stream, state, id, param| {
                if id != spa::param::ParamType::Format.as_raw() {
                    return;
                }
                let Some(param) = param else {
                    return;
                };
                let mut info = spa::param::audio::AudioInfoRaw::new();
                if info.parse(param).is_err() {
                    return;
                }
                if info.rate() != state.rate {
                    // The clock follows the negotiated rate so the playback
                    // side can turn milliseconds into frames; a changed rate
                    // while streaming is a fail-stop renegotiation.
                    let changed_while_started = state.started;
                    state.clock.set_rate(info.rate());
                    state.rate = info.rate();
                    if changed_while_started {
                        state.faults.raise(Fault::Renegotiated);
                    }
                }
            })
            .process(|stream, state| {
                let Some(mut buffer) = stream.dequeue_buffer() else {
                    return;
                };
                // The graph asks for `requested` frames each cycle; the buffer
                // allocation (`data().len()`) can be much larger. Producing the
                // whole allocation made our stream run at the buffer size (a
                // 8192-frame / 170 ms period) instead of the quantum.
                let requested = usize::try_from(buffer.requested()).unwrap_or(0);
                let datas = buffer.datas_mut();
                let Some(data) = datas.first_mut() else {
                    return;
                };
                let Some(bytes) = data.data() else {
                    return;
                };
                let capacity = bytes.len() / FRAME_BYTES;
                let frames = (if requested == 0 { capacity } else { requested })
                    .min(capacity)
                    .min(MAX_QUANTUM);
                {
                    let left = &mut state.left[..frames];
                    let right = &mut state.right[..frames];
                    state.engine.process(frames, left, right);
                    for (frame, (l, r)) in left.iter().zip(right.iter()).enumerate() {
                        let base = frame * FRAME_BYTES;
                        bytes[base..base + 4].copy_from_slice(&l.to_le_bytes());
                        bytes[base + 4..base + 8].copy_from_slice(&r.to_le_bytes());
                    }
                }
                let chunk = data.chunk_mut();
                *chunk.offset_mut() = 0;
                *chunk.stride_mut() = FRAME_BYTES as i32;
                *chunk.size_mut() = (frames * FRAME_BYTES) as u32;
            })
            .register()
            .map_err(unavailable)?;

        let values = audio_format_pod(rate)?;
        let mut params = [Pod::from_bytes(&values).expect("a valid audio format pod")];
        stream
            .connect(
                Direction::Output,
                None,
                pw::stream::StreamFlags::AUTOCONNECT
                    | pw::stream::StreamFlags::MAP_BUFFERS
                    | pw::stream::StreamFlags::RT_PROCESS,
                &mut params,
            )
            .map_err(unavailable)?;

        // --- MIDI stream -----------------------------------------------------
        let midi_state = MidiState {
            sink: midi,
            faults: faults.clone(),
        };
        // Shares the `mtrak` node name with the audio stream (see above).
        let midi_stream = pw::stream::StreamRc::new(
            core.clone(),
            "midi",
            pw::properties::properties! {
                *pw::keys::MEDIA_TYPE => "Midi",
                *pw::keys::MEDIA_ROLE => "Music",
                *pw::keys::MEDIA_CATEGORY => "Playback",
                *pw::keys::NODE_NAME => "mtrak",
                *pw::keys::NODE_PAUSE_ON_IDLE => "false",
                *pw::keys::NODE_LATENCY => LATENCY,
            },
        )
        .map_err(unavailable)?;
        let midi_listener = midi_stream
            .add_local_listener_with_user_data(midi_state)
            .state_changed(|_stream, state, _old, new| match new {
                pw::stream::StreamState::Error(message) if is_connection_loss(&message) => {
                    state.faults.raise(Fault::Disconnected);
                }
                pw::stream::StreamState::Streaming => {
                    state.faults.clear_fault(Fault::Disconnected);
                }
                _ => {}
            })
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
                let len = match state.sink.encode(bytes) {
                    Ok(len) => len,
                    Err(_) => {
                        state.faults.raise(Fault::MidiOverflow);
                        0
                    }
                };
                let chunk = data.chunk_mut();
                *chunk.offset_mut() = 0;
                *chunk.stride_mut() = 1;
                *chunk.size_mut() = len as u32;
            })
            .register()
            .map_err(unavailable)?;

        let midi_values = midi_format_pod()?;
        let mut midi_params = [Pod::from_bytes(&midi_values).expect("a valid MIDI format pod")];
        midi_stream
            .connect(
                Direction::Output,
                None,
                pw::stream::StreamFlags::AUTOCONNECT
                    | pw::stream::StreamFlags::MAP_BUFFERS
                    | pw::stream::StreamFlags::RT_PROCESS,
                &mut midi_params,
            )
            .map_err(unavailable)?;

        Ok(PipeWireNode {
            mainloop,
            _context: context,
            _core: core,
            _stream: stream,
            _listener: listener,
            _midi_stream: midi_stream,
            _midi_listener: midi_listener,
        })
    }

    /// Runs the PipeWire main loop until it is stopped.
    pub fn run(&self) {
        self.mainloop.run();
    }

    /// Stops the main loop.
    pub fn quit(&self) {
        self.mainloop.quit();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pw::spa::pod::deserialize::PodDeserializer;

    /// Deserializes the object and returns its `(key, value)` pairs.
    fn object_properties(bytes: &[u8]) -> Vec<(u32, Value)> {
        let (_, value) = PodDeserializer::deserialize_from::<Value>(bytes).unwrap();
        match value {
            Value::Object(object) => object
                .properties
                .into_iter()
                .map(|property| (property.key, property.value))
                .collect(),
            other => panic!("expected an object, got {other:?}"),
        }
    }

    #[test]
    fn a_missing_autoconnect_target_is_not_a_lost_connection() {
        // The core reports this routing failure as a stream error while the
        // stream keeps running; it must not raise the disconnect fault.
        assert!(!is_connection_loss("no target node available"));
        assert!(is_connection_loss("connection closed"));
        assert!(is_connection_loss(""));
    }

    #[test]
    fn the_midi_format_is_application_control() {
        let props = object_properties(&midi_format_pod().unwrap());
        assert!(props
            .iter()
            .any(|(key, value)| *key == spa::sys::SPA_FORMAT_mediaType
                && *value == Value::Id(Id(spa::sys::SPA_MEDIA_TYPE_application))));
        assert!(props
            .iter()
            .any(|(key, value)| *key == spa::sys::SPA_FORMAT_mediaSubtype
                && *value == Value::Id(Id(spa::sys::SPA_MEDIA_SUBTYPE_control))));
    }

    #[test]
    fn the_audio_format_requests_stereo_f32le() {
        let props = object_properties(&audio_format_pod(48_000).unwrap());
        assert!(props
            .iter()
            .any(|(key, value)| *key == spa::sys::SPA_FORMAT_mediaType
                && *value == Value::Id(Id(spa::sys::SPA_MEDIA_TYPE_audio))));
        assert!(props
            .iter()
            .any(|(key, _)| *key == spa::sys::SPA_FORMAT_AUDIO_channels));
    }
}
