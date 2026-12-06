## ADDED Requirements

### Requirement: Nix resolution runs in a restricted process
For a provider whose resolution is confined, `up` SHALL run the provider's
resolution commands in a process that applies the resolution policy to
itself before the provider starts. The evaluator SHALL reach the Nix daemon
through its socket, with `NIX_REMOTE=daemon`, and SHALL see the store
read-only. It SHALL never open a local store or write `/nix`. It SHALL run
with an empty home and `TMPDIR` scoped to the sandbox, and with an
environment devcroft builds rather than inherits.

#### Scenario: Evaluation reads a caller's file
- **WHEN** a project's `devenv.nix` reads a file under the caller's home that the sandbox isn't granted, with `builtins.readFile`
- **THEN** `up` fails at layer `provider`, exit code 3, naming the path the policy refused, and no derivation carries the file's contents

#### Scenario: Ordinary project resolves
- **WHEN** a locked devenv or nix project whose inputs are reachable is brought up
- **THEN** the environment `up` captures is identical to the one host-side resolution captured, apart from `HOME` and `TMPDIR`

### Requirement: Resolution reaches only the hosts it needs
The resolution process SHALL reach the network only through a proxy started
for it, with `strict_connect_auth` and `strict_filter` set. The proxy SHALL
allow the hosts named by the project's lock (`flake.lock` or `devenv.lock`),
with origin `resolution:<provider>`, and each provider's measured hosts, with
origin `resolution:<provider>:measured`. On Linux the process SHALL have the
route-less network namespace. Resolution egress SHALL never carry into
sessions. Substitution and builds stay with the daemon, which this policy
does not govern.

#### Scenario: An unlocked fetch
- **WHEN** a project's Nix fetches a URL on a host neither its lock nor the provider's measured list names
- **THEN** `up` fails with that host named, as refused by the resolution proxy

### Requirement: No stored credential reaches the evaluator
The evaluator SHALL never read the caller's `nix.conf`, netrc, keychain or
token files. A private input or substituter that needs authentication SHALL
use a `[[credentials.broker]]` entry, where the provider can be pointed at
the broker's endpoint. Otherwise `up` SHALL fail naming the host and the
missing broker.

#### Scenario: Private flake input
- **WHEN** a flake input on a private repository is not in the store and no broker serves its host
- **THEN** `up` fails naming the host, and the caller's `access-tokens` are not presented

### Requirement: Confined resolution never falls back
A provider whose resolution is confined SHALL NOT resolve host-side when
confinement is unavailable. A Linux host without unprivileged mount
namespaces SHALL fail closed at layer `backend`, exit code 4. A Linux host
without network namespaces SHALL print exactly one warning that names the
aspect, the reason and the fallback.

#### Scenario: No mount namespaces
- **WHEN** `up` runs a devenv project on a Linux host that can't create unprivileged mount namespaces
- **THEN** it fails closed and does not run `devenv` host-side

### Requirement: Resolution failures are attributed
A failed confined resolution SHALL fail at layer `provider`, exit code 3,
before keeper startup. It SHALL name each path or host the resolution policy
refused, with the rule that decided it, or else show the end of the
provider's output. It SHALL point to `devcroft logs`.

#### Scenario: Evaluation error of the project's own
- **WHEN** `flake.nix` has an evaluation error unrelated to the policy
- **THEN** `up` fails saying the failure is the provider's own, with the last lines of its output
