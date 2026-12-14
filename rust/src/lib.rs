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
pub mod audio;
pub mod buildinfo;
#[cfg(system_paranoia)]
pub mod cdda;
#[cfg(system_paranoia)]
pub mod cdda_sys;
pub mod cdtime;
pub mod config;
pub mod db;
pub mod discid;
pub mod drive;
pub mod fsafety;
pub mod genre;
pub mod library;
pub mod lock;
pub mod metadata;
pub mod naming;
pub mod netfetch;
pub mod pipeline;
pub mod progress;
pub mod session;
pub mod tagging;
pub mod toc;
pub mod todo;
pub mod ui;
pub mod web;
pub mod workdir;

pub use cdtime::{CDDA_BLOCKS_PER_SECOND, CDTime};
