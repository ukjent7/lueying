//! V1 contracts and candidate solver.
mod action;
mod brain;
mod types;
mod unicode;
pub use unicode::visible;
mod ack;
pub mod punct;
mod sensitive;
mod session;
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
#[cfg(test)]
mod reading_tests;
pub mod solver;
#[cfg(test)]
mod stage3;
#[cfg(test)]
mod tests;

#[cfg(all(test, any(target_os = "linux", windows)))]
mod clean_eval;
