//! Softwake Phase-1 daemon (`softwaked`).
//!
//! Strictly scoped to local **Wake -> Conversation -> Sleep** (ADR-0054).
//! Boots into [`softwake_state::VoiceState::Sleep`] with zero network access.

mod cli;
mod runtime;
mod serve;

pub use cli::execute;
pub use runtime::{DaemonRuntime, TransitionOutcome, build_stamp};
pub use serve::{ServeError, run as run_serve};
