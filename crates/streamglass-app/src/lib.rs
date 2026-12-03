//! Unified Streamglass application runtime, in-process UI bridge, and CLI parsing.

pub mod bridge;
pub mod cli;
pub mod runtime;

pub use bridge::RealEngineBridge;
pub use cli::CliOptions;
pub use cli::parse_cli_args;
pub use runtime::AppRuntime;
pub use runtime::AppRuntimeOptions;
pub use runtime::resolve_data_dir;
