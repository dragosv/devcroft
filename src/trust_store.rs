//! The CA bundle a provider's environment names, rebuilt into a
//! certificates-only bundle devcroft owns (`remove-manifest-filesystem` D12,
//! `add-agent-workload` 6.3).
//!
//! **Measured, not anticipated:** flox sets `SSL_CERT_FILE=/usr/lib/ssl/
//! cert.pem` on this host, a symlink to `/etc/ssl/certs/ca-certificates.crt`.
//! `/etc` is not in the view, so the file is `ENOENT` inside, and every
//! closure tool that trusts OpenSSL's store (nixpkgs' node, curl, git,
//! python) fails TLS: npm reported `UNABLE_TO_GET_ISSUER_CERT_LOCALLY`
//! against `registry.npmjs.org`. A nix provider names a bundle in the store,
//! which is already granted; flox and devbox fall back to the host's, which
//! is how the host's own added CAs (a corporate proxy's, OrbStack's) keep
//! working, so substituting a closure bundle would trade one failure for
//! another.
//!
//! Because the provider's environment can name a host path, devcroft never
//! grants that file itself: it reads the file whole up to the read limit,
//! parses its PEM blocks, decodes its `CERTIFICATE` blocks as X.509
//! certificates, writes only those decoded certificates into a read-only
//! bundle inside the sandbox's own directory, grants that bundle read-only
//! with origin `trust-store`, and rewrites the variable to name it. Files
//! over the limit, under `HOME`, holding private keys, or holding no valid
//! certificate are refused with a warning and never truncated.

use std::collections::BTreeMap;
use std::io::Read;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

/// The variables a CA bundle is named by: OpenSSL's, nix's, and the ones
/// curl, git, Python's requests and Node read instead of or beside it.
const BUNDLE_VARS: [&str; 6] = [
    "SSL_CERT_FILE",
    "NIX_SSL_CERT_FILE",
    "CURL_CA_BUNDLE",
    "GIT_SSL_CAINFO",
    "REQUESTS_CA_BUNDLE",
    "NODE_EXTRA_CA_CERTS",
];

/// Where distributions keep the system bundle, for an environment that names
/// none: Debian/Ubuntu/Arch, Fedora/RHEL, openSUSE, then Alpine and macOS.
const SYSTEM_BUNDLES: [&str; 4] = [
    "/etc/ssl/certs/ca-certificates.crt",
    "/etc/pki/tls/certs/ca-bundle.crt",
    "/etc/ssl/ca-bundle.pem",
    "/etc/ssl/cert.pem",
];

/// Read at most this much of a candidate: Mozilla's bundle is ~220 KiB.
const MAX_BUNDLE: u64 = 4 * 1024 * 1024;

#[derive(Debug, Default, PartialEq, Eq)]
pub struct TrustStore {
    /// Canonical paths of rebuilt certificate bundles to grant read-only, each once.
    pub grants: Vec<String>,
    /// Variables to set: each to the rebuilt bundle (or canonical store path
    /// when a symlink pointed inside existing grants).
    pub rewrites: Vec<(String, String)>,
    /// One line each for a bundle named but not granted, and why: `up`
    /// prints them (degraded capabilities are surfaced, never silent).
    pub refused: Vec<String>,
}

impl TrustStore {
    /// Apply [`TrustStore::rewrites`] to `env`.
    pub fn rewrite(&self, env: &mut BTreeMap<String, String>) {
        for (key, value) in &self.rewrites {
            env.insert(key.clone(), value.clone());
        }
    }
}

/// Candidate file bytes read whole up to [`MAX_BUNDLE`].
enum ReadOutcome {
    Bytes(Vec<u8>),
    TooLarge,
}

