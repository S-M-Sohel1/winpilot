//! winpilot-core: see and control Windows apps through UI Automation.
//!
//! All UI Automation work runs on one dedicated COM thread owned by [`Engine`].
//! Callers use its blocking methods; each returns compact text meant for an AI agent.

mod apps;
mod background;
mod capture;
mod clipboard;
mod confirm;
pub mod config;
mod control;
mod engine;
mod input;
pub mod shapes;
mod keys;
mod log;
mod marker;
mod ocr;
mod stop;
pub mod tools;
mod uia;
mod win;

pub use config::Config;
pub use control::{Control, PauseGuard};
pub use engine::{Engine, Screenshot, Target, WaitFor};
