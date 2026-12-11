//! Spike: install Homebrew bottles with zerobrew on macOS with no host tools.
//!
//! One binary, dispatched on argv[0]:
//! - `codesign`: ad-hoc re-hash of already-signed Mach-O files (see macho.rs).
//! - `sw_vers`: `-productVersion` from sysctl.
//! - `install_name_tool`: logs and fails, so a need for it shows up.
//! - anything else: the driver, `zb-spike <formula>...`.
//!
//! Controls via ZB_SPIKE_SIGNER = ok (default) | fail | noop | missing.

mod macho;

use std::ffi::OsString;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

fn log(line: &str) {
    if let Some(p) = std::env::var_os("ZB_SPIKE_LOG")
        && let Ok(mut f) = fs::OpenOptions::new().create(true).append(true).open(p)
    {
        let _ = writeln!(f, "{line}");
    }
}

fn main() -> ExitCode {
    let args: Vec<OsString> = std::env::args_os().collect();
    let name = Path::new(&args[0])
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    match name.as_str() {
        "codesign" => codesign(&args[1..]),
        "sw_vers" => sw_vers(),
        "install_name_tool" | "otool" | "xcrun" | "cc" => {
            log(&format!("UNSUPPORTED {name} {:?}", &args[1..]));
            eprintln!("{name}: not provided by the spike");
            ExitCode::from(1)
        }
        _ => driver(&args[1..]),
    }
}

fn codesign(args: &[OsString]) -> ExitCode {
    let mode = std::env::var("ZB_SPIKE_SIGNER").unwrap_or_else(|_| "ok".into());
    let paths: Vec<&OsString> = args
        .iter()
        .filter(|a| !a.to_string_lossy().starts_with('-'))
        .collect();
    // `--sign -`: the "-" identity is a positional value; drop it.
    let paths: Vec<PathBuf> = paths
        .into_iter()
        .filter(|a| a.as_os_str() != "-")
        .map(PathBuf::from)
        .collect();
    log(&format!("codesign mode={mode} files={}", paths.len()));
    match mode.as_str() {
        "fail" => return ExitCode::from(1),
        "noop" => return ExitCode::SUCCESS,
        _ => {}
    }
    let mut failed = false;
    for p in &paths {
        match resign(p) {
            Ok(r) => log(&format!(
                "  signed {} slices={} cds={} stale={} linker={}",
                p.display(),
                r.slices,
                r.code_directories,
                r.stale_slots,
                r.linker_signed
            )),
            Err(e) => {
                failed = true;
                log(&format!("  REFUSED {}: {e}", p.display()));
                eprintln!("{}: {e}", p.display());
            }
        }
    }
    if failed { ExitCode::from(1) } else { ExitCode::SUCCESS }
}

/// Re-hash into a temporary copy and rename, so a crash never leaves a
/// half-written binary and the kernel's per-vnode signature cache sees a new file.
fn resign(path: &Path) -> Result<macho::Report, String> {
    let mut data = fs::read(path).map_err(|e| e.to_string())?;
    let report = macho::process(&mut data, macho::Mode::Fix)?;
    let perms = fs::metadata(path).map_err(|e| e.to_string())?.permissions();
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".zb-sign");
    fs::write(&tmp, &data).map_err(|e| e.to_string())?;
    fs::set_permissions(&tmp, perms).map_err(|e| e.to_string())?;
    fs::rename(&tmp, path).map_err(|e| e.to_string())?;
    Ok(report)
}

