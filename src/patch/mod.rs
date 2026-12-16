//! Patch model.
//!
//! Global patch defaults live in the configuration; per-output values merge
//! over them. A patch kind runs only when the output opts into that kind.

pub mod json;
pub mod markdown;
