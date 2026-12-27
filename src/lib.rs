//! shellllm: natural language to shell command. See SPEC.md and docs/DESIGN.md.

pub mod backend;
pub mod client;
pub mod config;
pub mod daemon;
pub mod install;
pub mod installed;
pub mod knowledge;
pub mod log;
pub mod paths;
pub mod proto;
pub mod sanitize;
pub mod validate;
