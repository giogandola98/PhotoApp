//! S3 and compatible destinations (AWS, Backblaze B2, Cloudflare R2, Wasabi,
//! MinIO). Always in repository format (see `layout`).
//!
//! - Signed requests (SigV4 in the URL, `rusty-s3`) with a blocking HTTP
//!   client: it must be used from a worker thread, never inside an async
//!   Tauri command.
//! - Every body sent carries `Content-MD5` (signed): the service rejects
//!   bytes that arrive different. The check after the write compares size
//!   and ETag with a `HEAD`, without downloading again; if the ETag is not
//!   the MD5 (server-side encryption with KMS) the object is read back.
//! - Above [`PART`] bytes the upload is multipart; an error aborts the
//!   upload (no abandoned parts to pay for).
//! - Errors without URLs (which contain the signature), credentials or query
//!   strings; no redirects followed.

use crate::remote::{check_rel, Remote};
use age::secrecy::{ExposeSecret, SecretString};
use anyhow::{bail, Context, Result};
use base64::Engine as _;
use md5::{Digest, Md5};
use photocore::sync::MutexExt;
use rusty_s3::{actions, Bucket, Credentials, S3Action, UrlStyle};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::io::{Read, Write};
use std::sync::Mutex;
use std::time::Duration;

/// Part size in large uploads (up to 10 000 parts: objects up to about
/// 156 GiB).
pub const PART: usize = 16 << 20;
/// Signature validity: every request is sent right away.
const SIGN_FOR: Duration = Duration::from_secs(3600);
/// Maximum wait for a response or for a read of the body.
const IO_TIMEOUT: Duration = Duration::from_secs(120);
/// Upload of one part (16 MiB): even on a slow line (about 0.25 Mbit/s).
const PUT_TIMEOUT: Duration = Duration::from_secs(600);
/// Reachability check.
const PROBE_TIMEOUT: Duration = Duration::from_secs(8);
/// Page of a listing (the S3 maximum).
const LIST_PAGE: usize = 1000;
/// Caps on text responses: a hostile or broken service must not fill the
/// memory.
const ERROR_MAX: u64 = 64 << 10;
const ANSWER_MAX: u64 = 16 << 20;

/// Text body of a response, at most `cap` bytes.
fn text_capped(r: reqwest::blocking::Response, cap: u64) -> Result<String> {
    let mut buf = Vec::new();
    r.take(cap + 1)
        .read_to_end(&mut buf)
        .map_err(|e| anyhow::anyhow!("S3: {e}"))?;
    if buf.len() as u64 > cap {
        bail!("S3: response too large");
    }
    Ok(String::from_utf8_lossy(&buf).into_owned())
}
/// Attempts for transient errors (network, 500, 503).
const TRIES: u32 = 4;
/// Maximum listing pages (1000 names each): beyond that, the destination is
/// not ours or is broken.
const MAX_LIST_PAGES: usize = 10_000;

/// Configuration of an S3 destination (in the backup state, without
/// secrets).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct S3Config {
    /// `https://s3.eu-central-1.amazonaws.com`, `https://<id>.r2.cloudflarestorage.com`…
    pub endpoint: String,
    pub region: String,
    pub bucket: String,
    /// Folder in the bucket (`PhotoApp/Library`), without leading or trailing
    /// `/`.
    #[serde(default)]
    pub prefix: String,
    /// `https://host/bucket` addresses instead of `https://bucket.host`
    /// (MinIO, some compatible services).
    #[serde(default)]
    pub path_style: bool,
    /// Access key identifier (not the secret).
    pub access_key: String,
    /// Plain-text HTTP: only for a server on the local network, chosen
    /// explicitly.
    #[serde(default)]
    pub allow_http: bool,
}

pub struct S3Remote {
    bucket: Bucket,
    creds: Credentials,
    /// Folder in the bucket with a trailing `/`, or empty.
    root: String,
    client: reqwest::blocking::Client,
    /// Objects written by this run: size, BLAKE3 sent and expected ETag, for
    /// the check without downloading again.
    written: Mutex<HashMap<String, (u64, String, String)>>,
}

