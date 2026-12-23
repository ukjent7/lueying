//! Isolated V1 contracts and pure candidate solver. No legacy writer registration.
mod action;
mod brain;
mod types;
mod unicode;
pub use unicode::visible;
mod ack;
mod session;
pub mod shadow;
pub use ack::*;
pub use action::*;
pub use brain::*;
pub use session::*;
pub use types::*;
pub mod brain_neural;
pub mod brain_phrase;
pub mod brain_stat;
pub mod calibration;
pub mod channel;
pub mod generation;
pub mod incremental;
mod network;
pub mod profile;
pub mod quality;
pub mod solver;
#[cfg(test)]
mod reading_tests;
#[cfg(test)]
mod stage3;
#[cfg(test)]
mod tests;

#[cfg(all(test, any(target_os = "linux", windows)))]
mod clean_eval;
