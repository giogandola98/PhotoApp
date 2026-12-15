//! Filesystem helpers shared by the workspace crates.

use std::io;
use std::path::Path;

/// Removes a file; a file that is already gone is not an error.
/// Returns `true` if something was removed, `false` if it did not exist.
pub fn remove_file_if_exists(path: &Path) -> io::Result<bool> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

/// Removes a folder and its content; a folder that is already gone is not an
/// error. Returns `true` if something was removed, `false` if it did not exist.
pub fn remove_dir_all_if_exists(path: &Path) -> io::Result<bool> {
    match std::fs::remove_dir_all(path) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

/// Character not allowed in a file name on some system (Windows forbids
/// `/\:*?"<>|`; `/` separates paths everywhere) or that would hide in it
/// (control characters).
pub fn forbidden_name_char(c: char) -> bool {
    c.is_control() || matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn forbidden_name_chars() {
        for c in [
            '/', '\\', ':', '*', '?', '"', '<', '>', '|', '\0', '\n', '\t', '\u{7f}',
        ] {
            assert!(forbidden_name_char(c), "{c:?}");
        }
        for c in ['a', 'Z', '0', '.', '-', '_', ' ', 'é', 'ж', '日'] {
            assert!(!forbidden_name_char(c), "{c:?}");
        }
    }

    #[test]
    fn missing_is_not_an_error() {
        let d = tempfile::tempdir().unwrap();
        let f = d.path().join("f");
        assert!(!remove_file_if_exists(&f).unwrap());
        std::fs::write(&f, b"x").unwrap();
        assert!(remove_file_if_exists(&f).unwrap());
        assert!(!remove_file_if_exists(&f).unwrap());
        let dir = d.path().join("d");
        assert!(!remove_dir_all_if_exists(&dir).unwrap());
        std::fs::create_dir_all(dir.join("x")).unwrap();
        assert!(remove_dir_all_if_exists(&dir).unwrap());
    }
}
