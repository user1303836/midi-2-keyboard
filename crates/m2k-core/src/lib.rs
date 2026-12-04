//! Core of midi-2-keyboard: the config model, its persistence, and the engine.

pub mod app;
pub mod crash;
pub mod engine;
pub mod events;
pub mod model;
pub mod runtime;
pub mod store;

pub use app::{AppInfo, DriverResult, DriverStatus, RuntimeEvent, Snapshot};
pub use runtime::{Runtime, RuntimeOptions};
pub use engine::{BenchEngine, Engine, EngineOptions, MidiSink, NullMidiSink};
pub use events::{EngineEvent, EngineStatus, FiredLog, MidiLog, Outcome, SkipReason};
pub use model::*;
