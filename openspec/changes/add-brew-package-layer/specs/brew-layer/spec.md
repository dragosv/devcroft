## ADDED Requirements

### Requirement: A brew applet in every sandbox
devcroft's runtime SHALL provide a `brew` applet in every sandbox whose
prefix was granted at `up`, whatever the provider. It SHALL support
`install`, `uninstall`, `list`, `info` and `--version`. Any other subcommand
SHALL exit 2 and name the supported set. The applet SHALL run inside the
session's boundary with the session's authority. Nothing it does SHALL run
host-side.

#### Scenario: Install and run a tool
- **WHEN** a session runs `brew install jq` in a sandbox whose manifest allows
  the Homebrew hosts
- **THEN** the command exits 0
- **AND** `jq --version` succeeds in that session and in a new session of the
  same sandbox

#### Scenario: Unsupported subcommand
- **WHEN** a session runs `brew upgrade`
- **THEN** the command exits 2
- **AND** the message names `install`, `uninstall`, `list` and `info`

### Requirement: Only bottles are installed
The applet SHALL refuse a plan that contains a source build, before any
download, and name every formula that would build from source. It SHALL leave
the prefix unchanged.

#### Scenario: A formula with no bottle for this platform
- **WHEN** a session runs `brew install` for a formula whose plan contains a
  source build
- **THEN** the command exits non-zero and names the formula
- **AND** `brew list` is the same as before the command

### Requirement: The layer is labeled as personal and non-reproducible
`status` SHALL show the sandbox's prefix and the installed formulae with their
versions. It SHALL label them as a personal layer that isn't restored on
recreate. It SHALL NOT report the layer as stale or as part of the project
environment's guarantee.

#### Scenario: Status after an install
- **WHEN** a formula was installed and the user runs `devcroft status`
- **THEN** the output lists the formula and its version under the personal
  layer
- **AND** the guarantee line for the project environment is unchanged

### Requirement: macOS signatures are re-signed without host tools
On macOS, the applet SHALL re-sign the Mach-O files zerobrew changes with
devcroft's own ad-hoc signer. The signer SHALL be visible only to the applet's
process and never on the session's `PATH`. The signer SHALL recompute the
code-slot hashes of ad-hoc and linker-signed slices, handle each slice of a
universal file separately, and refuse an unsigned slice, a
certificate-signed slice, and a slice whose layout no longer matches its
signature, naming the file and the reason.

#### Scenario: A relocated bottle runs
- **WHEN** `brew install jq` relocates `jq`, `libjq` and `libonig` into the
  prefix
- **THEN** every changed file passes `codesign -v` run on the host
- **AND** `jq` runs in the session

#### Scenario: The signer is not on the session's PATH
- **WHEN** a session runs `command -v codesign`
- **THEN** it finds nothing from devcroft

#### Scenario: A certificate-signed slice
- **WHEN** a plan contains a Mach-O with a non-empty CMS signature
- **THEN** the install fails and names that file as certificate-signed

### Requirement: The applet verifies every installed Mach-O itself
After zerobrew executes a plan on macOS, the applet SHALL check every Mach-O
file in the plan's kegs. A file is accepted only if it carries a signature
whose code-slot hashes match its content. The check SHALL NOT depend on what
the signer reported. If any file fails, the applet SHALL roll back the plan,
name the first bad file, and exit non-zero.

#### Scenario: A signer that exits 0 without signing
- **WHEN** the signer is replaced with one that exits 0 and changes nothing,
  and the session runs `brew install jq`
- **THEN** the command exits non-zero and names a file with stale hashes
- **AND** `jq` is not on `PATH` and not in `brew list`

#### Scenario: A missing signer
- **WHEN** the signer cannot be started and the session runs `brew install jq`
- **THEN** the command exits non-zero
- **AND** the prefix holds none of the plan's kegs

### Requirement: A failed install leaves the prefix as it was
If execution, verification, or a post-install step fails, the applet SHALL
remove every keg the plan installed: their links, records and directories.
The prefix SHALL be left as it was before the command. The one exception is
the `ca-certificates` post-install step, which the applet SHALL replace by
writing devcroft's trust bundle into that keg instead of running it.

#### Scenario: A dependency fails
- **WHEN** an install fails in a dependency of the requested formula
- **THEN** the command exits non-zero and names the failing formula
- **AND** `brew list`, the executables on `PATH` and the prefix's database are
  the same as before
- **AND** running the same command again starts from that state

#### Scenario: ca-certificates
- **WHEN** a plan includes `ca-certificates`
- **THEN** the install succeeds without `/usr/bin/security`
- **AND** the keg's `cert.pem` holds devcroft's trust bundle

### Requirement: Uninstall respects dependents and is serialized
`brew uninstall` SHALL refuse a formula that another installed formula depends
on, and list the formulae that depend on it. `install`, `uninstall` and
rollback SHALL hold one lock per prefix, from planning to the last write.

#### Scenario: A library with dependents
- **WHEN** `jq` is installed and the session runs `brew uninstall oniguruma`
- **THEN** the command exits non-zero and names `jq`
- **AND** `jq` still runs

#### Scenario: The last independent formula
- **WHEN** the session runs `brew uninstall jq` and then
  `brew uninstall oniguruma`
- **THEN** both commands exit 0 and the prefix holds no kegs

#### Scenario: Two sessions at once
- **WHEN** two sessions of one sandbox run `brew install` at the same time
- **THEN** one waits for the other
- **AND** both installs are complete and verified afterwards

### Requirement: brew works in a project that denies other hosts
In a sandbox with a prefix and without `[network] brew = false`, `brew install`
SHALL reach its hosts through the session's egress proxy, even when the
manifest has `network.default = "deny"` and lists none of them. When the
project has set `[network] brew = false`, `brew install` SHALL exit 3, say
that the project turned brew's network off, name the key, and leave the
prefix unchanged.

#### Scenario: Deny-default project
- **WHEN** the manifest has `network.default = "deny"` and an `allow` list
  without Homebrew hosts, and the session runs `brew install jq`
- **THEN** the command exits 0 and `jq` runs

#### Scenario: Project that opted out
- **WHEN** the manifest sets `[network] brew = false` and the session runs
  `brew install jq`
- **THEN** the command exits 3 and names `network.brew`
- **AND** the prefix is unchanged
