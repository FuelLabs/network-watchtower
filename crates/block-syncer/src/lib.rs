#![deny(clippy::arithmetic_side_effects)]
#![deny(clippy::cast_possible_truncation)]
#![deny(unused_crate_dependencies)]
#![deny(warnings)]

pub mod block_syncer;
mod compression_database;
pub mod config;
pub mod replay;

// Dev-dependencies of the integration tests.
#[cfg(test)]
use fuel_core_client as _;
#[cfg(test)]
use postcard as _;
