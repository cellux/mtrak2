//! Bounded real-time audio resources and their fail-stop diagnostics.
//!
//! Three resources are configurable (decision D2): the playback lookahead, the
//! mono channel buffer budget, and the timestamped command queue. Each has a
//! default, an accepted range, a command-line option, and a matching colon
//! command. The same parsing and formatting serves both surfaces, and a
//! [`ResourceExhausted`] diagnostic names the resource together with the two
//! ways to raise its limit.

use std::fmt;

/// The default playback lookahead in milliseconds.
pub const DEFAULT_LOOKAHEAD_MS: u32 = 20;
/// The default number of mono channel buffers.
pub const DEFAULT_BUFFERS: usize = 256;
/// The default number of timestamped commands.
pub const DEFAULT_QUEUE: usize = 4096;

/// The three bounded real-time audio resources.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum AudioResource {
    /// The playback lookahead, in milliseconds.
    Lookahead,
    /// The mono channel buffer budget.
    Buffers,
    /// The timestamped command queue capacity.
    Queue,
}

impl AudioResource {
    /// Every resource, in a stable order.
    pub const ALL: [AudioResource; 3] = [
        AudioResource::Lookahead,
        AudioResource::Buffers,
        AudioResource::Queue,
    ];

    /// The command-line option that configures the resource.
    pub fn option(self) -> &'static str {
        match self {
            AudioResource::Lookahead => "--audio-lookahead-ms",
            AudioResource::Buffers => "--audio-buffers",
            AudioResource::Queue => "--audio-queue",
        }
    }

    /// The colon command that configures the resource.
    pub fn command(self) -> &'static str {
        match self {
            AudioResource::Lookahead => ":audio-lookahead",
            AudioResource::Buffers => ":audio-buffers",
            AudioResource::Queue => ":audio-queue",
        }
    }

    /// A short human-readable label for diagnostics.
    pub fn label(self) -> &'static str {
        match self {
            AudioResource::Lookahead => "audio lookahead",
            AudioResource::Buffers => "audio buffer budget",
            AudioResource::Queue => "audio command queue",
        }
    }

    /// The inclusive `(min, max)` accepted range.
    pub fn bounds(self) -> (u64, u64) {
        match self {
            AudioResource::Lookahead => (0, 1_000),
            AudioResource::Buffers => (1, 1_048_576),
            AudioResource::Queue => (1, 16_777_216),
        }
    }

    /// The diagnostic shown when this resource is exhausted.
    pub fn exhausted(self, limit: u64) -> ResourceExhausted {
        ResourceExhausted {
            resource: self,
            limit,
        }
    }
}

impl fmt::Display for AudioResource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

/// The three bounded resources and their current limits.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct AudioConfig {
    /// Playback lookahead in milliseconds.
    pub lookahead_ms: u32,
    /// Mono channel buffer budget.
    pub buffers: usize,
    /// Timestamped command queue capacity.
    pub queue: usize,
}

impl Default for AudioConfig {
    fn default() -> Self {
        AudioConfig {
            lookahead_ms: DEFAULT_LOOKAHEAD_MS,
            buffers: DEFAULT_BUFFERS,
            queue: DEFAULT_QUEUE,
        }
    }
}

impl AudioConfig {
    /// The current value of `resource`.
    pub fn get(self, resource: AudioResource) -> u64 {
        match resource {
            AudioResource::Lookahead => u64::from(self.lookahead_ms),
            AudioResource::Buffers => self.buffers as u64,
            AudioResource::Queue => self.queue as u64,
        }
    }

    /// Sets `resource` to `value`, rejecting out-of-range values.
    pub fn set(&mut self, resource: AudioResource, value: u64) -> Result<(), AudioConfigError> {
        let (min, max) = resource.bounds();
        if value < min || value > max {
            return Err(AudioConfigError::OutOfRange {
                resource,
                value,
                min,
                max,
            });
        }
        match resource {
            AudioResource::Lookahead => self.lookahead_ms = value as u32,
            AudioResource::Buffers => self.buffers = value as usize,
            AudioResource::Queue => self.queue = value as usize,
        }
        Ok(())
    }

    /// Sets `resource` from its text form, as typed after a flag or command.
    pub fn set_text(
        &mut self,
        resource: AudioResource,
        text: &str,
    ) -> Result<(), AudioConfigError> {
        let value = parse_value(resource, text)?;
        self.set(resource, value)
    }

    /// The text form of `resource`'s current value.
    pub fn format(self, resource: AudioResource) -> String {
        self.get(resource).to_string()
    }
}

