//! Motore di PhotoApp: catalogo, archivio compresso lossless, import, miniature.
pub mod applephotos;
pub mod auto;
pub mod db;
pub mod edits;
pub mod error;
pub mod export;
pub mod faces;
pub mod i18n;
pub mod import;
pub mod library;
pub mod logging;
pub mod meta;
pub mod store;
pub mod thumbs;

pub use library::Library;
