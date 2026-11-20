//! The keeper (task 4.1): the resident spawn server design.md decision 1
//! describes. It never binds its own listener — `up` (task 4.2) creates
//! the socket before sandbox restriction and hands it to the keeper via
//! fd inheritance (CLAUDE.md's listener-before-restriction ordering,
//! proven by the task 1.1/1.2 spike) — so `Keeper::new` only ever takes an
//! already-bound `UnixListener`.
//!
//! One OS thread per connection/session. MVP's session counts (a handful
//! of interactive shells and one-shot execs per sandbox) do not warrant an
//! async runtime, and no async executor crate is vendored in this
//! workspace to use one anyway.

pub(crate) mod connection;
pub(crate) mod environment;
mod registry;

/// Visible beyond `keeper` (task 6.3): the ssh server's channel handling
/// reuses the exact same pty allocation and spawn primitives the control
/// socket's own `connection.rs` uses, so an `exec`/`shell` session behaves
/// identically regardless of which transport it arrived over.
pub(crate) mod pty;
pub(crate) mod session;

pub mod protocol;

/// Re-exported because `services::SHUTDOWN_TIMEOUT_SECS` is defined
/// relative to it and the binary's shutdown handler uses it directly —
/// the relationship (process-compose reaps its children before devcroft
/// reaps process-compose) only holds if there is exactly one number.
pub use connection::DEFAULT_GRACE_PERIOD;
pub use protocol::{
    ExitStatus, Frame, PtySize, QueryResult, SessionSignal, SessionSummary, SpawnRequest,
};
pub use registry::{Registry, SessionInfo};
pub use session::{
    EnvOverlay, LocalSessionBackend, SessionBackend, set_activation_env, set_protected_env_vars,
};

use std::io;
use std::os::unix::net::UnixListener;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

/// Upper bound on simultaneous accepted connections handled by [`Keeper`].
/// Connections beyond this cap receive a deterministic [`Frame::SpawnErr`]
/// and close immediately on the accept loop without spawning a thread.
pub const MAX_ACTIVE_CONNECTIONS: usize = 16;

pub(crate) struct ConnectionSlot(Arc<AtomicUsize>);

impl ConnectionSlot {
    pub(crate) fn try_acquire(active: &Arc<AtomicUsize>) -> Option<Self> {
        active
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |current| {
                (current < MAX_ACTIVE_CONNECTIONS).then_some(current + 1)
            })
            .ok()
            .map(|_| Self(Arc::clone(active)))
    }
}

impl Drop for ConnectionSlot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

pub struct Keeper {
    listener: UnixListener,
    registry: Arc<Registry>,
    started: Instant,
    backend: Arc<dyn SessionBackend>,
    active: Arc<AtomicUsize>,
}

impl Keeper {
    /// `backend` decides how a session actually spawns: [`LocalSessionBackend`]
    /// for the `process` tier (today's fork/exec), or a hardened backend's
    /// own implementation (e.g. `runsc exec`) for the `hardened` tier —
    /// everything else about the keeper is identical either way.
    pub fn new(listener: UnixListener, backend: Arc<dyn SessionBackend>) -> Self {
        Self {
            listener,
            registry: Arc::new(Registry::new()),
            started: Instant::now(),
            backend,
            active: Arc::new(AtomicUsize::new(0)),
        }
    }

    /// The live session registry, e.g. for `status`/`ps` (task 4.3) to
    /// read from a handle shared with the accept loop.
    pub fn registry(&self) -> &Arc<Registry> {
        &self.registry
    }

    /// Serves forever: one accepted connection is either a `Query` (task
    /// 4.3's `status`/`ps`, answered directly) or a session, start to
    /// reap, handled entirely on its own thread (connection.rs). Only
    /// returns if `accept` itself fails.
    pub fn serve(&self) -> io::Result<()> {
        loop {
            let (mut stream, _) = self.listener.accept()?;
            let Some(slot) = ConnectionSlot::try_acquire(&self.active) else {
                let _ = stream.set_write_timeout(Some(Duration::from_millis(200)));
                let _ = protocol::write_frame(
                    &mut stream,
                    &Frame::SpawnErr {
                        message: "keeper connection limit exceeded".to_string(),
                    },
                );
                continue;
            };
            let registry = Arc::clone(&self.registry);
            let started = self.started;
            let backend = Arc::clone(&self.backend);
            thread::spawn(move || {
                let _slot = slot;
                connection::handle(stream, registry, started, backend);
            });
        }
    }
}
