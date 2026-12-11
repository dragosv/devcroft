# Linux/Landlock environment for task 1.1 — the half of the phase-1 spike
# that cannot run on a macOS host.
#
# Matches the workspace rust-version of both devcroft and nono (1.95); cargo
# is here to build devcroft itself, not nono.
FROM rust:1.95-bookworm

# The official image installs the minimal profile (rustc/cargo only, no
# clippy/rustfmt). devcontainer.json runs rust-analyzer with
# check.command = "clippy", so without this it fails on every file save.
RUN rustup component add clippy rustfmt

# nono's Homebrew formula marks pkgconf and rust as `=> :build`, but the
# Linux dbus dependency carries no such marker — it is needed at runtime, so
# the prebuilt binary needs the library even though we never compile nono.
RUN apt-get update && apt-get install -y --no-install-recommends \
        libdbus-1-3 \
    && rm -rf /var/lib/apt/lists/*

# Official installer (https://nono.sh/install.sh): fetches the prebuilt
# release for this arch and verifies it against the SHA256SUMS.txt published
# with the release. NONO_VERSION pins the tag — without it the script follows
# the 'latest' redirect, which would make the image drift between rebuilds and
# break the one thing task 1.3 needs: a known, tested nono version.
#
# Pinned to the same version used for the Seatbelt spike (task 1.2), so the
# two platform results are comparable.
#
# No longer a runtime dependency of the process tier itself (`use-nono-library`:
# the keeper links the `nono` crate directly and self-restricts, no `nono
# wrap` exec left anywhere). Kept installed anyway — this devcontainer is a
# development environment, not an end-user install, and the binary stays
# useful for manual `nono profile`/`nono why`/`nono wrap` comparisons against
# the library's own behavior (exactly how `own-policy-baseline` and
# `use-nono-library` were both actually investigated).
ARG NONO_VERSION=v0.71.0
RUN NONO_VERSION="${NONO_VERSION}" NONO_INSTALL_DIR=/usr/local/bin \
        sh -c 'curl -fsSL https://nono.sh/install.sh | sh' \
    && nono --version

COPY landlock-abi.c /tmp/landlock-abi.c
RUN cc -O2 -o /usr/local/bin/landlock-abi /tmp/landlock-abi.c && rm /tmp/landlock-abi.c

COPY doctor.sh /usr/local/bin/spike-doctor
RUN chmod +x /usr/local/bin/spike-doctor

ENV NONO_NO_UPDATE_CHECK=1

# flox provider (task 3.2). Installed via the official .deb, architecture-
# detected, and verified against the published SHA256SUMS — same posture as
# nono's pinned, checksummed install above. FLOX_VERSION pins the release
# for the same reason NONO_VERSION does: a drifting image cannot support a
# task whose whole point is behavior verified against a known version.
#
# UNVERIFIED beyond this build step: this Dockerfile change has not been
# exercised through an actual container rebuild. flox additionally needs a
# running nix-daemon, which normally starts via systemd; this image has no
# init system, so the sudoers rule and postStartCommand below start it
# explicitly instead. If `flox --version` fails here, the build itself
# will fail loudly — but daemon startup at container boot can only be
# confirmed by actually rebuilding.
ARG FLOX_VERSION=1.14.0
RUN set -eu; \
    cd /tmp; \
    case "$(dpkg --print-architecture)" in \
        amd64) FLOX_ARCH=x86_64 ;; \
        arm64) FLOX_ARCH=aarch64 ;; \
        *) echo "unsupported architecture: $(dpkg --print-architecture)" >&2; exit 1 ;; \
    esac; \
    DEB="flox-${FLOX_VERSION}.${FLOX_ARCH}-linux.deb"; \
    curl -fsSLO "https://downloads.flox.dev/by-env/stable/deb/${DEB}"; \
    curl -fsSL "https://downloads.flox.dev/by-env/stable/flox-${FLOX_VERSION}.SHA256SUMS" \
        | grep "deb/${DEB}\$" | awk -v f="$DEB" '{print $1"  "f}' | sha256sum -c -; \
    apt-get update && apt-get install -y --no-install-recommends "./${DEB}" \
    && rm -rf /var/lib/apt/lists/* "/tmp/${DEB}" \
    && flox --version

# flox provisions its own private Nix store and daemon (there is no
# separate system-wide Nix install anywhere in this file), but the
# `nix.conf` it ships does not enable `nix-command`/`flakes` for the bare
# `nix` binary it puts on PATH — only flox's own internal wrapper around
# nix has them on. Both `provider::nix` (`nix flake metadata`) and
# `provider::devbox`'s `ensure_nix_usable()` (`nix eval --expr 1`) invoke
# that bare binary directly, so without this every one of their tests
# that reaches a real `nix` subprocess fails with "experimental Nix
# feature '...' is disabled" — measured: 6 hard failures in
# `provider::devbox::tests`, and every `provider::nix` test that isn't
# either a hardcoded-string unit test or short-circuited by an earlier,
# file-only check (`resolve_fails_with_missing_lock_when_flake_lock_absent`)
# was silently never exercising a real `nix flake metadata` call either.
RUN echo "experimental-features = nix-command flakes" >> /etc/nix/nix.conf

# devbox provider (add-devbox-provider task 0.1). Official GitHub release
# tarball, architecture-detected, verified against the published
# `checksums.txt` — same posture as nono's and flox's pinned, checksummed
# installs. DEVBOX_VERSION pins the release for the reason the
# others do, and for one more specific to this change: task group 0 exists
# to *measure* devbox's activation behavior (whether it runs a project's
# init hook, whether machine-global packages leak into the capture), and a
# measurement is worthless without the version it was taken against.
#
# Deliberately not the official `get.jetify.com/devbox` installer script:
# it resolves the latest release itself, which is exactly the drift the
# pin exists to prevent, and it would put the version outside this file's
# control.
#
# devbox is a frontend over Nix and cannot materialize anything without
# it — installed above as part of flox, and reachable on PATH here. That
# dependency is why this block follows flox's rather than standing alone.
#
# UNVERIFIED beyond this build step, same posture as the flox install: no container rebuild has exercised it (no docker socket is
# reachable from inside a running devcontainer to test one). The
# `devbox version` at the end makes a broken download fail the build
# loudly; whether devbox *functions* against this image's nix is a task
# 0.2 question, answered by measurement rather than by this comment.
ARG DEVBOX_VERSION=0.18.0
RUN set -eu; \
    cd /tmp; \
    case "$(dpkg --print-architecture)" in \
        amd64) DEVBOX_ARCH=amd64 ;; \
        arm64) DEVBOX_ARCH=arm64 ;; \
        *) echo "unsupported architecture: $(dpkg --print-architecture)" >&2; exit 1 ;; \
    esac; \
    TARBALL="devbox_${DEVBOX_VERSION}_linux_${DEVBOX_ARCH}.tar.gz"; \
    BASE="https://github.com/jetify-com/devbox/releases/download/${DEVBOX_VERSION}"; \
    curl -fsSLO "${BASE}/${TARBALL}"; \
    curl -fsSL "${BASE}/checksums.txt" | grep " ${TARBALL}\$" | sha256sum -c -; \
    tar xzf "${TARBALL}" devbox \
    && mv devbox /usr/local/bin/devbox \
    && chmod +x /usr/local/bin/devbox \
    && rm -f "/tmp/${TARBALL}" \
    && devbox version

# devbox phones home for update checks and telemetry on ordinary commands.
# Both are disabled here for the same reason NONO_NO_UPDATE_CHECK is: a
# provider resolution that reaches the network on its own schedule makes
# `up` timing and failure modes depend on something outside the project,
# and devcroft's whole provisioning model is "materialize from a lockfile,
# host-side, then restrict".
ENV DEVBOX_NO_TELEMETRY=1

# devenv provider (add-devenv-provider). Without it every devenv test in
# this container skips itself — `devenv_provider_e2e`,
# `devenv_capture_contract` and the devenv half of `services_e2e`, 24 tests
# that a green `cargo test` here reported as passing while measuring
# nothing (found by `fix-lossy-service-translation` group 0, which needed
# exactly those tests to say whether its guard refuses a real devenv
# project).
#
# Same install CI's devenv leg uses (`.github/workflows/ci.yml`), at the
# same pin: devenv's own flake, the version the provider was written and
# measured against. `--accept-flake-config` takes the `devenv.cachix.org`
# substituter from that flake's `nixConfig`, the difference between a
# download and a Rust build of devenv; it is honoured because this runs as
# root, the only trusted user in flox's nix.conf.
#
# Root at build time also means no nix-daemon is needed: the store is
# root-owned and `build-users-group` is empty in flox's nix.conf, so nix
# writes the store directly. The profile lives under
# /nix/var/nix/profiles, which makes it a GC root — a profile elsewhere
# could be collected out from under the symlink.
#
# UNVERIFIED beyond this build step, the same posture as the flox and
# devbox installs above: no rebuild has exercised it from here.
ARG DEVENV_VERSION=v2.2.2
RUN set -eu; \
    nix profile install --profile /nix/var/nix/profiles/devenv \
        --accept-flake-config "github:cachix/devenv/${DEVENV_VERSION}" \
    && ln -s /nix/var/nix/profiles/devenv/bin/devenv /usr/local/bin/devenv \
    && devenv version

# pixi provider (add-pixi-provider). Without it `pixi_provider_e2e` skips
# itself in this container ("pixi >= 0.84.2 is not on PATH"), and a green
# `cargo test` here says nothing about the provider — the gap devenv's
# block above was added to close.
#
# Official GitHub release tarball, architecture-detected, verified against
# the `.sha256` published beside it — same posture as devbox's install, so
# the pin and the verification both live in this file. PIXI_VERSION is the
# release Group 0 qualified (`QUALIFIED_VERSION` in src/provider/pixi.rs);
# a newer pixi only warns, but the evidence in
# openspec/changes/add-pixi-provider/evidence/ was taken against this one.
# musl is the only Linux build pixi publishes, and it is the binary that
# was measured: checked on the host 2026-11-22, the aarch64 tarball passes
# its `.sha256` and extracts to exactly the SHA-256 design.md records for
# `pixi-aarch64-unknown-linux-musl` (68995ac4…).
#
# The runtime is qualified on ARM64 only. On an amd64 host pixi installs
# and the e2e test still skips, naming that reason — by design, not a
# broken install.
#
# UNVERIFIED beyond this build step, the same posture as the installs
# above: the download and checksum were exercised against the real release
# assets, but no container rebuild has run this block.
ARG PIXI_VERSION=0.84.2
RUN set -eu; \
    cd /tmp; \
    case "$(dpkg --print-architecture)" in \
        amd64) PIXI_ARCH=x86_64 ;; \
        arm64) PIXI_ARCH=aarch64 ;; \
        *) echo "unsupported architecture: $(dpkg --print-architecture)" >&2; exit 1 ;; \
    esac; \
    TARBALL="pixi-${PIXI_ARCH}-unknown-linux-musl.tar.gz"; \
    BASE="https://github.com/prefix-dev/pixi/releases/download/v${PIXI_VERSION}"; \
    curl -fsSLO "${BASE}/${TARBALL}"; \
    curl -fsSL "${BASE}/${TARBALL}.sha256" | grep " ${TARBALL}\$" | sha256sum -c -; \
    tar xzf "${TARBALL}" pixi \
    && mv pixi /usr/local/bin/pixi \
    && chmod +x /usr/local/bin/pixi \
    && rm -f "/tmp/${TARBALL}" \
    && pixi --version

# mise provider (add-mise-provider). Same reason as pixi above:
# `mise_provider_e2e` skips itself without it ("mise >= 2026.11.9 is not
# on PATH"). That change's design.md also says its Linux ARM64 runtime
# "rests on the group 0 evidence and was not re-run" — this container is
# where it can be.
#
# The glibc build, not musl: checked on the host 2026-11-22,
# `linux-arm64` extracts to exactly the binary SHA-256 recorded in
# openspec/changes/add-mise-provider/evidence/ (b8dd05af…), while
# `linux-arm64-musl` is a different binary. It needs glibc >= 2.18;
# bookworm ships 2.36. Verified against the release's SHASUMS256.txt,
# whose entries carry a leading `./`. MISE_VERSION is `QUALIFIED_VERSION`
# in src/provider/mise.rs. Only the binary is kept — the tarball's man
# page and fish integration are not something the provider uses.
#
# The runtime is qualified on ARM64 only; on amd64 the test skips, naming
# that reason, as pixi's does.
#
# UNVERIFIED beyond this build step: download and checksum exercised
# against the real release assets, no container rebuild.
ARG MISE_VERSION=2026.11.9
RUN set -eu; \
    cd /tmp; \
    case "$(dpkg --print-architecture)" in \
        amd64) MISE_ARCH=x64 ;; \
        arm64) MISE_ARCH=arm64 ;; \
        *) echo "unsupported architecture: $(dpkg --print-architecture)" >&2; exit 1 ;; \
    esac; \
    TARBALL="mise-v${MISE_VERSION}-linux-${MISE_ARCH}.tar.gz"; \
    BASE="https://github.com/jdx/mise/releases/download/v${MISE_VERSION}"; \
    curl -fsSLO "${BASE}/${TARBALL}"; \
    curl -fsSL "${BASE}/SHASUMS256.txt" | grep " \./${TARBALL}\$" | sha256sum -c -; \
    tar xzf "${TARBALL}" mise/bin/mise \
    && mv mise/bin/mise /usr/local/bin/mise \
    && chmod +x /usr/local/bin/mise \
    && rm -rf "/tmp/${TARBALL}" /tmp/mise \
    && mise --version

# herdr-core / `hc` (`support-osc7501-terminal` task 2.3 and
# `add-agent-packages` task 3.4 live `hc ls` observation). Pinned release
# tarball with per-architecture SHA-256 checksums from `latest.json`
# rather than `releases.herdr.dev/core/install.sh` so rebuilds stay
# pinned and verifiable. Only the `herdr-core` binary (symlinked as `hc`)
# is kept.
#
# UNVERIFIED beyond this build step: both `linux-x86_64` and
# `linux-aarch64` tarballs and checksums were downloaded and verified on
# the host, but no container rebuild has executed this block.
ARG HERDR_CORE_VERSION=0.1.23
RUN set -eu; \
    cd /tmp; \
    case "$(dpkg --print-architecture)" in \
        amd64) \
            HC_ARCH=x86_64; \
            HC_SHA256=c2779a183d8dae5183e08a3492b7fcb24e95d5da26386428365a884a9c02066d ;; \
        arm64) \
            HC_ARCH=aarch64; \
            HC_SHA256=7ea2d4a3ed1d5b8b93331f72666aabf6e219dc73c1791a84ab4ff4a6ef93483d ;; \
        *) echo "unsupported architecture: $(dpkg --print-architecture)" >&2; exit 1 ;; \
    esac; \
    TARBALL="herdr-core-linux-${HC_ARCH}.tar.gz"; \
    curl -fsSLO "https://releases.herdr.dev/core/${HERDR_CORE_VERSION}/${TARBALL}"; \
    printf '%s  %s\n' "${HC_SHA256}" "${TARBALL}" | sha256sum -c -; \
    tar xzf "${TARBALL}" herdr-core \
    && mv herdr-core /usr/local/bin/herdr-core \
    && chmod +x /usr/local/bin/herdr-core \
    && ln -s herdr-core /usr/local/bin/hc \
    && rm -f "/tmp/${TARBALL}" \
    && hc --version

# Drop root. Not only lint hygiene: devcroft runs as an unprivileged user, so
# a confinement spike executed as root would be measuring a process that does
# not resemble the one being designed for. The official rust image already
# chmods CARGO_HOME and RUSTUP_HOME a+w, so the toolchain stays usable here.
ARG USERNAME=vscode
ARG USER_UID=1000
ARG USER_GID=$USER_UID
RUN groupadd --gid "$USER_GID" "$USERNAME" \
    && useradd --uid "$USER_UID" --gid "$USER_GID" --create-home --shell /bin/bash "$USERNAME" \
    # Pre-create the Claude config dir owned by the user. A named volume
    # mounted over an existing path inherits that path's contents and
    # ownership on first use, so this avoids needing sudo + chown at runtime
    # just to make the mount writable.
    && mkdir -p "/home/$USERNAME/.claude" \
    && chown -R "$USER_UID:$USER_GID" "/home/$USERNAME"

# Scoped NOPASSWD rule for the one root action a session actually needs —
# starting flox's nix-daemon — rather than a blanket sudo grant. Paired
# with devcontainer.json's postStartCommand, which runs this on every
# container start (not just creation), since the daemon does not persist
# across restarts without an init system to supervise it.
RUN apt-get update && apt-get install -y --no-install-recommends sudo \
    && rm -rf /var/lib/apt/lists/* \
    && echo "$USERNAME ALL=(root) NOPASSWD: /usr/sbin/service nix-daemon *" \
        > /etc/sudoers.d/nix-daemon \
    && chmod 0440 /etc/sudoers.d/nix-daemon

# cgroup v2 delegation for fleet's resource-control work — see the script
# for what `setup` and `enter` do, and devcontainer.json for why it needs
# CAP_SYS_ADMIN. Same posture as the rule above: one root-owned script,
# not a sudo grant. `enter` validates that the pid it moves belongs to the
# invoking user, since the rule lets that user pass any argument.
COPY cgroup-delegate.sh /usr/local/bin/cgroup-delegate
RUN chmod 0755 /usr/local/bin/cgroup-delegate \
    && echo "$USERNAME ALL=(root) NOPASSWD: /usr/local/bin/cgroup-delegate *" \
        > /etc/sudoers.d/cgroup-delegate \
    && chmod 0440 /etc/sudoers.d/cgroup-delegate

USER $USERNAME
