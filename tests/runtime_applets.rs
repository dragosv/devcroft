//! `add-own-userland` 1.4: the runtime's applets, dispatched on `argv[0]`.
//!
//! Each case runs the real `devcroft` binary through a link named after
//! the applet, the way a sandbox's namespace and `PATH` will reach it.

use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

struct Links(PathBuf);

impl Links {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("dc-applets-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        for applet in devcroft::runtime::applets::INVENTORY {
            std::os::unix::fs::symlink(env!("CARGO_BIN_EXE_devcroft"), dir.join(applet.name))
                .unwrap();
        }
        Links(dir)
    }

    fn cmd(&self, name: &str) -> Command {
        Command::new(self.0.join(name))
    }
}

impl Drop for Links {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn every_applet_dispatches_on_its_link_name() {
    let links = Links::new("each");
    for applet in devcroft::runtime::applets::INVENTORY {
        if applet.name == "test" {
            // POSIX `test` with one non-empty argument is simply true; GNU
            // reads `--version` only when invoked as `[`. Its status is the
            // evidence instead.
            assert!(
                links
                    .cmd("test")
                    .args(["1", "-eq", "1"])
                    .status()
                    .unwrap()
                    .success()
            );
            assert_eq!(
                links
                    .cmd("test")
                    .args(["1", "-eq", "2"])
                    .status()
                    .unwrap()
                    .code(),
                Some(1)
            );
            continue;
        }
        let out = links.cmd(applet.name).arg("--version").output().unwrap();
        let text = String::from_utf8_lossy(&out.stdout);
        // `true` and `false` exit with their own status whatever the flag;
        // every applet still prints its upstream version line.
        assert!(
            text.contains(applet.version),
            "{} --version printed {text:?} (stderr {:?})",
            applet.name,
            String::from_utf8_lossy(&out.stderr)
        );
        if applet.version == devcroft::runtime::applets::VERSION {
            assert!(
                text.contains("(uutils coreutils) "),
                "{} --version printed {text:?} (stderr {:?})",
                applet.name,
                String::from_utf8_lossy(&out.stderr)
            );
        }
        assert!(
            !text.contains("devcroft —"),
            "{} fell through to devcroft's own usage",
            applet.name
        );
    }
}

#[test]
fn devcroft_ls_is_still_an_unknown_command() {
    let out = Command::new(env!("CARGO_BIN_EXE_devcroft"))
        .arg("ls")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("unknown command \"ls\""));
}

#[test]
fn a_closed_pipe_ends_ls_by_sigpipe_without_a_panic() {
    let links = Links::new("pipe");
    // Far more than a pipe buffer (64 KiB on Linux), so `ls` is still
    // writing when `head` quits: 5000 short names fit, and `ls` then exits 0
    // having never seen the closed pipe (measured).
    let many = links.0.join("many");
    std::fs::create_dir(&many).unwrap();
    for i in 0..20000 {
        std::fs::write(
            many.join(format!("entry-{i:05}-padding-padding-padding")),
            "",
        )
        .unwrap();
    }
    let mut ls = links
        .cmd("ls")
        .args(["-1", &many.to_string_lossy()])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let ls_out = ls.stdout.take().unwrap();
    let head = links
        .cmd("head")
        .args(["-n", "1"])
        .stdin(ls_out)
        .output()
        .unwrap();
    assert_eq!(
        String::from_utf8_lossy(&head.stdout),
        "entry-00000-padding-padding-padding\n"
    );
    let status = ls.wait_with_output().unwrap();
    assert_eq!(
        status.status.signal(),
        Some(libc::SIGPIPE),
        "ls should die by SIGPIPE, got {:?}",
        status.status
    );
    let stderr = String::from_utf8_lossy(&status.stderr);
    assert!(!stderr.contains("panicked"), "{stderr}");
}

