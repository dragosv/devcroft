//! Bounded HTTPS fetcher with connect/stall/total timeouts, max download size,
//! HTTPS-only redirect enforcement, and streaming SHA-256 or SHA-512
//! verification.

use std::future::Future;
use std::io::Write;
use std::path::Path;
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant};

use http::{Method, Request, StatusCode, Uri};
use http_body_util::{BodyExt, Empty};
use hyper::body::Bytes;
use hyper_util::rt::TokioIo;
use rustls::RootCertStore;
use rustls_pki_types::ServerName;
use sha2::{Digest, Sha256, Sha512};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;

use super::AgentPackageError;

/// Safety limits applied to every HTTPS artifact download.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FetchLimits {
    pub connect_timeout: Duration,
    pub stall_timeout: Duration,
    pub total_timeout: Duration,
    pub max_bytes: u64,
    pub max_redirects: usize,
}

impl Default for FetchLimits {
    fn default() -> Self {
        Self {
            connect_timeout: Duration::from_secs(15),
            stall_timeout: Duration::from_secs(30),
            total_timeout: Duration::from_secs(300),
            max_bytes: 512 * 1024 * 1024,
            max_redirects: 5,
        }
    }
}

/// The digest a download must match.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExpectedDigest {
    /// Lowercase or uppercase hex SHA-256 (a recipe artifact's `sha256`).
    Sha256Hex(String),
    /// Raw SHA-512 (an npm lockfile `integrity` of `sha512-<base64>`).
    Sha512([u8; 64]),
}

enum Hasher {
    Sha256(Sha256),
    Sha512(Sha512),
}

impl Hasher {
    fn for_expected(expected: &ExpectedDigest) -> Self {
        match expected {
            ExpectedDigest::Sha256Hex(_) => Self::Sha256(Sha256::new()),
            ExpectedDigest::Sha512(_) => Self::Sha512(Sha512::new()),
        }
    }

    fn update(&mut self, chunk: &[u8]) {
        match self {
            Self::Sha256(h) => h.update(chunk),
            Self::Sha512(h) => h.update(chunk),
        }
    }

    /// `Ok` when the bytes match `expected`, else the mismatch message.
    fn check(self, expected: &ExpectedDigest, url: &str) -> Result<(), AgentPackageError> {
        let hex = |bytes: &[u8]| bytes.iter().map(|b| format!("{b:02x}")).collect::<String>();
        match (self, expected) {
            (Self::Sha256(h), ExpectedDigest::Sha256Hex(want)) => {
                let got = hex(&h.finalize());
                if got == want.to_ascii_lowercase() {
                    return Ok(());
                }
                Err(AgentPackageError::Provider(format!(
                    "checksum mismatch for `{url}`: expected sha256:{want}, got sha256:{got}"
                )))
            }
            (Self::Sha512(h), ExpectedDigest::Sha512(want)) => {
                let got = h.finalize();
                if got.as_slice() == want.as_slice() {
                    return Ok(());
                }
                Err(AgentPackageError::Provider(format!(
                    "checksum mismatch for `{url}`: expected sha512:{}, got sha512:{}",
                    hex(want),
                    hex(&got)
                )))
            }
            _ => unreachable!("the hasher is chosen from the expected digest"),
        }
    }
}

/// Builds the standard TLS root certificate store from Mozilla roots (`webpki-roots`)
/// and host platform roots (`rustls-native-certs`).
pub fn default_root_store() -> RootCertStore {
    let mut store = RootCertStore::empty();
    store.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    let native = rustls_native_certs::load_native_certs();
    for cert in native.certs {
        let _ = store.add(cert);
    }
    store
}

