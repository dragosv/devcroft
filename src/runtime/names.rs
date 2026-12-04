//! The runtime generation and the base names, shared word for word with the
//! VM guest's build of the same runtime
//! (`experiments/microvm/guest-keeper`, `align-vm-runtime-with-native` 5.1),
//! so the two cannot drift apart.

/// The runtime generation this binary embeds (`add-own-userland` D2).
///
/// It identifies the runtime's *behaviour* — the applet inventory and
/// its upstream versions ([`applets::VERSION`](super::applets::VERSION) and the userland crate
/// versions), the shell's ([`sh::VERSION`](super::sh::VERSION)), the absolute-path mapping
/// rules, and anything later added to the runtime — not the devcroft
/// release. A project pins it with `[runtime] generation`, and a binary
/// whose generation differs refuses that project at `up`.
pub const GENERATION: u32 = 5;

/// Revision of [`BASE_NAMES`]. Bumped whenever the list changes, so a
/// record written under an older list is recognisable as such.
pub const BASE_NAMES_REVISION: u32 = 2;

/// The base names: the POSIX shell, the coreutils floor measured for
/// `add-own-userland`, the extension applets (`add-runtime-coreutils-extension`),
/// and the userland families an environment commonly supplies and scripts call
/// by absolute path.
///
/// Deliberately about *userland*, not about what a runtime ships: a name a
/// future devcroft runtime lacks still belongs here when environments
/// supply it, because a script calling `/bin/awk` is asking the same
/// question either way.
pub const BASE_NAMES: &[&str] = &[
    "sh",
    "env", // the two every script needs by absolute path
    // coreutils floor
    "ls",
    "cat",
    "cp",
    "mv",
    "rm",
    "mkdir",
    "rmdir",
    "ln",
    "touch",
    "head",
    "tail",
    "wc",
    "sort",
    "uniq",
    "cut",
    "tr",
    "echo",
    "printf",
    "test",
    "pwd",
    "true",
    "false",
    "seq",
    "basename",
    "dirname",
    "readlink",
    "realpath",
    "stat",
    "chmod",
    "mktemp",
    "tee",
    "date",
    "id",
    "uname",
    "hostname",
    "yes",
    "sleep",
    "nohup",
    // coreutils extension (17 admitted; `timeout` rejected in Task 3.1)
    "expr",
    "nproc",
    "base64",
    "od",
    "du",
    "install",
    "paste",
    "comm",
    "fold",
    "dd",
    "truncate",
    "printenv",
    "whoami",
    "kill",
    "sha256sum",
    "md5sum",
    "cksum",
    // userland families environments commonly supply
    "grep",
    "sed",
    "awk",
    "find",
    "xargs",
    "diff",
    "tar",
    "gzip",
];

/// The absolute paths `name` is looked up at, in the order a script is
/// likely to use them.
pub fn absolute_paths(name: &str) -> Vec<String> {
    match name {
        "sh" => vec!["/bin/sh".to_owned()],
        "env" => vec!["/usr/bin/env".to_owned()],
        other => vec![format!("/bin/{other}"), format!("/usr/bin/{other}")],
    }
}
