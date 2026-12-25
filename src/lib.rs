//! Lumen library target.
//!
//! Exposes the orchestration building blocks (channel wiring tasks, CLI
//! parsing, GPU probing, session launching) so they can be reused by the
//! `lumen` binary and exercised from integration tests without spawning a
//! full compositor. Business logic stays in the crate modules; this file is
//! declarations only.

pub mod cli;
pub mod hardware;
pub mod hyprland;
pub mod launch;
pub mod logging;
pub mod tasks;
pub mod turn;