#[test]
fn cat_on_a_missing_file_reports_text_not_a_translation_key() {
    let links = Links::new("cat");
    let out = links
        .cmd("cat")
        .arg("/nonexistent/devcroft-test")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("No such file or directory"),
        "untranslated diagnostic: {stderr:?}"
    );
}

#[test]
fn help_is_real_text() {
    let links = Links::new("help");
    for applet in devcroft::runtime::applets::INVENTORY {
        if applet.name == "test" {
            // `test` takes a single operand (even `--help`) as a non-empty string expression.
            continue;
        }
        let out = links.cmd(applet.name).arg("--help").output().unwrap();
        if applet.name == "false" {
            assert_eq!(
                out.status.code(),
                Some(1),
                "false --help exited {:?}, expected 1",
                out.status.code()
            );
        } else {
            assert!(
                out.status.success(),
                "{} --help failed (code {:?}): {}",
                applet.name,
                out.status.code(),
                String::from_utf8_lossy(&out.stderr)
            );
        }
        let text = String::from_utf8_lossy(&out.stdout);
        // A missing bundle prints message ids such as `<name>-about` or `<name>-usage`.
        assert!(
            !text.trim().is_empty(),
            "{} --help printed empty output",
            applet.name
        );
        assert!(
            !text.contains(&format!("{}-about", applet.name))
                && !text.contains(&format!("{}-usage", applet.name)),
            "{} --help printed untranslated Fluent key: {text}",
            applet.name
        );
    }
}

#[test]
fn env_runs_a_command_found_on_path() {
    let links = Links::new("env");
    let out = links
        .cmd("env")
        .args(["-i", &format!("PATH={}", links.0.display()), "echo", "hi"])
        .output()
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&out.stdout), "hi\n");
    assert!(Path::new(&links.0.join("echo")).exists());
}

#[test]
fn userland_applets_work_through_links() {
    let links = Links::new("userland");
    let sample = links.0.join("sample.txt");
    std::fs::write(&sample, "alpha\nbeta needle\ngamma\n").unwrap();

    let grep_ok = links
        .cmd("grep")
        .args(["-n", "needle"])
        .arg(&sample)
        .output()
        .unwrap();
    assert!(grep_ok.status.success());
    assert_eq!(String::from_utf8_lossy(&grep_ok.stdout), "2:beta needle\n");

    let grep_missing = links
        .cmd("grep")
        .args(["needle", "/nonexistent/devcroft-grep-test"])
        .output()
        .unwrap();
    assert_eq!(grep_missing.status.code(), Some(2));
    let grep_err = String::from_utf8_lossy(&grep_missing.stderr);
    assert!(
        grep_err.contains("No such file or directory"),
        "unexpected grep diagnostic: {grep_err:?}"
    );

    let sed_out = links
        .cmd("sed")
        .args(["-i", "s/needle/pin/"])
        .arg(&sample)
        .output()
        .unwrap();
    assert!(
        sed_out.status.success(),
        "sed -i failed: {}",
        String::from_utf8_lossy(&sed_out.stderr)
    );
    assert_eq!(
        std::fs::read_to_string(&sample).unwrap(),
        "alpha\nbeta pin\ngamma\n"
    );

    let find_out = links
        .cmd("find")
        .arg(&links.0)
        .args(["-type", "f", "-name", "sample.txt"])
        .output()
        .unwrap();
    assert!(find_out.status.success());
    assert!(String::from_utf8_lossy(&find_out.stdout).contains("sample.txt"));

    let mut xargs = links
        .cmd("xargs")
        .args(["-0", "echo", "got:"])
        .env("PATH", &links.0)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    use std::io::Write;
    xargs
        .stdin
        .take()
        .unwrap()
        .write_all(b"one\0two\0")
        .unwrap();
    let xargs_out = xargs.wait_with_output().unwrap();
    assert!(xargs_out.status.success());
    assert_eq!(String::from_utf8_lossy(&xargs_out.stdout), "got: one two\n");
}
