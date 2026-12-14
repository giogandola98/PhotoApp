//! Destinazione S3 e compatibili (AWS, Backblaze B2, Cloudflare R2, Wasabi,
//! MinIO). Sempre in formato repository (vedi `layout`).
//!
//! - Richieste firmate (SigV4 nell'URL, `rusty-s3`) con un client HTTP
//!   bloccante: va usato da un thread di lavoro, mai dentro un comando
//!   asincrono di Tauri.
//! - Ogni corpo inviato porta `Content-MD5` (firmato): il servizio rifiuta
//!   byte arrivati diversi. La verifica dopo la scrittura confronta
//!   dimensione ed ETag con un `HEAD`, senza riscaricare; se l'ETag non è
//!   l'MD5 (cifratura lato server con KMS) si rilegge.
//! - Oltre [`PART`] byte si carica a parti; un errore annulla il caricamento
//!   (niente parti abbandonate da pagare).
//! - Errori senza URL (che contengono la firma), credenziali o query string;
//!   nessun redirect seguito.

use crate::remote::{check_rel, Remote};
use age::secrecy::{ExposeSecret, SecretString};
use anyhow::{bail, Context, Result};
use base64::Engine as _;
use md5::{Digest, Md5};
use rusty_s3::{actions, Bucket, Credentials, S3Action, UrlStyle};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::io::{Read, Write};
use std::sync::Mutex;
use std::time::Duration;

/// Dimensione delle parti nei caricamenti grandi (fino a 10 000 parti:
/// oggetti fino a circa 156 GiB).
pub const PART: usize = 16 << 20;
/// Validità delle firme: ogni richiesta parte subito.
const SIGN_FOR: Duration = Duration::from_secs(3600);
/// Attesa massima di una risposta o di una lettura del corpo.
const IO_TIMEOUT: Duration = Duration::from_secs(120);
/// Invio di una parte (16 MiB): anche con una linea lenta (circa 0,25 Mbit/s).
const PUT_TIMEOUT: Duration = Duration::from_secs(600);
/// Controllo di raggiungibilità.
const PROBE_TIMEOUT: Duration = Duration::from_secs(8);
/// Pagina di un elenco (il massimo di S3).
const LIST_PAGE: usize = 1000;
/// Tetti alle risposte testuali: un servizio ostile o sbagliato non deve
/// riempire la memoria.
const ERROR_MAX: u64 = 64 << 10;
const ANSWER_MAX: u64 = 16 << 20;

/// Corpo testuale di una risposta, al massimo `cap` byte.
fn text_capped(r: reqwest::blocking::Response, cap: u64) -> Result<String> {
    let mut buf = Vec::new();
    r.take(cap + 1).read_to_end(&mut buf).map_err(|e| anyhow::anyhow!("S3: {e}"))?;
    if buf.len() as u64 > cap {
        bail!("S3: risposta troppo grande");
    }
    Ok(String::from_utf8_lossy(&buf).into_owned())
}
/// Tentativi per gli errori passeggeri (rete, 500, 503).
const TRIES: u32 = 4;
/// Pagine di elenco al massimo (1000 nomi l'una): oltre, la destinazione
/// non è nostra o è rotta.
const MAX_LIST_PAGES: usize = 10_000;

/// Configurazione di una destinazione S3 (nello stato della copia, senza
/// segreti).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct S3Config {
    /// `https://s3.eu-central-1.amazonaws.com`, `https://<id>.r2.cloudflarestorage.com`…
    pub endpoint: String,
    pub region: String,
    pub bucket: String,
    /// Cartella nel bucket (`PhotoApp/Libreria`), senza `/` iniziale o finale.
    #[serde(default)]
    pub prefix: String,
    /// Indirizzi `https://host/bucket` invece di `https://bucket.host`
    /// (MinIO, alcuni servizi compatibili).
    #[serde(default)]
    pub path_style: bool,
    /// Identificativo della chiave di accesso (non è il segreto).
    pub access_key: String,
    /// HTTP in chiaro: solo per un server nella rete locale, scelto
    /// esplicitamente.
    #[serde(default)]
    pub allow_http: bool,
}

