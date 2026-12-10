//! Registro minimo su stderr: i `log::warn!` del motore (file illeggibili,
//! cache non rigenerate…) non vanno persi. Nessuna dipendenza in più.

use log::{Level, LevelFilter, Log, Metadata, Record};

struct Stderr;

impl Log for Stderr {
    fn enabled(&self, m: &Metadata) -> bool {
        // Del motore anche le informazioni; delle librerie solo gli avvisi.
        let ours = m.target().starts_with("photocore") || m.target().starts_with("photoapp");
        m.level() <= Level::Warn || (ours && m.level() <= Level::Info)
    }

    fn log(&self, r: &Record) {
        if self.enabled(r.metadata()) {
            eprintln!("[{} {}] {}", r.level(), r.target(), r.args());
        }
    }

    fn flush(&self) {}
}

/// Attiva il registro (una volta; le chiamate successive non fanno nulla).
pub fn init() {
    static LOGGER: Stderr = Stderr;
    if log::set_logger(&LOGGER).is_ok() {
        log::set_max_level(LevelFilter::Info);
    }
}
