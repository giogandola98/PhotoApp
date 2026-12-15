//! PhotoApp engine: catalog, lossless compressed store, import, thumbnails.
pub mod applephotos;
pub mod auto;
pub mod db;
pub mod edits;
pub mod error;
pub mod export;
pub mod faces;
pub mod fsx;
pub mod i18n;
pub mod import;
pub mod library;
pub mod logging;
pub mod meta;
pub mod store;
pub mod sync;
pub mod thumbs;

pub use library::Library;

/// Current Unix time in seconds (UTC).
pub fn now_secs() -> i64 {
    chrono::Utc::now().timestamp()
}
