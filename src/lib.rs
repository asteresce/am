//! `tack` — *pinned assets, fastened into place* — manages pinned filesystem
//! and Git inputs and reconciles them into exact project-relative output paths.
//!
//! It supports verbatim copies, optional Markdown frontmatter patches, and
//! JSON merge patches. The configuration model lives in [`config`], the
//! resolved state in [`lock`] and [`manifest`], input materialization in
//! [`input`], patch semantics in [`patch`], reconciliation in [`engine`],
//! project-local cache management in [`cache`], and the command surface in
//! [`cli`] with implementations in [`commands`]. Configuration rules are
//! enforced by [`validate`].

pub mod cache;
pub mod cli;
pub mod commands;
pub mod config;
pub mod engine;
pub mod fsx;
pub mod guard;
pub mod hash;
pub mod input;
pub mod lock;
pub mod manifest;
pub mod patch;
pub mod paths;
pub mod ui;
pub mod validate;
