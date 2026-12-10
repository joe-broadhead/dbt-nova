#![warn(clippy::all)]
#![warn(clippy::pedantic)]
#![allow(clippy::module_name_repetitions)]

pub mod cli;
pub mod config;
pub mod dbt_types;
pub(crate) mod deploy;
pub mod error;
pub mod logging;
pub mod manifest;
pub mod nova_meta;
pub mod params;
pub mod responses;
pub(crate) mod scope;
pub mod server;
pub(crate) mod sql_policy;
pub mod tools;
pub mod utils;
pub mod warehouse;

pub use config::DbtNovaConfig;
pub use error::{DbtNovaError, Result};
pub use manifest::search::{ManifestSearch, ManifestSearchHandle};
pub use server::mcp::DbtNovaServer;

#[cfg(test)]
mod tests;