pub struct S3Remote {
    bucket: Bucket,
    creds: Credentials,
    /// Cartella nel bucket con `/` finale, o vuota.
    root: String,
    client: reqwest::blocking::Client,
    /// Oggetti scritti da questo giro: dimensione, BLAKE3 inviato ed ETag
    /// atteso, per la verifica senza riscaricare.
    written: Mutex<HashMap<String, (u64, String, String)>>,
}

impl std::fmt::Debug for S3Remote {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Mai le credenziali nei log.
        f.debug_struct("S3Remote")
            .field("bucket", &self.bucket.name())
            .field("root", &self.root)
            .finish_non_exhaustive()
    }
}

/// Errore di una richiesta S3, già ripulito.
#[derive(Debug)]
struct S3Error {
    status: Option<u16>,
    code: String,
    /// Vale la pena riprovare (rete, 500, 503, limite di richieste).
    transient: bool,
}

impl std::fmt::Display for S3Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.status {
            Some(s) => write!(f, "S3 {s} {}", self.code),
            None => write!(f, "S3 {}", self.code),
        }
    }
}
impl std::error::Error for S3Error {}

/// Errore di rete senza l'URL firmato.
fn net_error(e: reqwest::Error) -> anyhow::Error {
    let e = e.without_url();
    let code = if e.is_timeout() {
        "timeout".to_string()
    } else if e.is_connect() {
        "connessione non riuscita".to_string()
    } else {
        // Il testo di reqwest senza URL: tipo di errore, mai la query.
        scrub(&e.to_string())
    };
    S3Error {
        status: None,
        code,
        transient: true,
    }
    .into()
}

