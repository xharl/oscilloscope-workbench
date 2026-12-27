//! Control events.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum EventKind {
    Param { path: String, value: f64 },
    Scene { name: String },
    Cue { name: String },
    Transport { playing: bool, beat: Option<f64> },
}

/// One timestamped event; `sample` is the sample-time it applies at.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Event {
    pub sample: u64,
    pub kind: EventKind,
}
