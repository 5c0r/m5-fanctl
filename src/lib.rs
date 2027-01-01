pub mod control;
pub mod hardware;
pub mod policy;
pub mod profiles;
pub mod rpm_edit;

#[cfg(feature = "ipc")]
pub mod ipc;
#[cfg(feature = "service")]
mod service;
#[cfg(feature = "service")]
pub use service::run as run_service;

#[cfg(feature = "terminal")]
mod cli;
#[cfg(feature = "terminal")]
mod runner;
#[cfg(feature = "terminal")]
mod ui;

#[cfg(feature = "terminal")]
pub use cli::main as cli_main;
#[cfg(feature = "terminal")]
pub(crate) use cli::{deg, optional, saved};
