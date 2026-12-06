//! The native runtime's own source files, included unchanged.

// Guest binaries run under Linux without macOS DYLD exec redirection.
mod redirect {
    pub fn restore() {}
}

#[path = "../../../../src/runtime/names.rs"]
mod names;
pub use names::*;

#[path = "../../../../src/runtime/applets.rs"]
pub mod applets;

#[path = "../../../../src/runtime/sh.rs"]
pub mod sh;
