//! Claude Code provider integration tests, one module per area.

#[path = "../support/mod.rs"]
mod support;

#[path = "../support/host_tool.rs"]
mod host_tool;

mod live;
mod runner;
mod stream;
