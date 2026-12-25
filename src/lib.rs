//! The parts of one-unit that need no git, no cargo and no files: for a caller that has a change's files as text,
//! such as a server that reads them through an API.
//!
//! - [`reach`]: which crates of a workspace a change reaches, from `Cargo.lock`, where each package by path is and its
//!   manifest's `reads`; and which of them a lint of it can answer differently for.
//! - [`platforms`]: which crates of a workspace can behave differently on one target than on another, from their
//!   manifests and sources.
//! - [`mod@cfg`]: `cfg` predicates and their value on a target.
//! - [`named`]: which files a Rust file can read from another crate's directory.
//! - [`deps`]: which packages a change to `Cargo.lock` or the root `Cargo.toml` is about.

pub mod cfg;
pub mod deps;
mod interface;
pub mod named;
pub mod platforms;
pub mod reach;
