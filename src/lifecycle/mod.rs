//! The `lifecycle` capability (tasks 4.2/4.3): the supervisor half of
//! design.md decision 1. `up` performs the fixed sequence — create the
//! listener, resolve the environment, compile the policy, spawn the
//! keeper under nono, wait for it to come up — while `down`/`rm` tear it
//! back down with the grace-period termination the lifecycle spec
//! requires. `status`/`logs`/`ps` are read-only views over the same state.

/// `pub` because the keeper binary runs them now, not `up`
/// (`fix-service-hook-ordering`): the keeper is a separate crate target
/// and reaches this through the library like any other consumer.
pub(crate) mod attribution;
pub mod hooks;
// `pub(crate)`: the artifact providers run their installers through it.
// Unused by a default build until they do (`add-confined-materialization`
// 2.1 and 3.1); the test seam uses it meanwhile.
pub(crate) mod materialize;
mod plan;
pub mod ports;
mod state;
// `down`'s search for what a sandbox left outside its process groups.
mod stray;
// `pub(crate)` for the same reason `up` is: `test_support` re-exports one
// seam function out of it under the `test-support` feature.
pub(crate) mod status;
mod terminate;
// `pub(crate)` so the crate root can name the path; the module is still not
// public API. `test_support` re-exports the single seam function out of it
// under the `test-support` feature, and nothing else in here is reachable
// from outside the crate.
pub(crate) mod up;

pub use hooks::HookError;
pub use materialize::{
    ENTRY as MATERIALIZE_ENTRY, Installer, REQUEST_ENV as MATERIALIZE_REQUEST_ENV,
};
pub use plan::{
    DeclaredPlan, PlanAction, PlanRefusal, PlannedAgent, PlannedBroker, PlannedCredential,
    RecordedPlan, UpPlan, plan_up,
};
pub(crate) use state::recorded_artifact_objects;
pub use state::{
    AgentMetaState, Allocation, Health, KEEPER_PROTOCOL_VERSION, Liveness, Meta, RecordedAgent,
    ServicePortBinding, StatePaths, ToolsRecord, client_key_paths, data_dir, fleet_state_dir,
    health, list_recorded_sandboxes, list_recorded_sandboxes_in, liveness, policy_digest,
    read_meta, required_keeper_protocol,
};
pub use status::{
    AllocationDto, BaseRuntimeDto, BrewKegDto, BrokerRefDto, DegradedCapabilityDto,
    DesiredManifestInput, DesiredStatus, EndpointDto, HostRuntimeEntryDto, KEEPER_QUERY_TIMEOUT,
    KeeperStatus, LogSnapshot, LogsError, MAX_LOG_READ_BYTES, MAX_PARTIAL_LINE_BYTES, NextStep,
    NotAppliedDto, ObservedAgentDrift, ObservedAttention, ObservedDrift, ObservedKeeper,
    ObservedManifestDrift, ObservedPins, ObservedServiceDto, ObservedServices, ObservedStatus,
    PinEntryDto, RecordedAgentDto, RecordedBrewDto, RecordedStatus, RecordedToolsDto,
    STATUS_SCHEMA_VERSION, SandboxStatus, SandboxSummary, StatusError, StatusView, WaitOutcome,
    WaitSummary, escape_terminal_controls, evaluate_wait_outcome, follow_logs,
    line_attributed_to_service, logs, logs_bytes, logs_service_snapshot, logs_snapshot, ps,
    recommend_next_steps, status, status_view, wait_for_services_with,
};
pub use terminate::{GRACE_PERIOD, TerminateError, down, rm};
pub(crate) use up::is_keeper_internal;
pub use up::{
    ACTIVATION_FD_ENV, ACTIVATION_OVERLAY_ENV, KeeperEnv, UpAgentOptions, UpError, UpOptions,
    UpOutcome, ssh_key_pipe, up,
};
// `pub(crate)`, not part of the public surface: `crate::proxy::spawn` and
// the fleet need the same fd inheritance `spawn_keeper` uses for the
// control/SSH sockets (`pass_fds`), and re-exporting through here is what
// makes `up`'s private submodule path reachable from outside `lifecycle`
// at all, since the `up` module segment itself is private.
pub(crate) use up::pass_fds;
#[cfg(target_os = "linux")]
pub(crate) use up::{apply_manifest_env, keeper_answers, keeper_failure_reason};
