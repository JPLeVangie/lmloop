//! lmloop Rust rewrite, milestone 1: native run store, ownership lease,
//! diagnostic gate, and the CLI over them. No worker, no model, no Git writes.

pub mod cli;
pub mod edge;
pub mod gate;
pub mod git;
pub mod lease;
pub mod operator;
pub mod plan;
pub mod project;
pub mod protocol;
pub mod runner;
pub mod serial;
pub mod state;
mod strict_json;
pub mod tui;
pub mod web;
pub mod worker;
