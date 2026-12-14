//! Errors with a kind the UI can recognize (besides the translated
//! message): the UI decides what to offer (e.g. "Import anyway", no
//! "Restore backup" for a library in use elsewhere).

/// Kind of an error that the UI handles in a special way.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorKind {
    /// The library is open in another process or computer.
    Locked,
    /// Catalog created by a newer version of PhotoApp.
    TooNew,
    /// Estimated free space is not enough for an import.
    NoSpace,
}

impl ErrorKind {
    pub fn code(self) -> &'static str {
        match self {
            ErrorKind::Locked => "locked",
            ErrorKind::TooNew => "too_new",
            ErrorKind::NoSpace => "no_space",
        }
    }
}

/// Message for the UI with the kind in front: `"[code] message"`
/// (e.g. `"[no_space] not enough space…"`). It is the only format in which
/// an error kind crosses the boundary with the UI, which recognizes it with
/// its counterpart in `src/errors.ts` (code made only of lowercase letters
/// and underscores, one space after the bracket) and strips it before
/// showing the message.
pub fn with_code(kind: ErrorKind, message: &str) -> String {
    format!("[{}] {message}", kind.code())
}

/// Error with a kind and its (already translated) message.
#[derive(Debug)]
pub struct Coded {
    pub kind: ErrorKind,
    pub message: String,
}

impl std::fmt::Display for Coded {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for Coded {}

/// `anyhow` error with a kind.
pub fn coded(kind: ErrorKind, message: impl Into<String>) -> anyhow::Error {
    anyhow::Error::new(Coded {
        kind,
        message: message.into(),
    })
}

/// Kind of an error, searched along the whole cause chain.
pub fn kind_of(e: &anyhow::Error) -> Option<ErrorKind> {
    e.chain()
        .find_map(|c| c.downcast_ref::<Coded>())
        .map(|c| c.kind)
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::Context;

    #[test]
    fn kind_survives_context() {
        let e: anyhow::Result<()> = Err(coded(ErrorKind::TooNew, "too new"));
        let e = e.context("opening").unwrap_err();
        assert_eq!(kind_of(&e), Some(ErrorKind::TooNew));
        assert_eq!(kind_of(&anyhow::anyhow!("other")), None);
        assert!(format!("{e:#}").contains("too new"));
        assert_eq!(with_code(ErrorKind::NoSpace, "full"), "[no_space] full");
    }
}
