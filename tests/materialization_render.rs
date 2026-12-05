//! `add-confined-materialization` 1.6: `policy --render` shows the
//! materialization context of a mise or pixi sandbox from the record sealed
//! with its object, so what it shows is what the installer ran under.
//!
//! Drives the real binary with a constructed `HOME`, holding the sandbox's
//! `meta.json` and a store object, so no provider runs.

#![cfg(unix)]

use std::path::PathBuf;
use std::process::Output;

use devcroft::policy::{KeychainDenial, MaterializationGrants};

const NAME: &str = "materialized";
const ID: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

struct Fixture {
    base: PathBuf,
}

impl Fixture {
    fn new(tag: &str) -> Fixture {
        let base = std::env::temp_dir().join(format!(
            "devcroft-materialization-render-{tag}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("project")).unwrap();
        std::fs::create_dir_all(base.join("home")).unwrap();
        std::fs::write(
            base.join("project/devcroft.toml"),
            format!("[sandbox]\nname = \"{NAME}\"\n\n[env]\nprovider = \"pixi\"\n"),
        )
        .unwrap();
        Fixture { base }
    }

    fn write_meta(&self) {
        let dir = self.base.join("home/.local/share/devcroft").join(NAME);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("meta.json"),
            format!(
                r#"{{"project_root": {:?}, "env_fingerprint": "f", "pixi_object_id": "{ID}"}}"#,
                self.base.join("project").display().to_string()
            ),
        )
        .unwrap();
    }

    /// A published object; `record` is its materialization record, if any.
    fn write_object(&self, record: Option<&str>) -> PathBuf {
        let object = self
            .base
            .join("home/.local/share/devcroft-artifacts/pixi")
            .join(ID);
        std::fs::create_dir_all(&object).unwrap();
        std::fs::write(object.join("complete.sha256"), "digest").unwrap();
        if let Some(record) = record {
            std::fs::write(object.join("materialization.json"), record).unwrap();
        }
        object
    }

    fn render(&self) -> Output {
        std::process::Command::new(env!("CARGO_BIN_EXE_devcroft"))
            .current_dir(self.base.join("project"))
            .env("HOME", self.base.join("home"))
            .args(["policy", "--render"])
            .output()
            .unwrap()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.base);
    }
}

fn stdout(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).into_owned()
}

fn record(object: &str) -> String {
    let (manifest, _) =
        devcroft::config::parse(&format!("[sandbox]\nname = \"{NAME}\"\n")).unwrap();
    let policy = devcroft::policy::compile(&manifest)
        .for_materialization(&MaterializationGrants {
            provider: "pixi",
            staging: object.to_owned(),
            temp: format!("{object}.tmp"),
            inputs: Vec::new(),
            installer: "/opt/pixi/bin/pixi".into(),
            runtime: None,
            host_libraries: Vec::new(),
            host_files: Vec::new(),
            trust_store: Vec::new(),
            project_read: None,
            lock_hosts: vec!["conda.anaconda.org".into()],
            backend_hosts: vec![("pypi", "pypi.org".into())],
            broker_hosts: Vec::new(),
            keychain: KeychainDenial::All,
        })
        .with_proxy_port(4242);
    serde_json::to_string(&policy).unwrap()
}

#[test]
fn the_recorded_materialization_policy_is_rendered_after_provisioning() {
    let f = Fixture::new("recorded");
    f.write_meta();
    let object = f
        .base
        .join("home/.local/share/devcroft-artifacts/pixi")
        .join(ID);
    f.write_object(Some(&record(&object.display().to_string())));
    let out = f.render();
    let text = stdout(&out);
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let provisioning = text.find("\nprovisioning:").expect("provisioning section");
    let materialization = text
        .find("\nmaterialization: (pixi's installer")
        .expect(&text);
    assert!(provisioning < materialization, "{text}");
    let section = &text[materialization..];
    for (value, origin) in [
        ("conda.anaconda.org", "materialization:pixi"),
        ("pypi.org", "materialization:pixi:pypi"),
        (object.to_str().unwrap(), "materialization:pixi"),
    ] {
        assert!(
            section
                .lines()
                .any(|l| l.contains(value) && l.trim_end().ends_with(origin)),
            "{value} {origin}:\n{section}"
        );
    }
    assert!(section.contains("127.0.0.1:4242"), "{section}");
}

#[test]
fn no_record_is_said_and_never_rendered_as_a_policy() {
    let f = Fixture::new("none");
    // No `up` yet.
    let out = f.render();
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    assert!(
        stdout(&out).contains("\nmaterialization: no object yet"),
        "{}",
        stdout(&out)
    );
    // An object installed host-side, before confined materialization.
    f.write_meta();
    f.write_object(None);
    let out = f.render();
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let text = stdout(&out);
    assert!(text.contains("installed host-side"), "{text}");
    assert!(!text.contains("materialization.network"), "{text}");
}

#[test]
fn an_unreadable_record_makes_the_rendering_incomplete() {
    let f = Fixture::new("malformed");
    f.write_meta();
    f.write_object(Some("not json"));
    let out = f.render();
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("incomplete: materialization record"), "{err}");
}
