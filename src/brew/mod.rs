//! The `brew` applet: Homebrew bottles in the sandbox's own prefix
//! (`add-brew-package-layer`), built on zerobrew linked as a library.
//!
//! [`macho`] is compiled in every build so its tests run everywhere; the
//! applet itself, which links zerobrew, only with the research-only
//! `research-brew` feature.

pub mod macho;

#[cfg(feature = "research-brew")]
pub mod applet;