/// Toglie da un testo ciò che sembra una firma o una credenziale.
pub fn scrub(s: &str) -> String {
    s.split_whitespace()
        .map(|w| {
            let lw = w.to_ascii_lowercase();
            if lw.contains("x-amz-") || lw.contains("signature") || lw.contains("credential") || w.contains('?') {
                "[…]"
            } else {
                w
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Testo del primo elemento `<tag>` di una risposta XML.
fn xml_value(body: &str, tag: &str) -> Option<String> {
    let (_, rest) = body.split_once(&format!("<{tag}>"))?;
    let (v, _) = rest.split_once(&format!("</{tag}>"))?;
    Some(v.trim().to_string())
}

/// Codice di errore S3 dal corpo XML (`<Code>NoSuchBucket</Code>`).
fn error_code(body: &str) -> String {
    xml_value(body, "Code")
        .map(|c| c.chars().filter(|c| c.is_ascii_alphanumeric()).take(64).collect())
        .unwrap_or_default()
}

fn md5_b64(data: &[u8]) -> (String, [u8; 16]) {
    let d: [u8; 16] = Md5::digest(data).into();
    (base64::engine::general_purpose::STANDARD.encode(d), d)
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// Legge fino a `buf.len()` byte (meno solo alla fine di `src`).
fn read_full(src: &mut dyn Read, buf: &mut Vec<u8>, max: usize) -> Result<()> {
    buf.clear();
    let mut chunk = vec![0u8; 1 << 20];
    while buf.len() < max {
        let want = (max - buf.len()).min(chunk.len());
        let n = src.read(&mut chunk[..want])?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
    }
    Ok(())
}

impl S3Remote {
    pub fn new(cfg: &S3Config, secret: &SecretString) -> Result<Self> {
        // Il fornitore di crittografia di rustls: lo stesso dell'app (che lo
        // installa all'avvio), qui anche per i test e il comando da terminale.
        #[allow(deprecated)]
        let _ = rustls::crypto::ring::default_provider().install_default();
        let endpoint: url::Url = cfg.endpoint.trim().parse().context("indirizzo S3 non valido")?;
        match endpoint.scheme() {
            "https" => {}
            "http" if cfg.allow_http => {
                log::warn!("copia di sicurezza su S3 senza cifratura del trasporto (http)");
            }
            _ => bail!(photocore::tr!(BackupS3NeedsHttps)),
        }
        if !endpoint.username().is_empty() || endpoint.password().is_some() || endpoint.query().is_some() {
            bail!("l'indirizzo S3 non deve contenere credenziali o parametri");
        }
        let style = if cfg.path_style {
            UrlStyle::Path
        } else {
            UrlStyle::VirtualHost
        };
        let bucket = Bucket::new(endpoint, style, cfg.bucket.trim().to_string(), cfg.region.trim().to_string())
            .map_err(|e| anyhow::anyhow!("bucket S3 non valido: {e}"))?;
        let prefix = cfg.prefix.trim().trim_matches('/');
        let root = if prefix.is_empty() {
            String::new()
        } else {
            check_rel(prefix)?;
            format!("{prefix}/")
        };
        let client = reqwest::blocking::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(30))
            // Nel client bloccante il limite vale per l'attesa della risposta
            // e per ogni singola lettura del corpo, non per il totale: un
            // video grande si scarica comunque, una connessione ferma si
            // chiude. Gli invii di una parte hanno un limite più largo (vedi
            // `PUT_TIMEOUT`).
            .timeout(IO_TIMEOUT)
            .tcp_keepalive(Duration::from_secs(30))
            .https_only(!cfg.allow_http)
            .build()
            .map_err(net_error)?;
        Ok(Self {
            bucket,
            creds: Credentials::new(cfg.access_key.trim(), secret.expose_secret()),
            root,
            client,
            written: Mutex::new(HashMap::new()),
        })
    }

    fn key(&self, path: &str) -> Result<String> {
        check_rel(path)?;
        Ok(format!("{}{path}", self.root))
    }

    /// Esegue una richiesta, riprovando gli errori passeggeri. `build`
    /// prepara la richiesta a ogni tentativo.
    fn send(
        &self,
        build: &dyn Fn() -> reqwest::blocking::RequestBuilder,
        ok_404: bool,
    ) -> Result<Option<reqwest::blocking::Response>> {
        self.send_tries(build, ok_404, TRIES)
    }

    fn send_tries(
        &self,
        build: &dyn Fn() -> reqwest::blocking::RequestBuilder,
        ok_404: bool,
        tries: u32,
    ) -> Result<Option<reqwest::blocking::Response>> {
        let mut last = None;
        for attempt in 0..tries {
            if attempt > 0 {
                std::thread::sleep(Duration::from_millis(500 << attempt));
            }
            let err = match build().send() {
                Err(e) => net_error(e),
                Ok(r) if r.status().is_success() => return Ok(Some(r)),
                Ok(r) if ok_404 && r.status().as_u16() == 404 => return Ok(None),
                Ok(r) => {
                    let status = r.status().as_u16();
                    let body = text_capped(r, ERROR_MAX).unwrap_or_default();
                    S3Error {
                        status: Some(status),
                        code: error_code(&body),
                        transient: matches!(status, 500 | 502 | 503 | 504 | 429),
                    }
                    .into()
                }
            };
            let transient = err.downcast_ref::<S3Error>().is_some_and(|e| e.transient);
            if !transient {
                return Err(err);
            }
            log::info!("S3: tentativo {} non riuscito: {err}", attempt + 1);
            last = Some(err);
        }
        Err(last.unwrap_or_else(|| anyhow::anyhow!("S3")))
    }

    fn put_single(&self, key: &str, body: Vec<u8>) -> Result<String> {
        let (md5, raw) = md5_b64(&body);
        let mut a = actions::PutObject::new(&self.bucket, Some(&self.creds), key);
        a.headers_mut().insert("content-md5", md5.clone());
        let url = a.sign(SIGN_FOR);
        self.send(
            &|| {
                self.client
                    .put(url.clone())
                    .timeout(PUT_TIMEOUT)
                    .header("content-md5", &md5)
                    .body(body.clone())
            },
            false,
        )?;
        Ok(hex(&raw))
    }

    /// Caricamento a parti. Restituisce l'ETag atteso (MD5 degli MD5 delle
    /// parti, `-<numero di parti>`).
    fn put_multipart(&self, key: &str, first: Vec<u8>, src: &mut dyn Read) -> Result<(u64, String)> {
        let create = actions::CreateMultipartUpload::new(&self.bucket, Some(&self.creds), key);
        let url = create.sign(SIGN_FOR);
        let r = self
            .send(&|| self.client.post(url.clone()), false)?
            .context("S3")?;
        let text = text_capped(r, ANSWER_MAX)?;
        // Letto a mano: alcuni servizi compatibili rispondono senza lo
        // spazio dei nomi XML che il parser di `rusty-s3` richiede.
        let id = xml_value(&text, "UploadId")
            .filter(|v| !v.is_empty())
            .context("S3: risposta non valida all'avvio del caricamento")?;
        let res = self.upload_parts(key, &id, first, src);
        if res.is_err() {
            let abort = actions::AbortMultipartUpload::new(&self.bucket, Some(&self.creds), key, &id);
            let url = abort.sign(SIGN_FOR);
            if let Err(e) = self.send(&|| self.client.delete(url.clone()), true) {
                log::warn!("S3: caricamento a parti non annullato: {e:#}");
            }
        }
        res
    }

    fn upload_parts(&self, key: &str, id: &str, first: Vec<u8>, src: &mut dyn Read) -> Result<(u64, String)> {
        let mut etags: Vec<String> = Vec::new();
        let mut digests: Vec<u8> = Vec::new();
        let mut total = 0u64;
        let mut buf = first;
        loop {
            if buf.is_empty() {
                break;
            }
            let number = u16::try_from(etags.len() + 1).ok().filter(|&n| n <= 10_000).context("file troppo grande per S3")?;
            let (md5, raw) = md5_b64(&buf);
            let mut a = actions::UploadPart::new(&self.bucket, Some(&self.creds), key, number, id);
            a.headers_mut().insert("content-md5", md5.clone());
            let url = a.sign(SIGN_FOR);
            let r = self
                .send(
                    &|| {
                        self.client
                            .put(url.clone())
                            .timeout(PUT_TIMEOUT)
                            .header("content-md5", &md5)
                            .body(buf.clone())
                    },
                    false,
                )?
                .context("S3")?;
            let etag = r
                .headers()
                .get("etag")
                .and_then(|v| v.to_str().ok())
                .context("S3: parte senza ETag")?
                .to_string();
            etags.push(etag);
            digests.extend_from_slice(&raw);
            total += buf.len() as u64;
            let last = buf.len() < PART;
            if last {
                break;
            }
            read_full(src, &mut buf, PART)?;
        }
        let complete = actions::CompleteMultipartUpload::new(
            &self.bucket,
            Some(&self.creds),
            key,
            id,
            etags.iter().map(String::as_str),
        );
        let url = complete.sign(SIGN_FOR);
        let body = actions::CompleteMultipartUpload::new(
            &self.bucket,
            Some(&self.creds),
            key,
            id,
            etags.iter().map(String::as_str),
        )
        .body();
        let r = self
            .send(&|| self.client.post(url.clone()).body(body.clone()), false)?
            .context("S3")?;
        // Un errore può arrivare con stato 200 nel corpo della risposta.
        let text = text_capped(r, ANSWER_MAX)?;
        if text.contains("<Error>") {
            bail!(S3Error {
                status: Some(200),
                code: error_code(&text),
                transient: false,
            });
        }
        let etag = format!("{}-{}", hex(&Md5::digest(&digests)), etags.len());
        Ok((total, etag))
    }

    fn head(&self, path: &str) -> Result<Option<(u64, String)>> {
        let key = self.key(path)?;
        let a = actions::HeadObject::new(&self.bucket, Some(&self.creds), &key);
        let url = a.sign(SIGN_FOR);
        let Some(r) = self.send(&|| self.client.head(url.clone()), true)? else {
            return Ok(None);
        };
        let size = r
            .headers()
            .get("content-length")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse().ok())
            .context("S3: oggetto senza dimensione")?;
        let etag = r
            .headers()
            .get("etag")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .trim_matches('"')
            .to_string();
        Ok(Some((size, etag)))
    }

    /// Nomi e dimensioni sotto `prefix` (con `delimiter`, solo il livello).
    fn list_keys(&self, prefix: &str, delimiter: bool, max: Option<usize>) -> Result<Vec<(String, u64)>> {
        let mut out = Vec::new();
        let mut token: Option<String> = None;
        for _ in 0..MAX_LIST_PAGES {
            let mut a = actions::ListObjectsV2::new(&self.bucket, Some(&self.creds));
            a.with_prefix(prefix.to_string());
            if delimiter {
                a.with_delimiter("/");
            }
            if let Some(m) = max {
                a.with_max_keys(m);
            }
            if let Some(t) = &token {
                a.with_continuation_token(t.clone());
            }
            let url = a.sign(SIGN_FOR);
            let r = self
                .send(&|| self.client.get(url.clone()), false)?
                .context("S3")?;
            let text = text_capped(r, ANSWER_MAX)?;
            let page = actions::ListObjectsV2::parse_response(&text)
                .map_err(|_| anyhow::anyhow!("S3: elenco non valido"))?;
            for c in page.contents {
                if let Some(rest) = c.key.strip_prefix(prefix) {
                    out.push((rest.to_string(), c.size.unwrap_or(0)));
                }
            }
            if max.is_some() {
                return Ok(out);
            }
            match page.next_continuation_token {
                Some(t) => token = Some(t),
                None => return Ok(out),
            }
        }
        bail!("S3: elenco troppo lungo")
    }

    fn get_into(&self, path: &str, out: &mut dyn Write) -> Result<(u64, String)> {
        let key = self.key(path)?;
        let a = actions::GetObject::new(&self.bucket, Some(&self.creds), &key);
        let url = a.sign(SIGN_FOR);
        let mut r = self
            .send(&|| self.client.get(url.clone()), false)?
            .context("S3")?;
        crate::remote::pump(&mut r, out)
    }
}

/// Il bucket è protetto dalle eliminazioni (versioning o Object Lock)?
/// Dalle risposte di `?versioning` e `?object-lock`: `None` se il servizio
/// non lo dice (permesso negato, funzione non supportata).
fn protected_from(versioning: Option<&str>, lock: Option<&str>) -> Option<bool> {
    let enabled = |t: Option<&str>, tag| t.and_then(|t| xml_value(t, tag)).is_some_and(|v| v == "Enabled");
    if enabled(versioning, "Status") || enabled(lock, "ObjectLockEnabled") {
        return Some(true);
    }
    // Versioning mai attivato o sospeso, e Object Lock assente: entrambe le
    // risposte ci sono, senza "Enabled". Se una manca non si sa.
    versioning.and(lock).map(|_| false)
}

impl S3Remote {
    /// Protezione del bucket dalle eliminazioni: con versioning od Object
    /// Lock una cancellazione con le sole chiavi della copia si può
    /// recuperare. Non è una garanzia: chi ha i permessi sulle versioni
    /// cancella comunque, e Object Lock senza conservazione predefinita non
    /// protegge (da controllare, vedi il piano).
    pub fn protection(&self) -> Option<bool> {
        let get = |q: &'static str| -> Option<String> {
            let mut a = actions::GetObject::new(&self.bucket, Some(&self.creds), "");
            a.query_mut().insert(q, "");
            let url = a.sign(SIGN_FOR);
            // Senza Object Lock configurato la risposta è 404.
            match self.send(&|| self.client.get(url.clone()), true) {
                Ok(Some(r)) => text_capped(r, ERROR_MAX).ok(),
                Ok(None) => Some(String::new()),
                Err(e) => {
                    log::info!("S3: protezione del bucket non letta ({q}): {e}");
                    None
                }
            }
        };
        protected_from(get("versioning").as_deref(), get("object-lock").as_deref())
    }
}

impl Remote for S3Remote {
    fn probe(&self) -> Result<()> {
        // Una sola richiesta, senza tentativi ripetuti: il controllo deve
        // rispondere in pochi secondi (vedi il PROBE_TIMEOUT dell'app).
        let mut a = actions::ListObjectsV2::new(&self.bucket, Some(&self.creds));
        a.with_prefix(self.root.clone());
        a.with_delimiter("/");
        a.with_max_keys(1);
        let url = a.sign(SIGN_FOR);
        let res = self.send_tries(&|| self.client.get(url.clone()).timeout(PROBE_TIMEOUT), false, 1);
        match res {
            Ok(_) => Ok(()),
            Err(e) if e.downcast_ref::<S3Error>().is_some_and(|s| s.status.is_none()) => {
                log::info!("S3 non raggiungibile: {e}");
                Err(crate::engine::BackupError::Unreachable.into())
            }
            Err(e) => Err(e),
        }
    }

    fn stat(&self, path: &str) -> Result<Option<u64>> {
        Ok(self.head(path)?.map(|(n, _)| n))
    }

    fn put(&self, path: &str, src: &mut dyn Read) -> Result<(u64, String)> {
        let key = self.key(path)?;
        let mut hashing = Hashing {
            inner: src,
            h: blake3::Hasher::new(),
        };
        let mut first = Vec::new();
        read_full(&mut hashing, &mut first, PART)?;
        let (n, etag) = if first.len() < PART {
            let n = first.len() as u64;
            (n, self.put_single(&key, first)?)
        } else {
            self.put_multipart(&key, first, &mut hashing)?
        };
        let sent = hashing.h.finalize().to_hex().to_string();
        self.written
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(path.to_string(), (n, sent.clone(), etag));
        Ok((n, sent))
    }

    fn verify(&self, path: &str, size: u64, sent: &str) -> Result<bool> {
        let expected = self
            .written
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(path)
            .filter(|(n, h, _)| *n == size && h == sent)
            .map(|(_, _, etag)| etag.clone());
        if let Some(etag) = expected {
            match self.head(path)? {
                None => return Ok(false),
                Some((n, _)) if n != size => return Ok(false),
                Some((_, e)) if e == etag => return Ok(true),
                // ETag che non è l'MD5 (cifratura lato server con KMS): si
                // rilegge.
                Some(_) => {}
            }
        }
        let (n, h) = self.read_back(path)?;
        Ok(n == size && h == sent)
    }

    fn is_empty(&self) -> Result<bool> {
        // Una pagina intera: i nomi che cominciano con `.` vengono per primi
        // nell'ordine di S3 e non devono nascondere il resto. Una pagina
        // piena di soli nomi nascosti conta come non vuota.
        let page = self.list_keys(&self.root, false, Some(LIST_PAGE))?;
        Ok(page.len() < LIST_PAGE && page.iter().all(|(n, _)| n.starts_with('.')))
    }

    fn read_back(&self, path: &str) -> Result<(u64, String)> {
        self.get_into(path, &mut std::io::sink())
    }

    fn get(&self, path: &str, out: &mut dyn Write) -> Result<u64> {
        Ok(self.get_into(path, out)?.0)
    }

    fn list(&self, dir: &str) -> Result<Vec<(String, u64)>> {
        let prefix = if dir.is_empty() {
            self.root.clone()
        } else {
            format!("{}/", self.key(dir)?)
        };
        self.list_keys(&prefix, true, None)
    }

    fn delete(&self, path: &str) -> Result<()> {
        let key = self.key(path)?;
        let a = actions::DeleteObject::new(&self.bucket, Some(&self.creds), &key);
        let url = a.sign(SIGN_FOR);
        self.send(&|| self.client.delete(url.clone()), true)?;
        self.written
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(path);
        Ok(())
    }
}

/// Calcola BLAKE3 di ciò che passa.
struct Hashing<'a> {
    inner: &'a mut dyn Read,
    h: blake3::Hasher,
}

impl Read for Hashing<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.h.update(&buf[..n]);
        Ok(n)
    }
}