fn read_candidate(path: &Path) -> Option<(String, ReadOutcome)> {
    let canonical = std::fs::canonicalize(path).ok()?;
    let file = std::fs::File::open(&canonical).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() {
        return None;
    }
    if meta.len() > MAX_BUNDLE {
        return Some((
            canonical.to_string_lossy().into_owned(),
            ReadOutcome::TooLarge,
        ));
    }
    let mut bytes = Vec::with_capacity(meta.len().min(MAX_BUNDLE) as usize);
    file.take(MAX_BUNDLE + 1).read_to_end(&mut bytes).ok()?;
    let outcome = if bytes.len() as u64 > MAX_BUNDLE {
        ReadOutcome::TooLarge
    } else {
        ReadOutcome::Bytes(bytes)
    };
    Some((canonical.to_string_lossy().into_owned(), outcome))
}

/// Write rebuilt certificate PEM into a file devcroft owns inside `bundle_dir`,
/// mode `0o444`, returning its canonical path.
fn write_rebuilt_bundle(
    bundle_dir: &Path,
    source_canonical: &str,
    rebuilt_pem: &str,
) -> Result<String, std::io::Error> {
    std::fs::create_dir_all(bundle_dir)?;
    let hash = fnv1a_64(source_canonical.as_bytes());
    let dest = bundle_dir.join(format!("ca-bundle-{hash:016x}.pem"));
    let tmp = bundle_dir.join(format!(".ca-bundle-{hash:016x}.tmp"));
    let _ = std::fs::remove_file(&tmp);
    std::fs::write(&tmp, rebuilt_pem.as_bytes())?;
    std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o444))?;
    let _ = std::fs::remove_file(&dest);
    std::fs::rename(&tmp, &dest)?;
    let canon = std::fs::canonicalize(&dest)?;
    Ok(canon.to_string_lossy().into_owned())
}

fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf29ce484222325;
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

/// What `env` (a provider's resolved environment) needs granted for the CA
/// bundles it names, given the grants the sandbox already has and `bundle_dir`,
/// the devcroft-owned directory where rebuilt bundles are written read-only.
pub fn resolve(
    env: &BTreeMap<String, String>,
    granted: &[String],
    bundle_dir: &Path,
) -> TrustStore {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    resolve_with(
        env,
        granted,
        home.as_deref(),
        &SYSTEM_BUNDLES,
        &read_candidate,
        &|source, pem_text| write_rebuilt_bundle(bundle_dir, source, pem_text),
    )
}

/// [`resolve`] with the filesystem injected.
fn resolve_with(
    env: &BTreeMap<String, String>,
    granted: &[String],
    home: Option<&Path>,
    system: &[&str],
    read: &dyn Fn(&Path) -> Option<(String, ReadOutcome)>,
    write: &dyn Fn(&str, &str) -> Result<String, std::io::Error>,
) -> TrustStore {
    let mut out = TrustStore::default();
    let named = BUNDLE_VARS
        .iter()
        .any(|var| env.get(*var).is_some_and(|v| v.starts_with('/')));
    if !named {
        let found = system.iter().find_map(|p| read(Path::new(p)).map(|_| *p));
        if let Some(found) = found {
            let mut as_named = env.clone();
            as_named.insert("SSL_CERT_FILE".to_owned(), found.to_owned());
            return resolve_with(&as_named, granted, home, &[], read, write);
        }
    }

    let mut written_by_source: BTreeMap<String, String> = BTreeMap::new();
    for var in BUNDLE_VARS {
        let Some(value) = env.get(var).filter(|v| v.starts_with('/')) else {
            continue;
        };
        let Some((canonical, outcome)) = read(Path::new(value)) else {
            continue;
        };
        if within_any(&canonical, granted) {
            if canonical != *value {
                out.rewrites.push((var.to_owned(), canonical));
            }
            continue;
        }
        let refusal = match outcome {
            ReadOutcome::TooLarge => Some("it exceeds the 4 MiB read limit".to_owned()),
            ReadOutcome::Bytes(ref bytes) => {
                if home.is_some_and(|h| Path::new(&canonical).starts_with(h)) {
                    Some(
                        "it is in the home directory, where no system trust store lives".to_owned(),
                    )
                } else {
                    match extract_x509_certificates(bytes) {
                        Ok(rebuilt_pem) => {
                            let dest = if let Some(existing) = written_by_source.get(&canonical) {
                                Ok(existing.clone())
                            } else {
                                write(&canonical, &rebuilt_pem).inspect(|dest| {
                                    written_by_source.insert(canonical.clone(), dest.clone());
                                })
                            };
                            match dest {
                                Ok(bundle_path) => {
                                    if !out.grants.contains(&bundle_path) {
                                        out.grants.push(bundle_path.clone());
                                    }
                                    out.rewrites.push((var.to_owned(), bundle_path));
                                    None
                                }
                                Err(e) => Some(format!("writing sandbox CA bundle failed: {e}")),
                            }
                        }
                        Err(reason) => Some(reason.to_owned()),
                    }
                }
            }
        };
        if let Some(why) = refusal {
            out.refused.push(format!(
                "{var} names {value}, which is not granted: {why} (fallback: TLS inside the \
                 sandbox trusts what the tool bundles, if anything; provide a valid CA bundle \
                 inside the environment if needed)"
            ));
        }
    }
    out
}

