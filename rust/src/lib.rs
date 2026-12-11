//! jack-rs — a clean Rust reimplementation of the Jack CLI CD ripper.
//!
//! Layers (dependencies point downwards):
//!
//! - `ui` — TUI (dumb + ratatui) and web (axum + SSE) frontends
//! - `pipeline` — workdir discovery, todo generation, progress log,
//!   rip/encode orchestration
//! - domain modules — TOC model, CDTime, disc IDs, metadata, config,
//!   naming, tagging
//!
//! See README.md for the full design.

pub mod albumart;
pub mod cdtime;
pub mod config;
pub mod db;
pub mod discid;
pub mod genre;
pub mod metadata;
pub mod naming;
pub mod pipeline;
pub mod progress;
pub mod session;
pub mod tagging;
pub mod todo;
pub mod toc;
pub mod ui;
pub mod web;
pub mod workdir;

pub use cdtime::{CDTime, CDDA_BLOCKS_PER_SECOND};