fn sw_vers() -> ExitCode {
    let mut buf = [0u8; 64];
    let mut len = buf.len();
    // SAFETY: the name is a NUL-terminated literal, buf/len describe a valid
    // writable buffer, and no new value is set.
    let rc = unsafe {
        libc::sysctlbyname(
            c"kern.osproductversion".as_ptr(),
            buf.as_mut_ptr().cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    if rc != 0 {
        return ExitCode::from(1);
    }
    let v = String::from_utf8_lossy(&buf[..len]);
    println!("{}", v.trim_end_matches('\0'));
    ExitCode::SUCCESS
}

fn driver(args: &[OsString]) -> ExitCode {
    let root = PathBuf::from(std::env::var("ZB_SPIKE_ROOT").expect("ZB_SPIKE_ROOT"));
    let prefix = PathBuf::from(std::env::var("ZB_SPIKE_PREFIX").expect("ZB_SPIKE_PREFIX"));
    let names: Vec<String> = args.iter().map(|a| a.to_string_lossy().into()).collect();

    // Applet directory: the only thing on PATH.
    let applets = root.join("applets");
    let _ = fs::remove_dir_all(&applets);
    fs::create_dir_all(&applets).unwrap();
    let exe = std::env::current_exe().unwrap();
    let signer = std::env::var("ZB_SPIKE_SIGNER").unwrap_or_else(|_| "ok".into());
    for a in ["codesign", "sw_vers", "install_name_tool", "otool", "xcrun", "cc"] {
        if a == "codesign" && signer == "missing" {
            continue;
        }
        std::os::unix::fs::symlink(&exe, applets.join(a)).unwrap();
    }
    let logf = root.join("applets.log");
    let _ = fs::remove_file(&logf);
    // SAFETY: single-threaded here; the tokio runtime starts below.
    unsafe {
        std::env::set_var("PATH", &applets);
        std::env::set_var("ZB_SPIKE_LOG", &logf);
    }

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    let result = rt.block_on(async {
        let mut inst = zb_io::create_installer(&root, &prefix, 8).map_err(|e| e.to_string())?;
        let plan = inst
            .plan_with_options(&names, false)
            .await
            .map_err(|e| e.to_string())?;
        for item in &plan.items {
            match &item.method {
                zb_core::InstallMethod::Bottle(b) => {
                    eprintln!("plan: {} bottle {:?}", item.install_name, b.tag)
                }
                zb_core::InstallMethod::Source(_) => {
                    return Err(format!("{}: source build refused", item.install_name));
                }
            }
        }
        let kegs: Vec<String> = plan.items.iter().map(|i| i.install_name.clone()).collect();
        let res = inst.execute(plan, true).await.map_err(|e| e.to_string())?;
        eprintln!(
            "execute: installed={} post_install_failures={}",
            res.installed,
            res.post_install_failures.len()
        );
        for f in &res.post_install_failures {
            eprintln!("  post-install failure: {f}");
        }
        Ok::<_, String>(kegs)
    });
    let kegs = match result {
        Ok(k) => k,
        Err(e) => {
            eprintln!("zerobrew: {e}");
            return ExitCode::from(3);
        }
    };

    // Self-verification: every Mach-O in the kegs must carry valid hashes.
    let mut bad = 0usize;
    let mut checked = 0usize;
    for keg in &kegs {
        let dir = prefix.join("Cellar").join(keg);
        for entry in walk(&dir) {
            let Ok(mut data) = fs::read(&entry) else { continue };
            if !macho::is_macho(&data) {
                continue;
            }
            checked += 1;
            match macho::process(&mut data, macho::Mode::Check) {
                Ok(r) if r.stale_slots == 0 => {}
                Ok(r) => {
                    bad += 1;
                    eprintln!("verify: {} has {} stale slots", entry.display(), r.stale_slots);
                }
                Err(e) => {
                    bad += 1;
                    eprintln!("verify: {}: {e}", entry.display());
                }
            }
        }
    }
    eprintln!("verify: {checked} Mach-O files, {bad} bad");
    if bad > 0 { ExitCode::from(1) } else { ExitCode::SUCCESS }
}

fn walk(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(rd) = fs::read_dir(&d) else { continue };
        for e in rd.flatten() {
            let Ok(ft) = e.file_type() else { continue };
            if ft.is_dir() {
                stack.push(e.path());
            } else if ft.is_file() {
                out.push(e.path());
            }
        }
    }
    out
}