/// Downloads `url` to `dest` synchronously (safe both outside and inside an
/// existing Tokio runtime), enforcing `limits`, verifying SHA-256 equals
/// `expected_sha256_hex`, and refusing any non-HTTPS URL or redirect.
pub fn download_verified(
    url: &str,
    expected_sha256_hex: &str,
    dest: &Path,
    limits: FetchLimits,
    custom_roots: Option<Arc<RootCertStore>>,
) -> Result<(), AgentPackageError> {
    download_digest(
        url,
        ExpectedDigest::Sha256Hex(expected_sha256_hex.to_string()),
        dest,
        limits,
        custom_roots,
    )
}

/// Like [`download_verified`], but for any [`ExpectedDigest`] (an npm
/// package's SHA-512 integrity).
pub fn download_digest(
    url: &str,
    expected: ExpectedDigest,
    dest: &Path,
    limits: FetchLimits,
    custom_roots: Option<Arc<RootCertStore>>,
) -> Result<(), AgentPackageError> {
    let url = url.to_string();
    let dest = dest.to_path_buf();

    let run = move || -> Result<(), AgentPackageError> {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| AgentPackageError::Provider(format!("creating HTTP runtime: {e}")))?;
        rt.block_on(download_digest_async(
            &url,
            &expected,
            &dest,
            limits,
            custom_roots,
        ))
    };

    if tokio::runtime::Handle::try_current().is_ok() {
        std::thread::spawn(run).join().map_err(|_| {
            AgentPackageError::Provider("download worker thread panicked".to_string())
        })?
    } else {
        run()
    }
}

/// Async implementation of [`download_verified`].
pub async fn download_verified_async(
    url: &str,
    expected_sha256_hex: &str,
    dest: &Path,
    limits: FetchLimits,
    custom_roots: Option<Arc<RootCertStore>>,
) -> Result<(), AgentPackageError> {
    download_digest_async(
        url,
        &ExpectedDigest::Sha256Hex(expected_sha256_hex.to_string()),
        dest,
        limits,
        custom_roots,
    )
    .await
}

