//! `add-agent-adhoc-resign` 2.3: devcroft's ad-hoc signer turns a hardened
//! binary that dyld won't load the redirect library into, into one it does.
//!
//! The hardened binary is a copy of devcroft itself, run as its `env`
//! applet and signed with the hardened runtime by the host's `codesign`
//! (in this test only; the product never runs it). Outside a sandbox an
//! exec the library doesn't redirect runs the host's file, so "redirected"
//! is observable: the namespace's `echo` announces itself.
#![cfg(target_os = "macos")]

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

const CODESIGN: &str = "/usr/bin/codesign";

struct Dir(PathBuf);

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn codesign(args: &[&str], file: &Path) -> std::process::Output {
    Command::new(CODESIGN)
        .args(args)
        .arg(file)
        .output()
        .unwrap()
}

/// `codesign -dv` prints the directory's flags on stderr.
fn flags(file: &Path) -> String {
    let out = codesign(&["-dv"], file);
    String::from_utf8_lossy(&out.stderr)
        .lines()
        .find_map(|l| l.split_whitespace().find(|w| w.starts_with("flags=")))
        .unwrap_or("")
        .to_string()
}

fn echo_through(dir: &Path, env: &Path) -> String {
    let out = Command::new(env)
        .args(["/bin/echo", "host"])
        .env("DYLD_INSERT_LIBRARIES", dir.join("lib.dylib"))
        .env("DEVCROFT_NS", dir.join("ns"))
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    String::from_utf8_lossy(&out.stdout).into_owned()
}

#[test]
fn a_hardened_binary_re_signed_ad_hoc_loads_the_redirect_library() {
    if !Path::new(CODESIGN).exists() || !devcroft::runtime::redirect::available() {
        eprintln!("skipping: needs {CODESIGN} and the redirect library");
        return;
    }
    let root = std::env::temp_dir()
        .canonicalize()
        .unwrap()
        .join(format!("dc-adhoc-sign-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("ns")).unwrap();
    let dir = Dir(root);
    let root = &dir.0;
    std::fs::write(root.join("lib.dylib"), devcroft::runtime::redirect::LIBRARY).unwrap();
    let entry = root.join("ns/echo");
    std::fs::write(&entry, "#!/bin/bash\necho \"REDIRECTED:$*\"\n").unwrap();
    std::fs::set_permissions(&entry, std::fs::Permissions::from_mode(0o755)).unwrap();
    let env = root.join("env");
    std::fs::copy(env!("CARGO_BIN_EXE_devcroft"), &env).unwrap();

    // Control: the copy as built is linker-signed, not hardened, and the
    // library redirects its exec.
    assert_eq!(echo_through(root, &env), "REDIRECTED:host\n");

    let hardened = codesign(&["-f", "-s", "-", "-o", "runtime"], &env);
    assert!(hardened.status.success(), "{hardened:?}");
    assert!(flags(&env).contains("runtime"), "{}", flags(&env));
    // Denied: dyld ignores DYLD_INSERT_LIBRARIES, the host's echo runs.
    assert_eq!(echo_through(root, &env), "host\n");

    let signed = devcroft::macho::adhoc::sign_file(&env).unwrap().unwrap();
    assert_eq!(signed.slices, 1);
    let flags_after = flags(&env);
    assert!(
        flags_after.contains("adhoc") && !flags_after.contains("runtime"),
        "{flags_after}"
    );
    let verify = codesign(&["-v", "--strict"], &env);
    assert!(verify.status.success(), "{verify:?}");
    // Permitted: the re-signed copy runs, and the library redirects again.
    assert_eq!(echo_through(root, &env), "REDIRECTED:host\n");
}
