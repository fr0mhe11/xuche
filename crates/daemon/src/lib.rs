//! Central `my-ime` daemon library exposing `ContextManager` and the async two-socket server.

pub mod context;
pub mod server;

pub use context::{ContextManager, HandleResult};
pub use server::{start_server, start_server_with_config_path, DaemonError, RunningDaemon};