async fn download_digest_async(
    url: &str,
    expected: &ExpectedDigest,
    dest: &Path,
    limits: FetchLimits,
    custom_roots: Option<Arc<RootCertStore>>,
) -> Result<(), AgentPackageError> {
    let roots = custom_roots.unwrap_or_else(|| Arc::new(default_root_store()));
    let provider = rustls::crypto::ring::default_provider();
    let mut tls_config = rustls::ClientConfig::builder_with_provider(Arc::new(provider))
        .with_safe_default_protocol_versions()
        .map_err(|e| AgentPackageError::Provider(format!("TLS config: {e}")))?
        .with_root_certificates(roots)
        .with_no_client_auth();
    tls_config.alpn_protocols = vec![b"http/1.1".to_vec()];
    let connector = TlsConnector::from(Arc::new(tls_config));

    let started = Instant::now();
    let mut current_url = url.to_string();
    let mut redirects = 0usize;

    loop {
        ensure_https_url(&current_url)?;
        let parsed = parse_https_uri(&current_url)?;
        let deadline_left = limits
            .total_timeout
            .checked_sub(started.elapsed())
            .ok_or_else(|| {
                AgentPackageError::Provider(format!(
                    "download total timeout ({}s) exceeded for `{url}`",
                    limits.total_timeout.as_secs()
                ))
            })?;

        let connect_budget = limits.connect_timeout.min(deadline_left);
        let tcp = tokio::time::timeout(connect_budget, TcpStream::connect(&parsed.connect_addr))
            .await
            .map_err(|_| {
                AgentPackageError::Provider(format!(
                    "connect timeout ({}s) connecting to `{}`",
                    limits.connect_timeout.as_secs(),
                    parsed.host
                ))
            })?
            .map_err(|e| {
                AgentPackageError::Provider(format!("connecting to `{}`: {e}", parsed.connect_addr))
            })?;

        let server_name = ServerName::try_from(parsed.host.clone()).map_err(|e| {
            AgentPackageError::Provider(format!("invalid TLS server name `{}`: {e}", parsed.host))
        })?;
        let tls_budget = limits.connect_timeout.min(
            limits
                .total_timeout
                .saturating_sub(started.elapsed())
                .max(Duration::from_millis(1)),
        );
        let tls = tokio::time::timeout(tls_budget, connector.connect(server_name, tcp))
            .await
            .map_err(|_| {
                AgentPackageError::Provider(format!(
                    "TLS handshake stall/connect timeout with `{}`",
                    parsed.host
                ))
            })?
            .map_err(|e| {
                AgentPackageError::Provider(format!("TLS handshake with `{}`: {e}", parsed.host))
            })?;

        let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(tls))
            .await
            .map_err(|e| {
                AgentPackageError::Provider(format!("HTTP handshake with `{}`: {e}", parsed.host))
            })?;
        tokio::spawn(async move {
            let _ = conn.await;
        });

        let req = Request::builder()
            .method(Method::GET)
            .uri(parsed.path_and_query.as_str())
            .header(http::header::HOST, parsed.host_header.as_str())
            .header(
                http::header::USER_AGENT,
                concat!("devcroft/", env!("CARGO_PKG_VERSION")),
            )
            .body(Empty::<Bytes>::new())
            .map_err(|e| AgentPackageError::Provider(format!("building HTTP request: {e}")))?;

        let header_budget = limits.stall_timeout.min(
            limits
                .total_timeout
                .saturating_sub(started.elapsed())
                .max(Duration::from_millis(1)),
        );
        let resp = tokio::time::timeout(header_budget, sender.send_request(req))
            .await
            .map_err(|_| {
                AgentPackageError::Provider(format!(
                    "stall timeout ({}s) waiting for response headers from `{}`",
                    limits.stall_timeout.as_secs(),
                    parsed.host
                ))
            })?
            .map_err(|e| AgentPackageError::Provider(format!("requesting `{current_url}`: {e}")))?;

        let status = resp.status();
        if matches!(
            status,
            StatusCode::MOVED_PERMANENTLY
                | StatusCode::FOUND
                | StatusCode::SEE_OTHER
                | StatusCode::TEMPORARY_REDIRECT
                | StatusCode::PERMANENT_REDIRECT
        ) {
            let loc = resp
                .headers()
                .get(http::header::LOCATION)
                .and_then(|v| v.to_str().ok())
                .ok_or_else(|| {
                    AgentPackageError::Provider(format!(
                        "redirect response ({status}) from `{current_url}` is missing Location header"
                    ))
                })?;
            redirects += 1;
            if redirects > limits.max_redirects {
                return Err(AgentPackageError::Provider(format!(
                    "redirect limit ({}) exceeded starting at `{url}`",
                    limits.max_redirects
                )));
            }
            current_url = resolve_redirect(&parsed, loc)?;
            ensure_https_url(&current_url)?;
            continue;
        }

        if status != StatusCode::OK {
            return Err(AgentPackageError::Provider(format!(
                "download `{current_url}` failed with HTTP {status}"
            )));
        }

        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| AgentPackageError::Provider(format!("{}: {e}", parent.display())))?;
        }
        let mut out_file = std::fs::File::create(dest)
            .map_err(|e| AgentPackageError::Provider(format!("{}: {e}", dest.display())))?;
        let mut hasher = Hasher::for_expected(expected);
        let mut total_bytes: u64 = 0;

        let mut body = resp.into_body();
        while let Some(frame_res) = wait_with_budget(
            body.frame(),
            limits.stall_timeout,
            started,
            limits.total_timeout,
            &current_url,
        )
        .await?
        {
            let frame = frame_res.map_err(|e| {
                AgentPackageError::Provider(format!(
                    "reading response body from `{current_url}`: {e}"
                ))
            })?;
            if let Some(chunk) = frame.data_ref() {
                total_bytes = total_bytes.checked_add(chunk.len() as u64).ok_or_else(|| {
                    AgentPackageError::Provider("download size overflow".to_string())
                })?;
                if total_bytes > limits.max_bytes {
                    return Err(AgentPackageError::Provider(format!(
                        "download exceeded maximum size limit ({} bytes) for `{current_url}`",
                        limits.max_bytes
                    )));
                }
                hasher.update(chunk);
                out_file
                    .write_all(chunk)
                    .map_err(|e| AgentPackageError::Provider(format!("{}: {e}", dest.display())))?;
            }
        }
        out_file
            .flush()
            .map_err(|e| AgentPackageError::Provider(format!("{}: {e}", dest.display())))?;

        return hasher.check(expected, url);
    }
}

