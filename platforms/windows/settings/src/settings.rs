//! 设置页的共享部分:页面模型、设置项的读写与各类动作。

#[cfg(windows)]
pub mod actions;
pub mod consent;
pub mod ext;
pub mod model;
#[cfg(any(windows, test))]
mod receipts;
pub mod schema;
mod text;
#[cfg_attr(not(windows), allow(dead_code))]
mod update_state;
pub mod view;
