//! Errori con un tipo riconoscibile dall'interfaccia (oltre al messaggio
//! tradotto): l'interfaccia decide cosa offrire (es. "Importa comunque",
//! niente "Ripristina backup" per una libreria in uso altrove).

/// Tipo di un errore che l'interfaccia tratta in modo particolare.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorKind {
    /// La libreria è aperta da un altro processo o computer.
    Locked,
    /// Catalogo creato da una versione più nuova di PhotoApp.
    TooNew,
    /// Spazio libero stimato insufficiente per un import.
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

/// Messaggio per l'interfaccia con il tipo davanti: `"[codice] messaggio"`
/// (es. `"[no_space] spazio insufficiente…"`). È l'unico formato con cui un
/// tipo d'errore attraversa il confine con l'interfaccia, che lo riconosce
/// con la sua controparte in `src/errors.ts` (codice di sole lettere
/// minuscole e trattini bassi, uno spazio dopo la parentesi) e lo toglie
/// prima di mostrare il messaggio.
pub fn with_code(kind: ErrorKind, message: &str) -> String {
    format!("[{}] {message}", kind.code())
}

/// Errore con un tipo e il suo messaggio (già tradotto).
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

/// Errore `anyhow` con un tipo.
pub fn coded(kind: ErrorKind, message: impl Into<String>) -> anyhow::Error {
    anyhow::Error::new(Coded {
        kind,
        message: message.into(),
    })
}

/// Tipo di un errore, cercato in tutta la catena delle cause.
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
        let e: anyhow::Result<()> = Err(coded(ErrorKind::TooNew, "troppo nuova"));
        let e = e.context("apertura").unwrap_err();
        assert_eq!(kind_of(&e), Some(ErrorKind::TooNew));
        assert_eq!(kind_of(&anyhow::anyhow!("altro")), None);
        assert!(format!("{e:#}").contains("troppo nuova"));
        assert_eq!(with_code(ErrorKind::NoSpace, "pieno"), "[no_space] pieno");
    }
}
