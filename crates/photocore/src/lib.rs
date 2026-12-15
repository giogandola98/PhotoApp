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

/// Time since the Unix epoch; zero for a time before it (clock set back).
fn since_epoch(t: std::time::SystemTime) -> std::time::Duration {
    t.duration_since(std::time::UNIX_EPOCH).unwrap_or_default()
}

/// Current Unix time in nanoseconds (0 if the clock is before 1970).
pub fn now_nanos() -> u128 {
    since_epoch(std::time::SystemTime::now()).as_nanos()
}

/// Current Unix time in milliseconds (0 if the clock is before 1970).
pub fn now_millis() -> u128 {
    since_epoch(std::time::SystemTime::now()).as_millis()
}

/// Modification time of a file in Unix nanoseconds; 0 if the file system
/// does not give it or it is before 1970.
pub fn mtime_nanos(md: &std::fs::Metadata) -> u128 {
    md.modified().map_or(0, |t| since_epoch(t).as_nanos())
}

#[cfg(test)]
mod tests {
    #[test]
    fn epoch_helpers_are_consistent() {
        let ms = super::now_millis();
        let ns = super::now_nanos();
        // +1 ms of slack: the wall clock may step between the two reads.
        assert!(ms > 0 && ns / 1_000_000 + 1 >= ms);
        let d = tempfile::tempdir().unwrap();
        let md = std::fs::metadata(d.path()).unwrap();
        assert_eq!(
            super::mtime_nanos(&md),
            md.modified()
                .unwrap()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
    }
}
