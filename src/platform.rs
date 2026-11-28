//! The parts that differ per operating system.

#[cfg(windows)]
pub use crate::win::*;
#[cfg(target_os = "macos")]
pub use crate::mac::*;