/// Destinazione S3 di prova da `PHOTOBACKUP_S3_ENDPOINT`,
/// `PHOTOBACKUP_S3_KEY`, `PHOTOBACKUP_S3_SECRET` (MinIO nella CI Linux), in
/// una cartella nuova del bucket `photoapp-test`; `None` se non configurata.
#[cfg(test)]
pub(crate) fn test_remote(prefix: &str) -> Option<S3Remote> {
    let endpoint = std::env::var("PHOTOBACKUP_S3_ENDPOINT").ok()?;
    let cfg = S3Config {
        allow_http: endpoint.starts_with("http://"),
        endpoint,
        region: "us-east-1".into(),
        bucket: "photoapp-test".into(),
        prefix: format!("{prefix}-{}", chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)),
        path_style: true,
        access_key: std::env::var("PHOTOBACKUP_S3_KEY").ok()?,
    };
    let secret = SecretString::from(std::env::var("PHOTOBACKUP_S3_SECRET").ok()?);
    let r = S3Remote::new(&cfg, &secret).expect("configurazione S3 di prova");
    // Il bucket può esserci già.
    let url = actions::CreateBucket::new(&r.bucket, &r.creds).sign(SIGN_FOR);
    let _ = r.client.put(url).send();
    Some(r)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn s3_objects_roundtrip_on_a_real_server() {
        let Some(r) = test_remote("oggetti") else {
            eprintln!("S3 di prova non configurato: test saltato");
            return;
        };
        r.probe().unwrap();
        assert!(r.is_empty().unwrap());
        assert_eq!(r.stat("a/b").unwrap(), None);
        let (n, h) = r.put("a/b", &mut &b"ciao"[..]).unwrap();
        assert_eq!((n, h.as_str()), (4, blake3::hash(b"ciao").to_hex().as_str()));
        assert!(r.verify("a/b", 4, &h).unwrap());
        assert!(!r.verify("a/b", 4, blake3::hash(b"altro").to_hex().as_ref()).unwrap());
        assert_eq!(r.stat("a/b").unwrap(), Some(4));
        assert!(!r.is_empty().unwrap());
        // Grande: a parti, verificato con l'ETag delle parti.
        let big: Vec<u8> = (0..PART + 12_345).map(|i| (i % 251) as u8).collect();
        let (n, h) = r.put("a/grande", &mut &big[..]).unwrap();
        assert_eq!(n, big.len() as u64);
        assert!(r.verify("a/grande", n, &h).unwrap());
        let mut back = Vec::new();
        r.get("a/grande", &mut back).unwrap();
        assert!(back == big);
        // Esattamente una parte: niente parte vuota in fondo.
        let one = vec![3u8; PART];
        let (n, h) = r.put("a/una", &mut &one[..]).unwrap();
        assert!(r.verify("a/una", n, &h).unwrap());
        let mut names = r.list("a").unwrap();
        names.sort();
        assert_eq!(
            names,
            vec![("b".into(), 4), ("grande".into(), big.len() as u64), ("una".into(), PART as u64)]
        );
        assert!(r.list("vuota").unwrap().is_empty());
        for n in ["a/b", "a/grande", "a/una", "a/non-c-e"] {
            r.delete(n).unwrap();
        }
        assert!(r.is_empty().unwrap());
    }

    #[test]
    fn s3_hidden_files_do_not_hide_other_objects() {
        let Some(r) = test_remote("nascosti") else {
            return;
        };
        r.put(".DS_Store", &mut &b"x"[..]).unwrap();
        assert!(r.is_empty().unwrap());
        r.put("foto.jpg", &mut &b"y"[..]).unwrap();
        assert!(!r.is_empty().unwrap());
    }

    #[test]
    fn s3_bucket_protection_does_not_fail() {
        let Some(r) = test_remote("protezione") else {
            return;
        };
        // Il server di prova può non dirlo: basta che la domanda non rompa nulla.
        let _ = r.protection();
        r.probe().unwrap();
    }

    #[test]
    fn s3_wrong_secret_is_an_error_not_unreachable() {
        let Some(good) = test_remote("credenziali") else {
            return;
        };
        let cfg = S3Config {
            endpoint: std::env::var("PHOTOBACKUP_S3_ENDPOINT").unwrap(),
            region: "us-east-1".into(),
            bucket: "photoapp-test".into(),
            prefix: good.root.trim_end_matches('/').to_string(),
            path_style: true,
            access_key: std::env::var("PHOTOBACKUP_S3_KEY").unwrap(),
            allow_http: true,
        };
        let bad = S3Remote::new(&cfg, &SecretString::from("sbagliato".to_string())).unwrap();
        let e = bad.probe().unwrap_err();
        assert!(e.downcast_ref::<crate::engine::BackupError>().is_none(), "{e:#}");
        assert!(!format!("{e:#}").contains("sbagliato"));
    }

    #[test]
    fn errors_never_carry_signatures_or_credentials() {
        let s = scrub("error sending request for url (https://b.s3.amazonaws.com/k?X-Amz-Signature=abc&X-Amz-Credential=AKIA)");
        assert!(!s.contains("Signature") && !s.contains("AKIA"), "{s}");
        assert_eq!(error_code("<Error><Code>AccessDenied</Code><Message>x</Message></Error>"), "AccessDenied");
        assert_eq!(error_code("niente"), "");
        let e = S3Error { status: Some(403), code: "AccessDenied".into(), transient: false };
        assert_eq!(e.to_string(), "S3 403 AccessDenied");
    }

    fn cfg() -> S3Config {
        S3Config {
            endpoint: "https://s3.example.com".into(),
            region: "eu-central-1".into(),
            bucket: "foto".into(),
            prefix: "/PhotoApp/Libreria/".into(),
            path_style: true,
            access_key: "AKIAEXAMPLE".into(),
            allow_http: false,
        }
    }

    #[test]
    fn bucket_protection_is_read_from_the_answers() {
        let on = "<VersioningConfiguration><Status>Enabled</Status></VersioningConfiguration>";
        let off = "<VersioningConfiguration/>";
        let lock = "<ObjectLockConfiguration><ObjectLockEnabled>Enabled</ObjectLockEnabled></ObjectLockConfiguration>";
        assert_eq!(protected_from(Some(on), None), Some(true));
        assert_eq!(protected_from(Some(off), Some(lock)), Some(true));
        assert_eq!(protected_from(Some(off), Some("")), Some(false));
        let suspended = "<VersioningConfiguration><Status>Suspended</Status></VersioningConfiguration>";
        assert_eq!(protected_from(Some(suspended), Some("")), Some(false));
        // Object Lock non letto: non si sa.
        assert_eq!(protected_from(Some(suspended), None), None);
        assert_eq!(protected_from(None, None), None);
    }

    #[test]
    fn configuration_is_checked() {
        let secret = SecretString::from("segreto".to_string());
        let r = S3Remote::new(&cfg(), &secret).unwrap();
        assert_eq!(r.key("blobs/ab/x").unwrap(), "PhotoApp/Libreria/blobs/ab/x");
        assert!(r.key("../x").is_err());
        assert!(!format!("{r:?}").contains("segreto"));
        let mut c = cfg();
        c.endpoint = "http://s3.example.com".into();
        assert!(S3Remote::new(&c, &secret).is_err(), "http solo se scelto");
        c.allow_http = true;
        assert!(S3Remote::new(&c, &secret).is_ok());
        let mut c = cfg();
        c.endpoint = "https://u:p@s3.example.com".into();
        assert!(S3Remote::new(&c, &secret).is_err());
        let mut c = cfg();
        c.prefix = "a/../b".into();
        assert!(S3Remote::new(&c, &secret).is_err());
    }
}