impl std::fmt::Debug for S3Remote {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Never the credentials in the logs.
        f.debug_struct("S3Remote")
            .field("bucket", &self.bucket.name())
            .field("root", &self.root)
            .finish_non_exhaustive()
    }
}

/// Error of an S3 request, already scrubbed.
#[derive(Debug)]
struct S3Error {
    status: Option<u16>,
    code: String,
    /// Worth retrying (network, 500, 503, request rate limit).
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

/// Network error without the signed URL.
fn net_error(e: reqwest::Error) -> anyhow::Error {
    let e = e.without_url();
    let code = if e.is_timeout() {
        "timeout".to_string()
    } else if e.is_connect() {
        "connection failed".to_string()
    } else {
        // The reqwest text without URL: kind of error, never the query.
        scrub(&e.to_string())
    };
    S3Error {
        status: None,
        code,
        transient: true,
    }
    .into()
}

/// Removes from a text whatever looks like a signature or a credential.
pub fn scrub(s: &str) -> String {
    s.split_whitespace()
        .map(|w| {
            let lw = w.to_ascii_lowercase();
            if lw.contains("x-amz-")
                || lw.contains("signature")
                || lw.contains("credential")
                || w.contains('?')
            {
                "[…]"
            } else {
                w
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Text of the first `<tag>` element of an XML response.
fn xml_value(body: &str, tag: &str) -> Option<String> {
    let (_, rest) = body.split_once(&format!("<{tag}>"))?;
    let (v, _) = rest.split_once(&format!("</{tag}>"))?;
    Some(v.trim().to_string())
}

/// S3 error code from the XML body (`<Code>NoSuchBucket</Code>`).
fn error_code(body: &str) -> String {
    xml_value(body, "Code")
        .map(|c| {
            c.chars()
                .filter(|c| c.is_ascii_alphanumeric())
                .take(64)
                .collect()
        })
        .unwrap_or_default()
}

fn md5_b64(data: &[u8]) -> (String, [u8; 16]) {
    let d: [u8; 16] = Md5::digest(data).into();
    (base64::engine::general_purpose::STANDARD.encode(d), d)
}

fn hex(b: &[u8]) -> String {
    use std::fmt::Write;
    let mut s = String::with_capacity(b.len() * 2);
    for x in b {
        // Writing to a String cannot fail.
        let _ = write!(s, "{x:02x}");
    }
    s
}

/// Reads up to `buf.len()` bytes (fewer only at the end of `src`).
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

/// Installs the process-wide rustls crypto provider (`ring`, the one the
/// updater plugin uses too) for every TLS client: S3, updates, face model
/// downloads. Idempotent: once a provider is installed, later calls change
/// nothing.
pub fn install_crypto() {
    // `ring::default_provider` is deprecated since rustls 0.23.48 (no
    // post-quantum key exchange); it stays the provider built in (the `ring`
    // feature) until the switch to another one.
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();
}

impl S3Remote {
    pub fn new(cfg: &S3Config, secret: &SecretString) -> Result<Self> {
        // The app installs it at startup; here also for the tests and the
        // command-line tool.
        install_crypto();
        let endpoint: url::Url = cfg.endpoint.trim().parse().context("invalid S3 address")?;
        match endpoint.scheme() {
            "https" => {}
            "http" if cfg.allow_http => {
                log::warn!("backup to S3 without transport encryption (http)");
            }
            _ => bail!(photocore::tr!(BackupS3NeedsHttps)),
        }
        if !endpoint.username().is_empty()
            || endpoint.password().is_some()
            || endpoint.query().is_some()
        {
            bail!("the S3 address must not contain credentials or parameters");
        }
        let style = if cfg.path_style {
            UrlStyle::Path
        } else {
            UrlStyle::VirtualHost
        };
        let bucket = Bucket::new(
            endpoint,
            style,
            cfg.bucket.trim().to_string(),
            cfg.region.trim().to_string(),
        )
        .map_err(|e| anyhow::anyhow!("invalid S3 bucket: {e}"))?;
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
            // In the blocking client the limit applies to the wait for the
            // response and to each single read of the body, not to the total:
            // a large video still downloads, a stalled connection is closed.
            // Part uploads have a wider limit (see `PUT_TIMEOUT`).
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

    /// Runs a request, retrying transient errors. `build` prepares the
    /// request at every attempt.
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
            log::info!("S3: attempt {} failed: {err}", attempt + 1);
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

    /// Multipart upload. Returns the expected ETag (MD5 of the parts' MD5s,
    /// `-<number of parts>`).
    fn put_multipart(
        &self,
        key: &str,
        first: Vec<u8>,
        src: &mut dyn Read,
    ) -> Result<(u64, String)> {
        let create = actions::CreateMultipartUpload::new(&self.bucket, Some(&self.creds), key);
        let url = create.sign(SIGN_FOR);
        let r = self
            .send(&|| self.client.post(url.clone()), false)?
            .context("S3")?;
        let text = text_capped(r, ANSWER_MAX)?;
        // Parsed by hand: some compatible services answer without the XML
        // namespace that the `rusty-s3` parser requires.
        let id = xml_value(&text, "UploadId")
            .filter(|v| !v.is_empty())
            .context("S3: invalid response when starting the upload")?;
        let res = self.upload_parts(key, &id, first, src);
        if res.is_err() {
            let abort =
                actions::AbortMultipartUpload::new(&self.bucket, Some(&self.creds), key, &id);
            let url = abort.sign(SIGN_FOR);
            if let Err(e) = self.send(&|| self.client.delete(url.clone()), true) {
                log::warn!("S3: multipart upload not aborted: {e:#}");
            }
        }
        res
    }

    fn upload_parts(
        &self,
        key: &str,
        id: &str,
        first: Vec<u8>,
        src: &mut dyn Read,
    ) -> Result<(u64, String)> {
        let mut etags: Vec<String> = Vec::new();
        let mut digests: Vec<u8> = Vec::new();
        let mut total = 0u64;
        let mut buf = first;
        loop {
            if buf.is_empty() {
                break;
            }
            let number = u16::try_from(etags.len() + 1)
                .ok()
                .filter(|&n| n <= 10_000)
                .context("file too large for S3")?;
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
                .context("S3: part without ETag")?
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
        // An error can arrive with status 200 in the response body.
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
            .context("S3: object without size")?;
        let etag = r
            .headers()
            .get("etag")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .trim_matches('"')
            .to_string();
        Ok(Some((size, etag)))
    }

    /// Names and sizes under `prefix` (with `delimiter`, only that level).
    fn list_keys(
        &self,
        prefix: &str,
        delimiter: bool,
        max: Option<usize>,
    ) -> Result<Vec<(String, u64)>> {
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
                .map_err(|_| anyhow::anyhow!("S3: invalid listing"))?;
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
        bail!("S3: listing too long")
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

/// Is the bucket protected against deletes (versioning or Object Lock)?
/// From the responses to `?versioning` and `?object-lock`: `None` if the
/// service does not say (permission denied, feature not supported).
fn protected_from(versioning: Option<&str>, lock: Option<&str>) -> Option<bool> {
    let enabled = |t: Option<&str>, tag| {
        t.and_then(|t| xml_value(t, tag))
            .is_some_and(|v| v == "Enabled")
    };
    if enabled(versioning, "Status") || enabled(lock, "ObjectLockEnabled") {
        return Some(true);
    }
    // Versioning never enabled or suspended, and no Object Lock: both
    // responses are there, without "Enabled". If one is missing, unknown.
    versioning.and(lock).map(|_| false)
}

impl S3Remote {
    /// Bucket protection against deletes: with versioning or Object Lock a
    /// deletion made with only the backup's keys can be recovered. It is not
    /// a guarantee: whoever has permissions on versions deletes anyway, and
    /// Object Lock without default retention does not protect (to be
    /// checked, see the plan).
    pub fn protection(&self) -> Option<bool> {
        let get = |q: &'static str| -> Option<String> {
            let mut a = actions::GetObject::new(&self.bucket, Some(&self.creds), "");
            a.query_mut().insert(q, "");
            let url = a.sign(SIGN_FOR);
            // Without Object Lock configured the response is 404.
            match self.send(&|| self.client.get(url.clone()), true) {
                Ok(Some(r)) => text_capped(r, ERROR_MAX).ok(),
                Ok(None) => Some(String::new()),
                Err(e) => {
                    log::info!("S3: bucket protection not read ({q}): {e}");
                    None
                }
            }
        };
        protected_from(get("versioning").as_deref(), get("object-lock").as_deref())
    }
}

impl Remote for S3Remote {
    fn probe(&self) -> Result<()> {
        // A single request, without retries: the check must answer within a
        // few seconds (see the app's PROBE_TIMEOUT).
        let mut a = actions::ListObjectsV2::new(&self.bucket, Some(&self.creds));
        a.with_prefix(self.root.clone());
        a.with_delimiter("/");
        a.with_max_keys(1);
        let url = a.sign(SIGN_FOR);
        let res = self.send_tries(
            &|| self.client.get(url.clone()).timeout(PROBE_TIMEOUT),
            false,
            1,
        );
        match res {
            Ok(_) => Ok(()),
            Err(e)
                if e.downcast_ref::<S3Error>()
                    .is_some_and(|s| s.status.is_none()) =>
            {
                log::info!("S3 not reachable: {e}");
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
            .lock_ok()
            .insert(path.to_string(), (n, sent.clone(), etag));
        Ok((n, sent))
    }

    fn verify(&self, path: &str, size: u64, sent: &str) -> Result<bool> {
        let expected = self
            .written
            .lock_ok()
            .get(path)
            .filter(|(n, h, _)| *n == size && h == sent)
            .map(|(_, _, etag)| etag.clone());
        if let Some(etag) = expected {
            match self.head(path)? {
                None => return Ok(false),
                Some((n, _)) if n != size => return Ok(false),
                Some((_, e)) if e == etag => return Ok(true),
                // ETag that is not the MD5 (server-side encryption with KMS):
                // read it back.
                Some(_) => {}
            }
        }
        let (n, h) = self.read_back(path)?;
        Ok(n == size && h == sent)
    }

    fn is_empty(&self) -> Result<bool> {
        // A full page: names starting with `.` come first in S3 order and
        // must not hide the rest. A page full of hidden names only counts as
        // not empty.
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
        self.written.lock_ok().remove(path);
        Ok(())
    }
}

/// Computes the BLAKE3 of what goes through.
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

/// Test S3 destination from `PHOTOBACKUP_S3_ENDPOINT`, `PHOTOBACKUP_S3_KEY`,
/// `PHOTOBACKUP_S3_SECRET` (MinIO in the Linux CI), in a new folder of the
/// `photoapp-test` bucket; `None` if not configured.
#[cfg(test)]
pub(crate) fn test_remote(prefix: &str) -> Option<S3Remote> {
    let endpoint = std::env::var("PHOTOBACKUP_S3_ENDPOINT").ok()?;
    let cfg = S3Config {
        allow_http: endpoint.starts_with("http://"),
        endpoint,
        region: "us-east-1".into(),
        bucket: "photoapp-test".into(),
        prefix: format!(
            "{prefix}-{}",
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ),
        path_style: true,
        access_key: std::env::var("PHOTOBACKUP_S3_KEY").ok()?,
    };
    let secret = SecretString::from(std::env::var("PHOTOBACKUP_S3_SECRET").ok()?);
    let r = S3Remote::new(&cfg, &secret).expect("test S3 configuration");
    // The bucket may already exist.
    let url = actions::CreateBucket::new(&r.bucket, &r.creds).sign(SIGN_FOR);
    let _ = r.client.put(url).send();
    Some(r)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn s3_objects_roundtrip_on_a_real_server() {
        let Some(r) = test_remote("objects") else {
            eprintln!("test S3 not configured: test skipped");
            return;
        };
        r.probe().unwrap();
        assert!(r.is_empty().unwrap());
        assert_eq!(r.stat("a/b").unwrap(), None);
        let (n, h) = r.put("a/b", &mut &b"data"[..]).unwrap();
        assert_eq!(
            (n, h.as_str()),
            (4, blake3::hash(b"data").to_hex().as_str())
        );
        assert!(r.verify("a/b", 4, &h).unwrap());
        assert!(!r
            .verify("a/b", 4, blake3::hash(b"other").to_hex().as_ref())
            .unwrap());
        assert_eq!(r.stat("a/b").unwrap(), Some(4));
        assert!(!r.is_empty().unwrap());
        // Large: multipart, verified with the parts' ETag.
        let big: Vec<u8> = (0..PART + 12_345).map(|i| (i % 251) as u8).collect();
        let (n, h) = r.put("a/big", &mut &big[..]).unwrap();
        assert_eq!(n, big.len() as u64);
        assert!(r.verify("a/big", n, &h).unwrap());
        let mut back = Vec::new();
        r.get("a/big", &mut back).unwrap();
        assert!(back == big);
        // Exactly one part: no empty part at the end.
        let one = vec![3u8; PART];
        let (n, h) = r.put("a/one", &mut &one[..]).unwrap();
        assert!(r.verify("a/one", n, &h).unwrap());
        let mut names = r.list("a").unwrap();
        names.sort();
        assert_eq!(
            names,
            vec![
                ("b".into(), 4),
                ("big".into(), big.len() as u64),
                ("one".into(), PART as u64)
            ]
        );
        assert!(r.list("empty").unwrap().is_empty());
        for n in ["a/b", "a/big", "a/one", "a/missing"] {
            r.delete(n).unwrap();
        }
        assert!(r.is_empty().unwrap());
    }

    #[test]
    fn s3_hidden_files_do_not_hide_other_objects() {
        let Some(r) = test_remote("hidden") else {
            return;
        };
        r.put(".DS_Store", &mut &b"x"[..]).unwrap();
        assert!(r.is_empty().unwrap());
        r.put("photo.jpg", &mut &b"y"[..]).unwrap();
        assert!(!r.is_empty().unwrap());
    }

    #[test]
    fn s3_bucket_protection_does_not_fail() {
        let Some(r) = test_remote("protection") else {
            return;
        };
        // The test server may not say: it is enough that asking breaks nothing.
        let _ = r.protection();
        r.probe().unwrap();
    }

    #[test]
    fn s3_wrong_secret_is_an_error_not_unreachable() {
        let Some(good) = test_remote("credentials") else {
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
        let bad = S3Remote::new(&cfg, &SecretString::from("wrongsecret".to_string())).unwrap();
        let e = bad.probe().unwrap_err();
        assert!(
            e.downcast_ref::<crate::engine::BackupError>().is_none(),
            "{e:#}"
        );
        assert!(!format!("{e:#}").contains("wrongsecret"));
    }

    #[test]
    fn errors_never_carry_signatures_or_credentials() {
        let s = scrub("error sending request for url (https://b.s3.amazonaws.com/k?X-Amz-Signature=abc&X-Amz-Credential=AKIA)");
        assert!(!s.contains("Signature") && !s.contains("AKIA"), "{s}");
        assert_eq!(
            error_code("<Error><Code>AccessDenied</Code><Message>x</Message></Error>"),
            "AccessDenied"
        );
        assert_eq!(error_code("nothing"), "");
        let e = S3Error {
            status: Some(403),
            code: "AccessDenied".into(),
            transient: false,
        };
        assert_eq!(e.to_string(), "S3 403 AccessDenied");
    }

    fn cfg() -> S3Config {
        S3Config {
            endpoint: "https://s3.example.com".into(),
            region: "eu-central-1".into(),
            bucket: "photos".into(),
            prefix: "/PhotoApp/Library/".into(),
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
        let suspended =
            "<VersioningConfiguration><Status>Suspended</Status></VersioningConfiguration>";
        assert_eq!(protected_from(Some(suspended), Some("")), Some(false));
        // Object Lock not read: unknown.
        assert_eq!(protected_from(Some(suspended), None), None);
        assert_eq!(protected_from(None, None), None);
    }

    #[test]
    fn configuration_is_checked() {
        let secret = SecretString::from("topsecret123".to_string());
        let r = S3Remote::new(&cfg(), &secret).unwrap();
        assert_eq!(r.key("blobs/ab/x").unwrap(), "PhotoApp/Library/blobs/ab/x");
        assert!(r.key("../x").is_err());
        assert!(!format!("{r:?}").contains("topsecret123"));
        let mut c = cfg();
        c.endpoint = "http://s3.example.com".into();
        assert!(S3Remote::new(&c, &secret).is_err(), "http only if chosen");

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
