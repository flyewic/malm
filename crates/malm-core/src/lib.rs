//! Pure domain types and state machines for `malm`.
//!
//! This crate performs zero I/O and has no dependencies on other `malm-*` crates.

#![forbid(unsafe_code)]

pub mod cache;
pub mod config;
pub mod edit;
pub mod env;
pub mod gc;
pub mod hash;
pub mod lockfile;
pub mod shell;
pub mod task;
pub mod version;
