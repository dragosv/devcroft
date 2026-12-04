## ADDED Requirements

### Requirement: Installer options that run code are admitted
`mise.toml` tool options that run code during installation, such as
`postinstall` and `install_env`, and pixi configuration that enables Conda
post-link scripts, SHALL be accepted, because they run under confined
materialization. Options that disable TLS verification, name a credential or
point a path outside the project SHALL still be refused, naming the key.

#### Scenario: postinstall
- **WHEN** a mise tool declares `postinstall`
- **THEN** `up` accepts it and the step runs during confined materialization

#### Scenario: TLS verification disabled
- **WHEN** the project's pixi configuration disables TLS verification
- **THEN** `up` fails at layer `config`, exit code 2, naming the key
