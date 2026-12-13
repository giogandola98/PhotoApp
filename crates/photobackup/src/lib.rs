//! Copia di sicurezza incrementale e verificata di una libreria PhotoApp
//! (vedi `docs/plan-0.1.6.md`, sezione 2).

pub mod cloud;
pub mod engine;
pub mod remote;
pub mod state;

pub use engine::{run, BackupError, Options, Outcome, Progress, Report};
pub use remote::{FsRemote, Remote};
pub use state::{Destination, State};
