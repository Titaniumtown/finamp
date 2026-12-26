//! Planned transitions ("smart mixes"): per-track edge analysis, a planner
//! that picks how two tracks should meet, and the DSP that renders the plan.

pub mod analyze;
pub mod policy;
pub mod planner;
pub mod queue;
pub mod render;
pub mod types;

pub use types::*;
