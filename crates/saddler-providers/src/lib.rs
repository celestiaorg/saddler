//! Agent harnesses behind [`saddler_core::Provider`], one feature each.

#[cfg(feature = "acp")]
pub mod acp;
#[cfg(feature = "compatible")]
pub mod compatible;
pub mod display;

#[cfg(feature = "claude")]
pub mod claude;
#[cfg(feature = "codex")]
pub mod codex;
#[cfg(any(feature = "claude", feature = "codex", feature = "acp"))]
pub mod discover;
