## ADDED Requirements

### Requirement: Default session locale
The system SHALL set `LANG=C.UTF-8` in the environment of every session, hook
and service when the resolved environment (provider resolution plus `[env]
vars` and `[env] forward`) sets neither `LANG` nor `LC_ALL`, and `C.UTF-8`
loads in that environment. The value SHALL be resolved once at `up` and
SHALL NOT depend on the environment of the process that ran `up`. The
default SHALL set `LANG` only.

#### Scenario: Default applied
- **WHEN** a sandbox whose provider and manifest set no locale variable is brought up and `C.UTF-8` loads in its environment
- **THEN** `devcroft exec -- printenv LANG` prints `C.UTF-8`

#### Scenario: Host locale not inherited
- **WHEN** `up` runs from a shell with `LANG=ro_RO.UTF-8` and the manifest neither sets nor forwards `LANG`
- **THEN** sessions see `LANG=C.UTF-8`, not the host's value

#### Scenario: Provider value kept
- **WHEN** the provider's resolved environment sets `LANG`
- **THEN** sessions see the provider's value, unchecked, and the default is not applied

### Requirement: Default fallback is surfaced
When `C.UTF-8` does not load in the environment, or the environment's C
library cannot be identified, the system SHALL leave `LANG` unset, `up` SHALL
succeed, and `up` SHALL print exactly one warning that names the session
locale, the reason and the fallback.

#### Scenario: Old glibc without a locale archive
- **WHEN** the environment's programs load glibc older than 2.35 and no locale archive or `LOCPATH` the session sees defines `C.UTF-8`
- **THEN** `up` succeeds, sessions have no `LANG`, and exactly one warning names the glibc version and states that sessions start in the C locale

### Requirement: Manifest locale is checked at up
A locale value the manifest supplies — `LANG`, `LC_ALL` or any `LC_*`
category in `[env] vars`, or forwarded from the host by `[env] forward` —
SHALL replace the default, and `up` SHALL refuse it at layer `config` with
exit code 2 when it does not load in the environment, naming the variable,
the value, its source and the reason. `C` and `POSIX` SHALL always be
accepted. When the environment's C library cannot be identified, the value
SHALL be accepted with the one warning of "Default fallback is surfaced".

#### Scenario: Override that loads
- **WHEN** on macOS the manifest sets `vars = { LANG = "ro_RO.UTF-8" }`
- **THEN** `up` succeeds and sessions see `LANG=ro_RO.UTF-8`

#### Scenario: Override that does not load
- **WHEN** the manifest sets `vars = { LANG = "xx_YY.UTF-8" }`
- **THEN** `up` fails with exit code 2 at layer `config`, naming `LANG`, `xx_YY.UTF-8` and `manifest:env.vars.LANG`

#### Scenario: Forwarded host value that does not load
- **WHEN** the manifest sets `forward = ["LANG"]` and the host's `LANG` names a locale the environment does not provide
- **THEN** `up` fails with exit code 2 at layer `config`, naming the value as the host's, forwarded by `manifest:env.forward`

### Requirement: SSH does not carry the client's locale
The SSH server SHALL refuse `LANG` and `LC_*` in a client's `env` request
and SHALL continue to accept `TERM`. A session started over SSH SHALL see the
locale resolved at `up`.

#### Scenario: OpenSSH client sends its LANG
- **WHEN** an OpenSSH client configured with `SendEnv LANG LC_*` and `LANG=de_DE.UTF-8` opens a shell on `<name>.devcroft`
- **THEN** the session sees the locale resolved at `up`, and the connection succeeds

### Requirement: Session locale is inspectable
The system SHALL record the resolved session locale, its source (`default`,
`manifest:env.vars.<VAR>`, `manifest:env.forward`, `provider:<name>`) or its
absence with the fallback reason, and `status` and `doctor` SHALL show it. A
sandbox brought up before this was recorded SHALL show it as not recorded.

#### Scenario: Status shows the default
- **WHEN** a sandbox started with the default runs `devcroft status`
- **THEN** the output includes `locale: C.UTF-8 (default)`

#### Scenario: Status shows the fallback
- **WHEN** a sandbox started with the fallback runs `devcroft status`
- **THEN** the output includes `locale: none` and the reason the warning gave
