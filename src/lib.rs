pub mod assignment;
pub mod collectors;
pub mod config;
pub mod error;
pub mod httpclient;
pub mod ipc;
pub mod pacing;
pub mod process;
pub mod store;
pub mod util;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
pub const REPOSITORY: &str = "Deikus-LXXVII/annona";
pub mod daemon;
pub mod mcp;
pub mod metrics;
pub mod cli;
pub mod updater;
