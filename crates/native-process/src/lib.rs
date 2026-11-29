//! Narrow Win32 boundary. Children are created suspended, assigned to a
//! kill-on-close job, then resumed. No child can run before containment.
#![deny(unsafe_op_in_unsafe_fn)]

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use windows::*;

#[cfg(windows)]
mod maintenance;
#[cfg(windows)]
pub use maintenance::*;

#[cfg(windows)]
mod console;
#[cfg(windows)]
pub use console::detach_owned_console;

#[cfg(windows)]
mod environment;
#[cfg(windows)]
pub use environment::add_to_machine_path;

pub mod path_list;