/// Parses a resource value from text, honouring the resource's range.
pub fn parse_value(resource: AudioResource, text: &str) -> Result<u64, AudioConfigError> {
    let trimmed = text.trim();
    let value = trimmed
        .parse::<u64>()
        .map_err(|_| AudioConfigError::NotANumber {
            resource,
            text: trimmed.to_string(),
        })?;
    let (min, max) = resource.bounds();
    if value < min || value > max {
        return Err(AudioConfigError::OutOfRange {
            resource,
            value,
            min,
            max,
        });
    }
    Ok(value)
}

/// Errors from parsing or setting an audio resource.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum AudioConfigError {
    /// The value was not an unsigned integer.
    #[error("{resource} needs an integer, got {text:?}")]
    NotANumber {
        /// The resource being configured.
        resource: AudioResource,
        /// The offending text.
        text: String,
    },
    /// The value was outside the accepted range.
    #[error("{resource} must be between {min} and {max}, got {value}")]
    OutOfRange {
        /// The resource being configured.
        resource: AudioResource,
        /// The offending value.
        value: u64,
        /// The inclusive minimum.
        min: u64,
        /// The inclusive maximum.
        max: u64,
    },
}

/// A fail-stop report that a real-time resource was exhausted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResourceExhausted {
    /// The exhausted resource.
    pub resource: AudioResource,
    /// The limit that was reached.
    pub limit: u64,
}

impl fmt::Display for ResourceExhausted {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} exhausted at its limit of {}; raise it with `{}` or `{}`",
            self.resource.label(),
            self.limit,
            self.resource.command(),
            self.resource.option(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_match_the_spec() {
        let config = AudioConfig::default();
        assert_eq!(config.lookahead_ms, 20);
        assert_eq!(config.buffers, 256);
        assert_eq!(config.queue, 4096);
    }

    #[test]
    fn get_and_set_each_resource() {
        let mut config = AudioConfig::default();
        assert_eq!(config.get(AudioResource::Lookahead), 20);
        assert_eq!(config.get(AudioResource::Buffers), 256);
        assert_eq!(config.get(AudioResource::Queue), 4096);

        config.set(AudioResource::Lookahead, 40).unwrap();
        config.set(AudioResource::Buffers, 512).unwrap();
        config.set(AudioResource::Queue, 8192).unwrap();
        assert_eq!(config.lookahead_ms, 40);
        assert_eq!(config.buffers, 512);
        assert_eq!(config.queue, 8192);
    }

    #[test]
    fn zero_is_rejected_for_buffers_and_queue() {
        let mut config = AudioConfig::default();
        assert!(config.set(AudioResource::Buffers, 0).is_err());
        assert!(config.set(AudioResource::Queue, 0).is_err());
        // Lookahead may be zero (no lookahead).
        assert!(config.set(AudioResource::Lookahead, 0).is_ok());
    }

    #[test]
    fn out_of_range_is_rejected_with_the_bounds() {
        let mut config = AudioConfig::default();
        let error = config.set(AudioResource::Lookahead, 5000).unwrap_err();
        assert_eq!(
            error,
            AudioConfigError::OutOfRange {
                resource: AudioResource::Lookahead,
                value: 5000,
                min: 0,
                max: 1000,
            }
        );
    }

    #[test]
    fn parse_value_reads_integers() {
        assert_eq!(parse_value(AudioResource::Buffers, "512"), Ok(512));
        assert_eq!(parse_value(AudioResource::Buffers, " 64 "), Ok(64));
        assert_eq!(
            parse_value(AudioResource::Queue, "many"),
            Err(AudioConfigError::NotANumber {
                resource: AudioResource::Queue,
                text: "many".to_string(),
            })
        );
    }

    #[test]
    fn set_text_round_trips_with_format() {
        let mut config = AudioConfig::default();
        config.set_text(AudioResource::Buffers, "1024").unwrap();
        assert_eq!(config.format(AudioResource::Buffers), "1024");
    }

    #[test]
    fn names_are_stable() {
        assert_eq!(AudioResource::Lookahead.option(), "--audio-lookahead-ms");
        assert_eq!(AudioResource::Lookahead.command(), ":audio-lookahead");
        assert_eq!(AudioResource::Buffers.option(), "--audio-buffers");
        assert_eq!(AudioResource::Buffers.command(), ":audio-buffers");
        assert_eq!(AudioResource::Queue.option(), "--audio-queue");
        assert_eq!(AudioResource::Queue.command(), ":audio-queue");
    }

    #[test]
    fn exhaustion_diagnostic_names_the_limit_and_both_controls() {
        let message = AudioResource::Queue.exhausted(4096).to_string();
        assert!(message.contains("4096"), "{message}");
        assert!(message.contains(":audio-queue"), "{message}");
        assert!(message.contains("--audio-queue"), "{message}");
    }
}
