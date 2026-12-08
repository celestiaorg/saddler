//! Agent harnesses behind [`saddler_core::Provider`], one feature each.

pub mod display;

#[cfg(feature = "claude")]
pub mod claude;
#[cfg(feature = "codex")]
pub mod codex;
#[cfg(any(feature = "claude", feature = "codex"))]
pub mod discover;
