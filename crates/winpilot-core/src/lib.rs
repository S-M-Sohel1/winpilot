//! winpilot-core: see and control Windows apps through UI Automation.
//!
//! All UI Automation work runs on one dedicated COM thread owned by [`Engine`].
//! Callers use its blocking methods; each returns compact text meant for an AI agent.

pub mod config;
mod engine;
mod input;
mod log;
mod stop;
mod uia;
mod win;

pub use config::Config;
pub use engine::{Engine, Target};
