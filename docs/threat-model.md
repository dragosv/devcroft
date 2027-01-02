# Threat model

What devcroft defends against, what it does not, and which use case each tier
actually backs. Every isolation claim in the README, in `devcroft`'s output, and
in the change specs should be traceable to a statement here.

## The three ingredients

Risk concentrates where three things meet:

- **private data** — source, credentials, tokens, config, company context;
- **untrusted content** — prompts, issues, pull requests, documents,
  repositories, web pages;
- **external communication** — the ability to push, upload, post, or call an
  API.

Any one alone is manageable. All three together mean a sentence in a prompt is
not a boundary. This framing is not ours — it is the standard one in the
current agent-security discussion, most recently in Docker's argument for
microVM-based agent sandboxes ([Šelajev, "Agents need real
sandboxes"](https://tessl.io/blog/agents-need-real-sandboxes), July 2026). We
adopt it because it maps cleanly onto what devcroft can and cannot enforce, and
we note the source's interest: it is a vendor case for a stronger boundary than
ours.

Mapping to what devcroft builds:

| Ingredient | Control | Where |
| --- | --- | --- |
| Private data | Path policy, sensitive-path denial, substituted home | MVP + `sandbox-provisioning` |
| Untrusted content | Provisioning sandbox — project code runs confined, before the toolchain exists | `sandbox-provisioning` |
| External communication | Domain-allowlisted egress through a resident proxy | `add-egress-proxy` |

The three in-flight changes are one control each. That is the shape of the
roadmap, not a coincidence.

## The boundary is not in the prompt

Instructions guide a model; they do not enforce anything. The demonstration
worth internalising: an agent refused to run a dangerous script, was asked to
restructure it into a module plus a boring entry point, still refused — and then
ran it fine once the context was cleared. The model did not change. The
guardrail lived in the conversation, and the conversation did not persist.
Filesystem access, network reach and credential exposure have to be enforced
somewhere that a context reset cannot move.

That is the whole reason this project exists, and it holds regardless of which
tier a user runs.

## Two use cases, and only one of them is backed

These are different products wearing the same interface, and conflating them is
the failure mode this document exists to prevent.

**A. Trusted code, many instances.** A developer's own repository, or one their
organisation controls, run as N parallel environments. The threat is accident
and interference: an agent deleting something outside its worktree, two agents
colliding on a port or a database, one runaway build starving the host.

**Backed.** The process tier — path policy plus namespaces plus resource limits
— is exactly the right instrument. This is the use case devcroft is for.

**B. Unreviewed code, many instances.** External pull requests, dependency
updates, repositories the agent itself fetched. The threat is deliberate: code
written to escape, exfiltrate, or persist.

**Not backed, and must not be claimed.** The process tier is accident
protection: the full host kernel syscall surface stays reachable, so a kernel
bug is an escape. The industry position — argued by parties with an interest in
selling the stronger boundary, but not thereby wrong — is that even a container
is insufficient here, which is why microVMs are the enterprise answer. devcroft
is below that bar and, with the hardened tier removed
(`remove-gvisor-backend`), has no path to it on this roadmap. The ceiling is
fixed at the process tier, and the named answer for anyone who needs more is a
VM — which is a supported path rather than a deflection, since the macOS path
already works that way. The criteria a future backend would have to meet before
that changes are recorded in that change's `design.md`.

**Consequence for the specs.** `sandbox-provisioning` is motivated by confining
activation of code nobody has read. That motivation is real and the change is
worth making — it closes an inversion where `up` runs project code on the host
*outside* any boundary, which is worse than the process tier, not equal to it.
But the change moves provisioning from "no boundary" to "process-tier boundary".
It does not deliver use case B. Any wording in that change implying otherwise is
overclaiming. The same applies to `add-confined-materialization`: running `mise`
and `pixi` installers inside the `__materialize` boundary prevents downloaded
installers and scripts from mutating the host or reading caller credentials,
within this same process-tier model rather than delivering use case B.

**Manifest approval (`add-manifest-approval`).** Every checkout's
`devcroft.toml` starts `untrusted` until approved via `devcroft trust`, bound
to the canonical root, directory identity (`st_dev`, `st_ino`, birth time where
reported, and `.devcroft/checkout-id`), and the exact SHA-256 of the single read
that was parsed. An untrusted checkout strips widening keys (egress allowlist,
loopback widening, host-exposed/shared-loopback ports, `[provisioning.network]`,
`[env] forward`, `[ssh] forward_agent`, `env.pixi.macos_sdk`, and loader/trust-store
`[env.vars]`), withholds user `[credentials] env` and `[[credentials.broker]]`,
makes `.git/config`, `.git/hooks/` and configured workspace hook paths read-only,
and refuses evaluator/dynamic-URL/unqualified providers host-side. Inside every
sandbox, `devcroft.toml` and `.devcroft/checkout-id` are masked or denied.
Approving a manifest covers those exact bytes only — never the code, lockfiles,
flakes or scripts they point to — and for evaluator providers lets host-side
resolution evaluate repository definitions.

**The opt-in VM mode's reach into the checkout (`align-vm-runtime-with-native`).**
A guest session can change the same host directories as a native sandbox: the
project, the sandbox's `HOME` and its scratch directory. They're shared live, so
a write reaches the host at once, as the user who ran `up`. What a native
sandbox can do to a checkout, a guest can do too:

- It can edit or delete any file of the project that isn't protected, including
  build scripts, lockfiles and CI definitions that you or your tools later run
  on the host. Neither runtime reviews or holds back such a change.
- It can't read or write `devcroft.toml` or `.devcroft/checkout-id`. In an
  untrusted checkout, `.git/config`, `.git/hooks/` and configured workspace hook
  paths are read-only. `devcroft trust` lifts that, as it does natively.

What differs is who enforces it. Natively the kernel the workload runs on
confines it. For a VM, the host-side helper that serves the shares runs under a
Seatbelt profile that grants those three directories and not the rest of the
user's files, and it holds even against root in the guest. The helper's own code
is attack surface that a native sandbox doesn't have.

The preparation VM shares only the project, and runs the provider there as root.
Repository code that runs there, such as a build step of a flake, can therefore
write to the unprotected part of the project before any session starts. An untrusted
`nix` project is refused natively for that evaluation, and isn't refused here.
There, `devcroft.toml` is readable but not writable.

None of this backs use case B. VM mode is opt-in, tested on macOS ARM64 only,
and described as accident protection.

**Not part of the boundary.** The macOS exec redirect, which makes `/bin/sh`
and the other base names resolve inside a sandbox, is compatibility: a process
can drop it, and what it may then execute is decided by the policy alone.

The same holds when devcroft re-signs an agent so the redirect reaches it
(`macos_signature = "adhoc"` in a recipe, `add-agent-adhoc-resign`). After the
vendor's published SHA-256 verifies, devcroft replaces the vendor's signature
with an ad-hoc one without the hardened runtime. The policy doesn't change:
Seatbelt decides what the agent may read, write, execute and reach, exactly as
before. What the agent process loses is the hardened runtime's own
protections: against code injection by other processes of the same user, and
library validation where the vendor binary still had it. Claude Code 2.1.332
already carried `disable-library-validation`, so for it only the first goes;
another recipe that declares the field may lose both. Those defend the agent
from other code on the host, not the host from the agent, and an agent built
by nixpkgs never had them. On macOS every sandbox's processes run as the host
user, so "the same user" includes another sandbox's workload; how much such
a process could do to the agent through its own Seatbelt profile isn't
measured. A per-sandbox user (Mode 2) is a design, not shipped. The
vendor's identity goes too: integrity rests on the published digest, checked
before anything is modified, and the re-signed bytes are reproducible.

**Where the per-backend detail lives.** This document states which use case each
tier backs. What any given backend can and cannot do — fleet, service ports,
resource limits, egress filtering, and the platform differences — is declared
data, not prose: `src/backend_capabilities.rs`, surfaced live by `devcroft
doctor` (`add-backend-capabilities`). The pointer above used to name a change
that did not exist yet; it now names real code. Prefer that matrix over any
caveat written here or in the README, and treat a discrepancy as a bug in the
prose — the two AF_UNIX bullets earlier in this document are the case in
point, corrected once already by the matrix having been built.

## Credentials: capability, not custody

The agent should be able to act with a credential without ever holding it. Real
secrets stay outside the sandbox and are attached to requests as they cross the
proxy; what is visible inside is a placeholder that is useless anywhere else.

This is the principle behind placing the egress proxy on the host rather than
inside the sandbox it filters (`add-egress-proxy`, E1). A proxy inside the
client's policy domain holds real credentials in memory reachable from that
domain, which defeats the placeholder scheme entirely. It is also the reason
the sensitive-path denial list is load-bearing rather than decorative: it is the
control for credentials devcroft never sees.

Convergent evidence: this is the same pattern Docker describes for its
sandboxes. Two independent designs arriving at sentinel-plus-proxy is a signal
the pattern is table stakes for agent sandboxing, not a differentiator.

### Delivered credentials: custody

Two routes hand the sandbox **the real value**, and they have the same
exposure:

- `[env] forward` in the project's `devcroft.toml`, which names a variable the
  project needs;
- `[credentials] env` in the user's own configuration
  (`~/.config/devcroft/config.toml`), which names a key the user's agent needs
  and reaches **every** sandbox that user brings up, whatever the project.

Either way the value is in the session's environment, and **every process in
the sandbox can read it**: the agent, and equally the project code the agent
runs — a test, a build script, a dependency's `postinstall`. A sandbox cannot
keep a credential from the code under edit when the agent that needs the
credential has to run in the same boundary as that code. Running devcroft in a
VM does not change this; the VM boundary is around both.

What devcroft does about it is narrowness and disclosure, not isolation:

- **Nothing arrives unnamed.** A sandbox inherits no host variable (the
  `own-sandbox-environment` finding in `docs/known-gaps.md`); a credential is
  there because a file names it.
- **Disclosed on every `up`**, one line per user credential, including against
  a sandbox that is already running, so it is never news afterwards that a
  freshly cloned repository's code could read your key.
- **Never written down.** Names are recorded; values are in no file devcroft
  writes (asserted over the whole state directory and the project's
  `.devcroft/`).
- **Egress bounds where it can go.** Under `network.default = "deny"` a key can
  leave only towards an allowed host. That is a real limit, and only as strong
  as the allowlist: a host that accepts uploads (a code host, a paste service)
  is also a way out.

What you can do: give the sandbox a key scoped to what the agent does — a
project-scoped or rate-limited key, never an organisation admin key — and
allow the agent's API host alone. For a key that travels in one header,
broker it instead (below).

### Brokered credentials: capability

`[[credentials.broker]]` in the user's configuration is the principle above,
built for key-shaped credentials. [agents.md](agents.md#brokering-the-key)
has each agent's configuration. The real value is read from the user's shell
at `up` and written to the proxy's stdin. It is never in the proxy's argv or
environment block, never in a file devcroft writes, and never logged. The
sandbox holds a placeholder, which is the session's proxy token, optionally
shaped, together with an endpoint on the proxy. The proxy puts the value into
the declared header on the way out, over TLS of its own to `https://<host>`,
verified against the trust store the environment names.

What that moves:

- **Code in the sandbox can no longer read the key.** A test, a build script
  or a dependency's `postinstall` that dumps the environment gets the
  placeholder, which is worthless outside this sandbox's proxy session.
- **It can still use the key, through the endpoint, while the sandbox is
  up.** Brokering removes custody, not capability. Anything in the sandbox
  can send requests to the host as the user, for as long as the sandbox
  runs. The bound is the host, which is the API the key was for, rather
  than every place the key could be copied to.
- **The host is reachable only through its route.** A direct `CONNECT` to it
  is refused, so a client that ignored the endpoint is refused rather than
  given the key.
- **A request elsewhere never gets the value.** The placeholder sent to
  another allowed host arrives as the placeholder (tested, absolute-URI and
  inside a `CONNECT` tunnel).

**The unencrypted hop is sandbox → proxy.** The agent speaks plain HTTP to
the endpoint, so the placeholder and the request body cross that hop
unencrypted. Nothing is intercepted: the agent negotiates TLS with no one,
and the proxy's own TLS to the upstream is ordinary client TLS. On Linux,
with the sandbox's own network namespace, the hop is the relay and the
proxy's unix socket. The socket's 0700 directory is the boundary, as it is
for SSH. On macOS, and on a Linux host without network namespaces, it is the
host's loopback, readable by anything on the host that can capture loopback
traffic. That exposes the placeholder and the conversation, never the key.

What brokering does not cover:

- **A key the client exchanges.** Cursor trades its key for a session token
  that comes back into the sandbox. It also cannot reach a loopback
  endpoint through the proxy at all, so it is not brokerable.
- **A file credential.** Subscription logins write their refresh back to the
  file, so they cannot be held outside. A broker entry has no way to name
  one.
- **`network.default = "allow"`**, where traffic need not pass the proxy.
  `up` refuses the combination rather than fall back to handing over the
  value.

## What a sandbox does not solve

A sandbox bounds local blast radius. It does not bound what the agent is
authorised to do through the tools it legitimately has.

- An allowlisted destination that accepts uploads is an outbound channel. Egress
  policy constrains destinations; it does not prevent exfiltration, and no
  wording in this project should say it does.
- If the agent can open pull requests, merge policy still matters. If it can
  reach a SaaS API, that product's permissions still matter. If it can reach
  production, the sandbox has not solved production governance.
- Application-level permissions, approval policies, logging and review sit
  beside the sandbox, not under it.
- **Unix sockets are within the threat model, not outside it — status is
  the matrix's job, not this document's.** Landlock mediates TCP, not
  AF_UNIX by itself; whether a given socket (pathname or abstract) is
  actually reachable from inside a sandbox today is exactly the kind of
  claim that drifted here in prose before `add-backend-capabilities`
  existed, and belongs in `src/backend_capabilities.rs` /
  `devcroft doctor` now (`pathname-unix-sockets`,
  `abstract-unix-sockets` entries) rather than restated in this bullet.
  What stays here, since a matrix cannot carry it: this class of
  reachability is inside what devcroft claims to bound, so a status
  change here is a security-relevant one, not a routine capability
  update — treat any change to either matrix entry as threat-model-review
  material, not a changelog line.
- **On macOS, that pathname-socket boundary is conditional on the
  manifest, and that is a threat-model fact rather than a capability
  one.** `add-macos-unix-socket-scoping` measured the mechanism live:
  Seatbelt treats a unix-socket `connect()` as network activity, so
  `network.default = "deny"` denies an ungranted socket there — but a
  sandbox that does *not* set it reaches every world-accessible socket on
  the host, including a nix daemon's. Linux does not have this
  conditionality: a mount view removes the path whatever the network mode
  is. So the same manifest yields a strictly weaker boundary on macOS,
  and the difference is invisible in the manifest itself. Anyone reasoning
  about a macOS deployment has to read the network section to know whether
  this boundary exists at all; `devcroft doctor` names both halves of the
  degradation, and `up` says which case a given sandbox is in.

- **The brew layer's default hosts are an outbound channel too.** In a
  research build (`research-brew`, `add-brew-package-layer` D8), a
  deny-default sandbox with a brew prefix allows `formulae.brew.sh`,
  `ghcr.io` and `pkg-containers.githubusercontent.com` with origin
  `brew:network`. The rule is per sandbox, not per process. Any process in
  the session can pull any public OCI image from `ghcr.io`, and `ghcr.io`
  accepts a push from anyone who holds a token. A project that wants none
  of this sets `[network] brew = false`. Then no `brew:network` rule is
  compiled, and `brew install` fails with exit 3, naming the key.
  `policy --render` and `why --host` show each rule and its origin.
  Bottles are personal and non-reproducible: they're never part of the
  project's guarantee.

The value is that the boundary moves out of the prompt and into infrastructure.
That is a real gain and a bounded one.

## Usability is a security property

A sandbox people bypass protects nothing. Two concrete consequences for this
project:

- **An empty environment is a bypass generator.** This is where the declarative
  manifest earns its place: the environment is complete from the lock, rather
  than being an image someone has to maintain or a machine someone has to
  reshape. Container-side tooling is converging on the same need through
  declarative sandbox configuration layered on a base image; the difference that
  remains is bit-reproducibility and marginal cost per instance, not the idea.
- **Ceremony is a bypass generator.** The agent should run inside the boundary
  through the tools people already use. devcroft's answer is an SSH endpoint per
  sandbox, which works with any SSH-capable editor without a per-IDE
  integration — a genuine advantage over integration-per-editor approaches, and
  currently undersold.
