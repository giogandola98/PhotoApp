//! Incremental, verified backup of a PhotoApp library
//! (see `docs/plan-0.1.6.md`, section 2).

pub mod cloud;
pub mod connect;
pub mod crypto;
pub mod engine;
pub mod layout;
pub mod location;
pub mod remote;
pub mod restore;
pub mod s3;
pub mod state;

pub use engine::{error_code, run, run_with, BackupError, Options, Outcome, Progress, Report};
pub use layout::Layout;
/// Secret and key types, for callers.
pub use age;
pub use age::secrecy;
pub use remote::{FsRemote, Remote};
pub use state::{Destination, RunEnd, State};
