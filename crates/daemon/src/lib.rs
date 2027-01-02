//! Central `xuche` daemon library exposing `ContextManager` and the async two-socket server.

pub mod context;
pub mod server;

pub use context::{Clock, ContextManager, HandleResult, SystemClock, DUPLICATE_TOGGLE_WINDOW};
pub use server::{
    start_server, start_server_with_clock, start_server_with_config_path, DaemonError,
    RunningDaemon,
};