/// Parses `bytes` as PEM, refuses any private key or unparseable input, and
/// serializes only PEM `CERTIFICATE` blocks whose DER decodes as an X.509
/// certificate.
fn extract_x509_certificates(bytes: &[u8]) -> Result<String, &'static str> {
    if bytes
        .windows(b"PRIVATE KEY".len())
        .any(|w| w == b"PRIVATE KEY")
    {
        return Err("it holds a private key");
    }
    let blocks = pem::parse_many(bytes).map_err(|_| "it cannot be parsed as PEM")?;
    let mut out = String::new();
    let mut count = 0usize;
    for block in blocks {
        if block.tag().contains("PRIVATE KEY") {
            return Err("it holds a private key");
        }
        if block.tag() == "CERTIFICATE"
            && let Ok((rem, _)) = x509_parser::parse_x509_certificate(block.contents())
            && rem.is_empty()
        {
            out.push_str(&pem::encode(&block));
            count += 1;
        }
    }
    if count == 0 {
        return Err("it holds no PEM certificate");
    }
    Ok(out)
}

fn within_any(path: &str, granted: &[String]) -> bool {
    granted
        .iter()
        .any(|g| g.starts_with('/') && crate::paths::is_within(path, g))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    fn test_cert_der() -> Vec<u8> {
        let key = rcgen::KeyPair::generate().unwrap();
        let params = rcgen::CertificateParams::new(vec!["ca.example".to_owned()]).unwrap();
        let cert = params.self_signed(&key).unwrap();
        cert.der().to_vec()
    }

    fn test_bundle_pem() -> String {
        let block = pem::Pem::new("CERTIFICATE", test_cert_der());
        pem::encode(&block)
    }

    #[test]
    fn host_bundle_is_rebuilt_with_certificates_only_and_host_file_is_never_granted() {
        let cert_pem = test_bundle_pem();
        let noisy_pem = format!(
            "# comment SECRET_TOKEN_SHOULD_NOT_SURVIVE\n{cert_pem}\n\
             -----BEGIN BOGUS BLOCK-----\nAAAA\n-----END BOGUS BLOCK-----\n\
             -----BEGIN CERTIFICATE-----\nAAECAw==\n-----END CERTIFICATE-----\n"
        );
        let written: RefCell<BTreeMap<String, String>> = RefCell::new(BTreeMap::new());
        let env = BTreeMap::from([
            (
                "SSL_CERT_FILE".to_owned(),
                "/usr/lib/ssl/cert.pem".to_owned(),
            ),
            (
                "CURL_CA_BUNDLE".to_owned(),
                "/etc/ssl/certs/ca-certificates.crt".to_owned(),
            ),
        ]);
        let t = resolve_with(
            &env,
            &["/nix/store".to_owned(), "/usr/lib".to_owned()],
            Some(Path::new("/home/u")),
            &SYSTEM_BUNDLES,
            &|p| match p.to_str()? {
                "/usr/lib/ssl/cert.pem" | "/etc/ssl/certs/ca-certificates.crt" => Some((
                    "/etc/ssl/certs/ca-certificates.crt".to_owned(),
                    ReadOutcome::Bytes(noisy_pem.as_bytes().to_vec()),
                )),
                _ => None,
            },
            &|src, text| {
                let dest = "/sbx/.devcroft/p/ca-bundle.pem".to_owned();
                written.borrow_mut().insert(dest.clone(), text.to_owned());
                let _ = src;
                Ok(dest)
            },
        );
        assert!(t.refused.is_empty(), "{:?}", t.refused);
        assert_eq!(t.grants, ["/sbx/.devcroft/p/ca-bundle.pem"]);
        assert!(
            !t.grants
                .contains(&"/etc/ssl/certs/ca-certificates.crt".to_owned())
        );
        assert_eq!(
            t.rewrites,
            [
                (
                    "SSL_CERT_FILE".to_owned(),
                    "/sbx/.devcroft/p/ca-bundle.pem".to_owned()
                ),
                (
                    "CURL_CA_BUNDLE".to_owned(),
                    "/sbx/.devcroft/p/ca-bundle.pem".to_owned()
                ),
            ]
        );
        let content = written
            .borrow()
            .get("/sbx/.devcroft/p/ca-bundle.pem")
            .unwrap()
            .clone();
        assert!(
            !content.contains("SECRET_TOKEN_SHOULD_NOT_SURVIVE"),
            "{content}"
        );
        assert!(!content.contains("BOGUS BLOCK"), "{content}");
        assert_eq!(
            content.matches("-----BEGIN CERTIFICATE-----").count(),
            1,
            "{content}"
        );
    }

    #[test]
    fn a_bundle_inside_a_grant_adds_nothing() {
        let cert_pem = test_bundle_pem();
        let env = BTreeMap::from([(
            "NIX_SSL_CERT_FILE".to_owned(),
            "/nix/store/abc-nss-cacert/etc/ssl/certs/ca-bundle.crt".to_owned(),
        )]);
        let t = resolve_with(
            &env,
            &["/nix/store".to_owned()],
            Some(Path::new("/home/u")),
            &SYSTEM_BUNDLES,
            &|p| {
                (p.to_str()? == "/nix/store/abc-nss-cacert/etc/ssl/certs/ca-bundle.crt").then(
                    || {
                        (
                            p.to_string_lossy().into_owned(),
                            ReadOutcome::Bytes(cert_pem.as_bytes().to_vec()),
                        )
                    },
                )
            },
            &|_, _| panic!("must not rebuild store bundle"),
        );
        assert_eq!(t, TrustStore::default());
    }

    #[test]
    fn with_nothing_named_system_bundle_is_rebuilt_and_ssl_cert_file_set() {
        let cert_pem = test_bundle_pem();
        let env = BTreeMap::from([("PATH".to_owned(), "/nix/store/x/bin".to_owned())]);
        let t = resolve_with(
            &env,
            &["/nix/store".to_owned()],
            Some(Path::new("/home/u")),
            &SYSTEM_BUNDLES,
            &|p| {
                (p.to_str()? == "/etc/ssl/certs/ca-certificates.crt").then(|| {
                    (
                        "/etc/ssl/certs/ca-certificates.crt".to_owned(),
                        ReadOutcome::Bytes(cert_pem.as_bytes().to_vec()),
                    )
                })
            },
            &|_, _| Ok("/sbx/.devcroft/p/sys-ca.pem".to_owned()),
        );
        assert_eq!(t.grants, ["/sbx/.devcroft/p/sys-ca.pem"]);
        assert_eq!(
            t.rewrites,
            [(
                "SSL_CERT_FILE".to_owned(),
                "/sbx/.devcroft/p/sys-ca.pem".to_owned()
            )]
        );
    }

    #[test]
    fn oversized_private_key_home_and_non_certificate_files_are_refused() {
        let cert_pem = test_bundle_pem();
        let env = BTreeMap::from([
            (
                "SSL_CERT_FILE".to_owned(),
                "/home/u/.local/ca.pem".to_owned(),
            ),
            (
                "CURL_CA_BUNDLE".to_owned(),
                "/etc/ssl/private/both.pem".to_owned(),
            ),
            ("GIT_SSL_CAINFO".to_owned(), "/etc/hostname".to_owned()),
            ("NIX_SSL_CERT_FILE".to_owned(), "/etc/huge.pem".to_owned()),
            (
                "REQUESTS_CA_BUNDLE".to_owned(),
                "/nonexistent.pem".to_owned(),
            ),
            ("NODE_EXTRA_CA_CERTS".to_owned(), "relative.pem".to_owned()),
        ]);
        let t = resolve_with(
            &env,
            &["/nix/store".to_owned()],
            Some(Path::new("/home/u")),
            &SYSTEM_BUNDLES,
            &|p| {
                match p.to_str()? {
                "/home/u/.local/ca.pem" => {
                    Some((p.to_string_lossy().into_owned(), ReadOutcome::Bytes(cert_pem.as_bytes().to_vec())))
                }
                "/etc/ssl/private/both.pem" => Some((
                    p.to_string_lossy().into_owned(),
                    ReadOutcome::Bytes(
                        format!("{cert_pem}-----BEGIN PRIVATE KEY-----\nAAAA\n-----END PRIVATE KEY-----\n")
                            .into_bytes(),
                    ),
                )),
                "/etc/hostname" => Some((
                    p.to_string_lossy().into_owned(),
                    ReadOutcome::Bytes(b"devcontainer\n".to_vec()),
                )),
                "/etc/huge.pem" => Some((p.to_string_lossy().into_owned(), ReadOutcome::TooLarge)),
                _ => None,
            }
            },
            &|_, _| panic!("refused bundles must never be written"),
        );
        assert!(t.grants.is_empty(), "{t:?}");
        assert!(t.rewrites.is_empty(), "{t:?}");
        let refused = t.refused.join("\n");
        assert!(refused.contains("4 MiB"), "{refused}");
        assert!(refused.contains("in the home directory"), "{refused}");
        assert!(refused.contains("holds a private key"), "{refused}");
        assert!(refused.contains("holds no PEM certificate"), "{refused}");
        assert!(!refused.contains("[filesystem]"), "{refused}");
        assert_eq!(t.refused.len(), 4, "{refused}");
    }

    #[test]
    fn resolves_real_bundle_on_disk_to_read_only_mode() {
        let dir = std::env::temp_dir().join(format!("devcroft-ts-disk-{}", std::process::id()));
        let bundle_dir = dir.join("out");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let src = dir.join("input.pem");
        std::fs::write(
            &src,
            format!("# ignored secret comment\n{}", test_bundle_pem()),
        )
        .unwrap();
        let env = BTreeMap::from([(
            "SSL_CERT_FILE".to_owned(),
            src.to_string_lossy().into_owned(),
        )]);
        let t = resolve(&env, &[], &bundle_dir);
        assert!(t.refused.is_empty(), "{:?}", t.refused);
        assert_eq!(t.grants.len(), 1);
        let written = std::fs::read_to_string(&t.grants[0]).unwrap();
        assert!(!written.contains("ignored secret comment"), "{written}");
        assert!(written.contains("-----BEGIN CERTIFICATE-----"), "{written}");
        let mode = std::fs::metadata(&t.grants[0])
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o444);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
