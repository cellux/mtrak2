//! Standard MIDI File import/export and project metadata for mtrak.
//!
//! Project structure is stored in standards-valid sequencer-specific
//! meta-events (`FF 7F`), alongside a rendered ordinary-MIDI fallback that the
//! loader discards when authoritative project metadata is present.

#![forbid(unsafe_code)]

pub mod project_metadata;
pub mod smf;

pub use project_metadata::{Project, ProjectMetadataError};