async fn wait_with_budget<F, T>(
    fut: F,
    stall_timeout: Duration,
    started: Instant,
    total_timeout: Duration,
    url: &str,
) -> Result<T, AgentPackageError>
where
    F: Future<Output = T>,
{
    let remaining_total = total_timeout
        .checked_sub(started.elapsed())
        .ok_or_else(|| {
            AgentPackageError::Provider(format!(
                "download total timeout ({}s) exceeded for `{url}`",
                total_timeout.as_secs()
            ))
        })?;
    let budget = stall_timeout.min(remaining_total.max(Duration::from_millis(1)));
    let pinned: Pin<&mut F> = std::pin::pin!(fut);
    tokio::time::timeout(budget, pinned).await.map_err(|_| {
        if remaining_total <= stall_timeout {
            AgentPackageError::Provider(format!(
                "download total timeout ({}s) exceeded for `{url}`",
                total_timeout.as_secs()
            ))
        } else {
            AgentPackageError::Provider(format!(
                "stall timeout ({}s) reading `{url}`",
                stall_timeout.as_secs()
            ))
        }
    })
}

fn ensure_https_url(url: &str) -> Result<(), AgentPackageError> {
    if !url.starts_with("https://") {
        return Err(AgentPackageError::Provider(format!(
            "refused non-HTTPS redirect or artifact URL `{url}`"
        )));
    }
    Ok(())
}

struct ParsedHttpsUri {
    host: String,
    port: u16,
    connect_addr: String,
    host_header: String,
    path_and_query: String,
}

fn parse_https_uri(raw: &str) -> Result<ParsedHttpsUri, AgentPackageError> {
    let uri: Uri = raw
        .parse()
        .map_err(|e| AgentPackageError::Provider(format!("invalid URL `{raw}`: {e}")))?;
    if uri.scheme_str() != Some("https") {
        return Err(AgentPackageError::Provider(format!(
            "refused non-HTTPS URL `{raw}`"
        )));
    }
    let auth = uri
        .authority()
        .ok_or_else(|| AgentPackageError::Provider(format!("URL `{raw}` has no host")))?;
    let host = auth.host().to_string();
    let port = auth.port_u16().unwrap_or(443);
    let connect_addr = if host.contains(':') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    };
    let host_header = if port == 443 {
        host.clone()
    } else if host.contains(':') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    };
    let path_and_query = uri
        .path_and_query()
        .map(|pq| pq.as_str().to_string())
        .unwrap_or_else(|| "/".to_string());
    Ok(ParsedHttpsUri {
        host,
        port,
        connect_addr,
        host_header,
        path_and_query,
    })
}

fn resolve_redirect(base: &ParsedHttpsUri, location: &str) -> Result<String, AgentPackageError> {
    if location.contains("://") {
        return Ok(location.to_string());
    }
    if let Some(rest) = location.strip_prefix("//") {
        return Ok(format!("https://{rest}"));
    }
    let authority = if base.port == 443 {
        base.host.clone()
    } else if base.host.contains(':') {
        format!("[{}]:{}", base.host, base.port)
    } else {
        format!("{}:{}", base.host, base.port)
    };
    if location.starts_with('/') {
        Ok(format!("https://{authority}{location}"))
    } else {
        let base_path = base.path_and_query.split('?').next().unwrap_or("/");
        let dir = match base_path.rfind('/') {
            Some(idx) => &base_path[..=idx],
            None => "/",
        };
        Ok(format!("https://{authority}{dir}{location}"))
    }
}
