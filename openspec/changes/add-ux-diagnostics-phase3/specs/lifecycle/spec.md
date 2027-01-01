## ADDED Requirements

### Requirement: Persist resolved network topology and service-port bindings in Meta
`up` SHALL record `network_isolated: Option<bool>`, `declared_ports: Vec<u16>`,
and `service_port_bindings: Vec<ServicePortBinding>` in `Meta` once network
isolation and port allocation are decided. Legacy `Meta` records missing these
fields SHALL deserialize cleanly with `network_isolated = None` and empty lists.

#### Scenario: Legacy Meta deserializes without topology fields
- **WHEN** `read_meta` loads a `meta.json` that predates `network_isolated`, `declared_ports`, and `service_port_bindings`
- **THEN** deserialization succeeds with `network_isolated == None` and empty vectors
