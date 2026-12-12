//! OS integration, macOS proxy/CA helpers, mobile device bridges, setup site,
//! workspace snapshots, update checker, single-instance lock, and command runner abstraction.

pub mod adb_pairing;
pub mod applications;
pub mod cert;
pub mod device_control;
pub mod device_inventory;
pub mod device_setup;
pub mod devices;
pub mod instance_lock;
pub mod os;
pub mod power;
pub mod runner;
pub mod setup_site;
pub mod socket_owners;
pub mod system_proxy;
pub mod tooling;
pub mod updater;
pub mod workspaces;

pub use runner::{
    BoxFuture, CommandFuture, CommandOutput, CommandRunner, PlatformError, TokioCommandRunner,
};
