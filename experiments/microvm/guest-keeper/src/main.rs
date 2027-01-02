//! Experimental Linux entry point using devcroft's actual keeper implementation.
//! Listener creation and nono restriction precede every thread/session.
#[allow(dead_code, unused_imports)]
#[path = "../../../../src/keeper/mod.rs"]
mod keeper;

#[allow(dead_code)]
#[path = "../../../../src/ssh/sftp.rs"]
mod sftp;
#[allow(dead_code)]
#[path = "ssh_server.rs"]
mod ssh_server;

/// The base names and rule B's targets, the native runtime's own files
/// (`align-vm-runtime-with-native` 5.5).
#[allow(dead_code)]
#[path = "../../../../src/runtime/names.rs"]
mod runtime_names;
#[allow(dead_code)]
#[path = "../../../../src/runtime/targets.rs"]
mod runtime_targets;
#[path = "../../../../src/shell/search.rs"]
mod shell_search;

#[allow(dead_code)]
mod runtime {
    pub mod redirect {
        pub const INSERT_VAR: &str = "DYLD_INSERT_LIBRARIES";

        pub struct Rewrite {
            pub program: std::path::PathBuf,
            pub arg0: String,
            pub args: Vec<String>,
        }

        pub fn child_vars(
            _own: Option<std::ffi::OsString>,
        ) -> Vec<(&'static str, std::ffi::OsString)> {
            Vec::new()
        }

        pub fn rewrite(_cmd: &str, _cwd: &std::path::Path, _path: Option<&str>) -> Option<Rewrite> {
            None
        }

        /// The guest has no redirect library: the sandbox's scratch directory
        /// is shared at its own path, so a path maps to itself.
        pub fn temp_path(path: &std::path::Path) -> std::path::PathBuf {
            path.to_owned()
        }
    }
}

#[cfg(any(target_os = "linux", test))]
mod bootstrap;

#[cfg(target_os = "linux")]
mod linux;

#[cfg(target_os = "linux")]
fn main() {
    if let Err(e) = linux::run() {
        eprintln!("guest keeper fatal: {e}");
        std::process::exit(1);
    }
}

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("guest keeper requires Linux; host compilation is for unit tests only");
    std::process::exit(1);
}
