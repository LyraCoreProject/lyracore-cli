//! The LyraCore CLI: a Release's `lyracore`, and the build and development commands of a Source
//! Checkout. Both run one Shard on one Native Host.

pub mod cmd;
pub mod config;
pub mod error;
pub mod harness;
pub mod http;
pub mod ops;
pub mod own_host;
pub mod proc;
pub mod project;
pub mod release;
pub mod rls;
pub mod rules;
pub mod state;
pub mod token;

pub use error::{Error, Result};
