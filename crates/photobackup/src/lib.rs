//! Copia di sicurezza incrementale e verificata di una libreria PhotoApp
//! (vedi `docs/plan-0.1.6.md`, sezione 2).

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
/// Tipi dei segreti e delle chiavi, per chi chiama.
pub use age;
pub use age::secrecy;
pub use remote::{FsRemote, Remote};
pub use state::{Destination, RunEnd, State};
