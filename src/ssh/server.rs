//! The embedded SSH server itself (ssh spec's "Embedded server inside the
//! boundary" requirement, task 6.1, and "SSH feature coverage for
//! editors", task 6.3): publickey auth against the single devcroft client
//! key, ephemeral host keys, unix socket only, and channels — exec,
//! pty/shell with resize and an env allowlist, exit status, the `sftp`
//! subsystem, and `-L` direct-tcpip forwarding.
//!
//! Channel handling reuses `keeper::session::spawn` — the exact primitive
//! `keeper::connection` uses for the control socket — so an `exec`/`shell`
//! session behaves identically no matter which transport it arrived over.
//! Every session starts in the keeper's own cwd, which is the project
//! root (`up` never changes directory again after `nono wrap` execs into
//! it), matching the "workspace opens at project root" scenario without
//! needing any explicit cwd negotiation over the wire — SSH doesn't carry
//! one.
//!
//! Direct-tcpip forwarding does its own policy check: none. It just tries
//! to connect, and lets the sandbox's own network restriction (already
//! applied to this whole process, same as every other syscall the keeper
//! makes) reject it if the target isn't allowed — the same posture
//! `ssh::sftp` takes with the filesystem.

use std::collections::HashMap;
use std::fs::File;
use std::future::Future;
use std::io::{Read, Write};
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::{io, thread};

use russh::keys::PrivateKey;
use russh::keys::ssh_key::PublicKey;
use russh::server::{self, Auth, ChannelOpenHandle, Config, Handler, Msg, Server as _, Session};
use russh::{Channel, ChannelId, ChannelOpenFailure, Pty};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

use crate::keeper::connection::{DEFAULT_GRACE_PERIOD, to_exit_status};
use crate::keeper::protocol::{ExitStatus, PtySize, SpawnRequest};
use crate::keeper::session::SessionBackend;
use crate::keeper::{pty, session};

/// The remote shell for `shell_request`. SSH carries no `$SHELL`-
/// equivalent (there's no user-account system here to look one up from
/// either). Bare `"sh"`, resolved by `PATH` inside the keeper's own
/// environment — matching `exec_request` just below, which already used
/// the bare form, and `exec.rs`'s client-side `shell()` fallback (own-
/// policy-baseline): an absolute `/bin/sh` is a host path, and is never
/// reachable once `GROUPS_EXCLUDE` declines host toolchain access,
/// regardless of what the project's provider closure supplies.
const LOGIN_SHELL: &str = "sh";

/// The shell to start a session with: the absolute path `up` resolved out
/// of this sandbox's own closure (`crate::shell`), handed over as
/// `DEVCROFT_SHELL`.
///
/// The bare-name fallback is for a keeper spawned without it — the unit
/// tests here, and a sandbox whose `up` predates this — and is the
/// behaviour this replaced: correct only when the project's closure
/// happens to supply `sh`, and otherwise resolving to a host path the
/// policy denies. Real sessions always get the absolute form, which is
/// what makes `devcroft ssh` work against a closure that declares no
/// shell of its own.
fn session_shell() -> String {
    std::env::var("DEVCROFT_SHELL").unwrap_or_else(|_| LOGIN_SHELL.to_string())
}

/// Env vars accepted from the client's `env_request` (ssh spec: "env
/// passthrough of an allowlist (TERM)"). Anything else is refused outright —
/// a client that wants more has no way to get it, which is the point of an
/// allowlist.
///
/// **Not `LANG` or `LC_*`** (`add-session-locale` D6): OpenSSH on macOS
/// sends the host's by default (`SendEnv LANG LC_*`), which would override
/// the locale `up` resolved and checked with one the sandbox may not load.
/// A project that wants the host's says `[env] forward = ["LANG"]`.
fn env_allowed(name: &str) -> bool {
    name == "TERM"
}

/// Accumulated per-channel request state (`pty_request`/`env_request`)
/// that isn't acted on until `exec_request`/`shell_request` actually
/// spawns something — SSH sends these as separate, ordered requests on
/// the same channel before the one that matters.
#[derive(Default)]
struct PendingChannel {
    pty: Option<PtySize>,
    env: std::collections::BTreeMap<String, String>,
}

/// A channel with a spawned session behind it: enough to forward `data()`
/// to its stdin, `window_change_request` to its pty, and to terminate it
/// on `channel_close`.
struct ActiveSession {
    stdin: Option<Box<dyn Write + Send>>,
    resize_handle: Option<File>,
    _cleanup: SessionCleanup,
}

enum SessionEvent {
    OutputClosed,
    Cancel,
}

/// Channel removal and whole-connection loss both drop this guard. Signals
/// belong to the worker that owns the child, never a delayed raw PID callback:
/// it keeps the group leader unreaped until its last signal, preventing PID
/// reuse from redirecting cleanup into an unrelated session.
struct SessionCleanup(std::sync::mpsc::Sender<SessionEvent>);

impl Drop for SessionCleanup {
    fn drop(&mut self) {
        let _ = self.0.send(SessionEvent::Cancel);
    }
}

struct SshServer {
    authorized_key: Arc<PublicKey>,
    /// How sessions this connection spawns actually come into being —
    /// [`session::LocalSessionBackend`] for the `process` tier, or a
    /// backend's own implementation. One backend exists today; the trait
    /// is kept so a second is an addition rather than a re-architecture
    /// (`remove-gvisor-backend`, G5). See [`session::SessionBackend`].
    backend: Arc<dyn SessionBackend>,
    /// Only populated for channels that might still need the raw
    /// `Channel<Msg>` itself — currently just `sftp`'s `into_stream()`;
    /// exec/shell/direct-tcpip channels never need to be looked back up
    /// here, since all their I/O flows through `Handler::data`/`Session`
    /// instead. Per-connection: `new_client` (below) builds a fresh,
    /// empty-mapped `SshServer` for every connection rather than deriving
    /// `Clone` — `Channel<Msg>` itself isn't `Clone`, and there would be
    /// nothing to usefully share across connections in these maps anyway.
    channels: HashMap<ChannelId, Channel<Msg>>,
    pending: HashMap<ChannelId, PendingChannel>,
    active: HashMap<ChannelId, ActiveSession>,
    /// Explicit opt-in for the isolated microVM API probe. Normal keepers
    /// pass None. Only this exact guest-loopback listener may be requested;
    /// the trusted SSH client chooses its fixed host-side destination.
    remote_forward_port: Option<u16>,
    remote_forward: Option<RemoteForwardTask>,
}

struct RemoteForwardTask(tokio::task::JoinHandle<()>);

impl Drop for RemoteForwardTask {
    fn drop(&mut self) {
        self.0.abort();
    }
}

impl SshServer {
    fn new(authorized_key: PublicKey, backend: Arc<dyn SessionBackend>) -> Self {
        SshServer {
            authorized_key: Arc::new(authorized_key),
            backend,
            channels: HashMap::new(),
            pending: HashMap::new(),
            active: HashMap::new(),
            remote_forward_port: None,
            remote_forward: None,
        }
    }

    /// Spawns `cmd`/`args` (piped, or pty-backed if a `pty_request`
    /// already landed on this channel) with the accumulated allowlisted
    /// env, and wires up the background relay that forwards its output
    /// and exit status back over the channel. Shared by `exec_request`
    /// (a `sh -c <command>`) and `shell_request` (the login shell).
    async fn start_session(
        &mut self,
        channel_id: ChannelId,
        cmd: &str,
        args: Vec<String>,
        session: &mut Session,
    ) -> Result<(), russh::Error> {
        let pending = self.pending.remove(&channel_id).unwrap_or_default();
        let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/"));
        let req = SpawnRequest {
            cmd: cmd.to_string(),
            args,
            cwd: cwd.to_string_lossy().into_owned(),
            env: pending.env,
            unset_env: Vec::new(),
            temp_env: Vec::new(),
            pty: pending.pty,
        };

        let mut spawned = match self.backend.spawn(&req) {
            Ok(s) => s,
            Err(_) => {
                session.channel_failure(channel_id)?;
                return Ok(());
            }
        };
        // Register cleanup even if sending the acknowledgement fails after the
        // child has already been spawned.
        let acknowledged = session.channel_success(channel_id);
        let stdin = spawned.stdin.take();
        let resize_handle = spawned.resize_handle.take();
        let cleanup = relay_session_to_channel(channel_id, spawned, session.handle());

        self.active.insert(
            channel_id,
            ActiveSession {
                stdin,
                resize_handle,
                _cleanup: cleanup,
            },
        );
        acknowledged?;
        Ok(())
    }
}

/// Pumps a spawned session's stdout/stderr/exit onto its ssh channel.
/// Stdout/stderr are read synchronously on their own OS threads (mirroring
/// `keeper::connection`'s pump threads — this is the exact same "child
/// process I/O is blocking" reality, just relayed to a different
/// transport) and funneled through a `tokio` mpsc channel a spawned async
/// task drains into `Handle::data`/`extended_data` calls. The exit-status
/// thread joins the stdout/stderr threads *before* sending `Exit`, so —
/// same guarantee `connection.rs` gives the control socket — the client
/// never sees the exit status race ahead of buffered output still in
/// flight.
fn relay_session_to_channel(
    channel_id: ChannelId,
    spawned: session::SpawnedSession,
    handle: server::Handle,
) -> SessionCleanup {
    enum Event {
        Stdout(Vec<u8>),
        Stderr(Vec<u8>),
        Exit(ExitStatus),
    }

    let (tx, mut rx) = tokio::sync::mpsc::channel::<Event>(64);
    let (cleanup_tx, cleanup_rx) = std::sync::mpsc::channel();

    let stdout_handle = {
        let tx = tx.clone();
        let cleanup_tx = cleanup_tx.clone();
        let mut out = spawned.stdout;
        thread::spawn(move || {
            pump(&mut out, |bytes| tx.blocking_send(Event::Stdout(bytes)));
            let _ = cleanup_tx.send(SessionEvent::OutputClosed);
        })
    };
    let output_streams = 1 + usize::from(spawned.stderr.is_some());
    let stderr_handle = spawned.stderr.map(|mut err| {
        let tx = tx.clone();
        let cleanup_tx = cleanup_tx.clone();
        thread::spawn(move || {
            pump(&mut err, |bytes| tx.blocking_send(Event::Stderr(bytes)));
            let _ = cleanup_tx.send(SessionEvent::OutputClosed);
        })
    });
    {
        let tx = tx.clone();
        let mut child = spawned.child;
        let pgid = spawned.pgid;
        thread::spawn(move || {
            let mut closed = 0;
            let status = loop {
                // Until output drains, retain the child even if it exits: its
                // PID reserves the group while descendants still hold pipes.
                let event = if closed == output_streams {
                    match child.try_wait() {
                        Ok(Some(status)) => break Ok(status),
                        Err(error) => break Err(error),
                        Ok(None) => {}
                    }
                    match cleanup_rx.recv_timeout(std::time::Duration::from_millis(20)) {
                        Ok(event) => event,
                        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
                        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                            SessionEvent::Cancel
                        }
                    }
                } else {
                    cleanup_rx.recv().unwrap_or(SessionEvent::Cancel)
                };
                match event {
                    SessionEvent::OutputClosed => closed += 1,
                    SessionEvent::Cancel => {
                        unsafe {
                            libc::kill(-pgid, libc::SIGTERM);
                        }
                        thread::sleep(DEFAULT_GRACE_PERIOD);
                        // Do not reap the leader during the grace period: the
                        // group identity must remain reserved until this call.
                        unsafe {
                            libc::kill(-pgid, libc::SIGKILL);
                        }
                        break child.wait();
                    }
                }
            };
            let _ = stdout_handle.join();
            if let Some(h) = stderr_handle {
                let _ = h.join();
            }
            let status = to_exit_status(status);
            let _ = tx.blocking_send(Event::Exit(status));
        });
    }
    drop(tx);

    let relay_cleanup = cleanup_tx.clone();
    tokio::spawn(async move {
        while let Some(event) = rx.recv().await {
            match event {
                Event::Stdout(bytes) => {
                    if handle.data(channel_id, bytes).await.is_err() {
                        let _ = relay_cleanup.send(SessionEvent::Cancel);
                        break;
                    }
                }
                // Extended data type 1 is stderr (RFC4254 5.2).
                Event::Stderr(bytes) => {
                    if handle.extended_data(channel_id, 1, bytes).await.is_err() {
                        let _ = relay_cleanup.send(SessionEvent::Cancel);
                        break;
                    }
                }
                Event::Exit(status) => {
                    let code = status
                        .code
                        .unwrap_or_else(|| status.signal.map(|s| 128 + s).unwrap_or(1))
                        as u32;
                    let _ = handle.exit_status_request(channel_id, code).await;
                }
            }
        }
        let _ = handle.eof(channel_id).await;
        let _ = handle.close(channel_id).await;
    });
    SessionCleanup(cleanup_tx)
}

/// A blocking read loop shared by the stdout/stderr pump threads above.
/// EIO is a pty's own EOF-once-the-slave-closes quirk (same tolerance
/// `keeper::connection::pump` needs for the same reason).
fn pump<E>(reader: &mut dyn Read, mut send: impl FnMut(Vec<u8>) -> Result<(), E>) {
    let mut buf = [0u8; 8192];
    loop {
        match reader.read(&mut buf) {
            Ok(0) => return,
            Err(e) if e.raw_os_error() == Some(libc::EIO) => return,
            Err(_) => return,
            Ok(n) => {
                if send(buf[..n].to_vec()).is_err() {
                    return;
                }
            }
        }
    }
}

/// Wraps a channel stream so that a read-side EOF sends the channel's
/// exit-status *before* that EOF is allowed to propagate — the `sftp`
/// subsystem's missing completion signal (see `subsystem_request`'s doc
/// comment for why this exists). EOF is the right trigger: it arrives
/// strictly after every prior write has been flushed, because
/// `russh_sftp`'s own request loop reads the next request only once the
/// previous response is fully written.
///
/// The withholding is the load-bearing part, and it is why this is a
/// state machine rather than a `tokio::spawn`. Spawning loses a race it
/// cannot win: `russh_sftp::server::run`'s loop ends the moment it sees
/// EOF, dropping the stream and with it the channel, and a dropped russh
/// channel sends `close`. A client that already received `close` will
/// never accept a later `exit-status`. Observed directly against a real
/// `scp` before this changed — `debug2: channel 0: rcvd close` with no
/// exit-status ahead of it, and `debug1: Exit status -1` at the end, so
/// `scp` exited non-zero despite a byte-perfect transfer. Holding the EOF
/// back until the send resolves keeps the stream (and channel) alive
/// across it, which puts `exit-status` ahead of the drop's `close` by
/// construction instead of by timing.
struct NotifyOnEof<S> {
    inner: S,
    on_eof: EofState,
}

/// `Sending` owns the in-flight `exit-status` request. It is polled from
/// `poll_read` rather than awaited elsewhere so the future stays inside
/// the borrow that keeps the channel open.
enum EofState {
    Pending(ChannelId, server::Handle),
    Sending(Pin<Box<dyn Future<Output = ()> + Send>>),
    Done,
}

impl<S: AsyncRead + Unpin> AsyncRead for NotifyOnEof<S> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();

        // Resume a send begun by an earlier poll that returned Pending;
        // the real read below must not run again once EOF was observed.
        if let EofState::Sending(fut) = &mut this.on_eof {
            return match fut.as_mut().poll(cx) {
                Poll::Pending => Poll::Pending,
                Poll::Ready(()) => {
                    this.on_eof = EofState::Done;
                    Poll::Ready(Ok(()))
                }
            };
        }

        let before = buf.filled().len();
        let poll = Pin::new(&mut this.inner).poll_read(cx, buf);
        if let Poll::Ready(Ok(())) = &poll
            && buf.filled().len() == before
            && let EofState::Pending(channel, handle) =
                std::mem::replace(&mut this.on_eof, EofState::Done)
        {
            // `eof` too, but never `close`: letting the stream's own drop
            // close the channel keeps a single owner of that decision, and
            // it necessarily runs after this future has resolved.
            let mut fut: Pin<Box<dyn Future<Output = ()> + Send>> = Box::pin(async move {
                let _ = handle.exit_status_request(channel, 0).await;
                let _ = handle.eof(channel).await;
            });
            return match fut.as_mut().poll(cx) {
                Poll::Pending => {
                    this.on_eof = EofState::Sending(fut);
                    Poll::Pending
                }
                Poll::Ready(()) => Poll::Ready(Ok(())),
            };
        }
        poll
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for NotifyOnEof<S> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.get_mut().inner).poll_write(cx, buf)
    }
    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_flush(cx)
    }
    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_shutdown(cx)
    }
}

impl server::Server for SshServer {
    type Handler = Self;

    fn new_client(&mut self, _peer_addr: Option<std::net::SocketAddr>) -> Self::Handler {
        SshServer {
            authorized_key: Arc::clone(&self.authorized_key),
            backend: Arc::clone(&self.backend),
            channels: HashMap::new(),
            pending: HashMap::new(),
            active: HashMap::new(),
            remote_forward_port: self.remote_forward_port,
            remote_forward: None,
        }
    }
}

impl Handler for SshServer {
    type Error = russh::Error;

    async fn tcpip_forward(
        &mut self,
        address: &str,
        port: &mut u32,
        session: &mut Session,
    ) -> Result<bool, Self::Error> {
        if address != "127.0.0.1"
            || self.remote_forward_port.map(u32::from) != Some(*port)
            || self.remote_forward.is_some()
        {
            return Ok(false);
        }
        let Ok(listener) = tokio::net::TcpListener::bind(("127.0.0.1", *port as u16)).await else {
            return Ok(false);
        };
        let port = *port;
        let handle = session.handle();
        self.remote_forward = Some(RemoteForwardTask(tokio::spawn(async move {
            // The JoinSet drops/aborts every relay when this listener is
            // cancelled or its authenticated SSH connection disappears.
            let mut relays = tokio::task::JoinSet::new();
            loop {
                tokio::select! {
                    _ = relays.join_next(), if !relays.is_empty() => {},
                    accepted = listener.accept(), if relays.len() < 16 => {
                        let Ok((mut stream, peer)) = accepted else { break };
                        let handle = handle.clone();
                        relays.spawn(async move {
                            let open = handle.channel_open_forwarded_tcpip(
                                "127.0.0.1", port, peer.ip().to_string(), u32::from(peer.port()));
                            if let Ok(Ok(channel)) = tokio::time::timeout(std::time::Duration::from_secs(10), open).await {
                                let mut channel = channel.into_stream();
                                let _ = tokio::time::timeout(std::time::Duration::from_secs(120),
                                    tokio::io::copy_bidirectional(&mut stream, &mut channel)).await;
                            }
                        });
                    }
                }
            }
        })));
        Ok(true)
    }

    async fn cancel_tcpip_forward(
        &mut self,
        address: &str,
        port: u32,
        _session: &mut Session,
    ) -> Result<bool, Self::Error> {
        if address == "127.0.0.1" && self.remote_forward_port.map(u32::from) == Some(port) {
            return Ok(self.remote_forward.take().is_some());
        }
        Ok(false)
    }

    /// The ssh spec's whole authentication model: one recognized
    /// identity (the devcroft client keypair, `ssh::ensure_client_keypair`),
    /// checked by exact match — no username is meaningful here (the
    /// generated `ssh-config` block never sets one), since the socket's
    /// own filesystem permissions are the real access boundary and this
    /// exists only for protocol compatibility with editors/clients.
    async fn auth_publickey(
        &mut self,
        _user: &str,
        public_key: &PublicKey,
    ) -> Result<Auth, Self::Error> {
        // OpenSSH file comments are labels, absent from the wire key blob.
        // Comparing the whole struct rejects a correctly signed identity when
        // its authorized .pub file has a comment (ssh-keygen's usual output).
        if public_key.key_data() == self.authorized_key.key_data() {
            Ok(Auth::Accept)
        } else {
            Ok(Auth::reject())
        }
    }

    async fn channel_open_session(
        &mut self,
        channel: Channel<Msg>,
        reply: ChannelOpenHandle,
        _session: &mut Session,
    ) -> Result<(), Self::Error> {
        self.channels.insert(channel.id(), channel);
        reply.accept().await;
        Ok(())
    }

    async fn pty_request(
        &mut self,
        channel: ChannelId,
        _term: &str,
        col_width: u32,
        row_height: u32,
        _pix_width: u32,
        _pix_height: u32,
        _modes: &[(Pty, u32)],
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        self.pending.entry(channel).or_default().pty = Some(PtySize {
            rows: row_height as u16,
            cols: col_width as u16,
        });
        session.channel_success(channel)?;
        Ok(())
    }

    async fn env_request(
        &mut self,
        channel: ChannelId,
        variable_name: &str,
        variable_value: &str,
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        if env_allowed(variable_name) {
            self.pending
                .entry(channel)
                .or_default()
                .env
                .insert(variable_name.to_string(), variable_value.to_string());
            session.channel_success(channel)?;
        } else {
            session.channel_failure(channel)?;
        }
        Ok(())
    }

    async fn shell_request(
        &mut self,
        channel: ChannelId,
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        self.start_session(channel, &session_shell(), Vec::new(), session)
            .await
    }

    /// SSH exec commands are shell command strings (what `git`, `rsync`,
    /// and legacy `scp -t`/`-f` all send), not argv arrays — run through
    /// `sh -c`, the same interpretation any real sshd gives them.
    async fn exec_request(
        &mut self,
        channel: ChannelId,
        data: &[u8],
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        let command = String::from_utf8_lossy(data).into_owned();
        self.start_session(
            channel,
            &session_shell(),
            vec!["-c".to_string(), command],
            session,
        )
        .await
    }

    async fn window_change_request(
        &mut self,
        channel: ChannelId,
        col_width: u32,
        row_height: u32,
        _pix_width: u32,
        _pix_height: u32,
        _session: &mut Session,
    ) -> Result<(), Self::Error> {
        if let Some(active) = self.active.get(&channel)
            && let Some(master) = active.resize_handle.as_ref()
        {
            let _ = pty::resize(
                master,
                &PtySize {
                    rows: row_height as u16,
                    cols: col_width as u16,
                },
            );
        }
        Ok(())
    }

    async fn data(
        &mut self,
        channel: ChannelId,
        data: &[u8],
        _session: &mut Session,
    ) -> Result<(), Self::Error> {
        if let Some(active) = self.active.get_mut(&channel)
            && let Some(stdin) = active.stdin.as_mut()
            && stdin.write_all(data).is_err()
        {
            active.stdin = None;
        }
        Ok(())
    }

    async fn channel_eof(
        &mut self,
        channel: ChannelId,
        _session: &mut Session,
    ) -> Result<(), Self::Error> {
        if let Some(active) = self.active.get_mut(&channel) {
            active.stdin = None;
        }
        Ok(())
    }

    /// Dropping the channel guard requests the same bounded cleanup that
    /// dropping the whole connection does. Stdin EOF alone remains a half-close.
    async fn channel_close(
        &mut self,
        channel: ChannelId,
        _session: &mut Session,
    ) -> Result<(), Self::Error> {
        self.channels.remove(&channel);
        self.pending.remove(&channel);
        self.active.remove(&channel);
        Ok(())
    }

    async fn subsystem_request(
        &mut self,
        channel: ChannelId,
        name: &str,
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        if name == "sftp"
            && let Some(raw_channel) = self.channels.remove(&channel)
        {
            session.channel_success(channel)?;
            // `russh_sftp::server::run` spawns its *own* background task
            // and returns immediately — it does not wait for the sftp
            // session to actually finish, and never sends an exit-status
            // or closes the channel itself either way. Sending those
            // right after `.await` "returns" races the real work: an
            // earlier version of this code did exactly that, and a real
            // `scp` (SFTP by default on OpenSSH 9+) reported "Connection
            // closed" because the channel got closed out from under an
            // in-flight transfer. `NotifyOnEof` gives a real completion
            // signal instead: it fires when the wrapped stream's read
            // side hits EOF, which is exactly when `russh_sftp`'s own
            // request loop is about to end — and by construction, after
            // every prior response was already flushed. It also withholds
            // that EOF until the exit-status has been sent, which is what
            // makes a real `scp` (unlike `sftp`, which never needed it)
            // report success; see `NotifyOnEof`'s own doc comment.
            let stream = NotifyOnEof {
                inner: raw_channel.into_stream(),
                on_eof: EofState::Pending(channel, session.handle()),
            };
            tokio::spawn(async move {
                russh_sftp::server::run(stream, super::sftp::FsHandler::default()).await;
            });
        } else {
            session.channel_failure(channel)?;
        }
        Ok(())
    }

    /// `-L` local forwarding (ssh spec): no policy check of its own here
    /// — see the module doc — just try to connect, and let the sandbox's
    /// own network restriction reject it if the target isn't allowed.
    async fn channel_open_direct_tcpip(
        &mut self,
        channel: Channel<Msg>,
        host_to_connect: &str,
        port_to_connect: u32,
        _originator_address: &str,
        _originator_port: u32,
        reply: ChannelOpenHandle,
        _session: &mut Session,
    ) -> Result<(), Self::Error> {
        match tokio::net::TcpStream::connect((host_to_connect, port_to_connect as u16)).await {
            Ok(mut target) => {
                reply.accept().await;
                tokio::spawn(async move {
                    let mut stream = channel.into_stream();
                    let _ = tokio::io::copy_bidirectional(&mut stream, &mut target).await;
                });
            }
            Err(_) => {
                reply.reject(ChannelOpenFailure::ConnectFailed).await;
            }
        }
        Ok(())
    }
}

/// Accepts connections on `listener` until it errors, running each on the
/// current tokio runtime. Never returns under normal operation — the
/// keeper is a resident process, and shutdown is the whole process
/// exiting, not this loop returning.
async fn serve(
    listener: tokio::net::UnixListener,
    host_key: PrivateKey,
    authorized_key: PublicKey,
    backend: Arc<dyn SessionBackend>,
    remote_forward_port: Option<u16>,
) -> io::Result<()> {
    let config = Arc::new(Config {
        keys: vec![host_key],
        ..Default::default()
    });
    let mut server = SshServer::new(authorized_key, backend);
    server.remote_forward_port = remote_forward_port;

    loop {
        let (stream, _addr) = listener.accept().await?;
        let handler = server.new_client(None);
        let config = Arc::clone(&config);
        tokio::spawn(async move {
            // A connection setup failure here (garbage on the wire, a kex
            // failure, etc.) is one bad connection attempt, not a reason
            // to take the whole server down — nothing to do but drop it.
            if let Ok(session) = server::run_stream(config, stream, handler).await {
                let _ = session.await;
            }
        });
    }
}

/// Spawns the SSH server on its own OS thread with a dedicated tokio
/// runtime, and returns immediately — the rest of the keeper (task 4.1)
/// is synchronous/thread-per-connection, so this is deliberately kept
/// separate rather than pulling the whole keeper onto an async runtime.
/// `std_listener` must already be in the state expected of an inherited,
/// pre-bound fd (see `up.rs`): non-blocking mode is set here since a
/// plain inherited `std::os::unix::net::UnixListener` is blocking by
/// default and tokio requires non-blocking.
/// The SSH server's runtime workers: fixed, whatever the host's CPU count.
pub const SSH_WORKER_THREADS: usize = 2;

pub fn spawn(
    std_listener: std::os::unix::net::UnixListener,
    host_key: PrivateKey,
    authorized_key: PublicKey,
    backend: Arc<dyn SessionBackend>,
    remote_forward_port: Option<u16>,
) {
    if let Err(e) = std_listener.set_nonblocking(true) {
        eprintln!("devcroft: ssh: set_nonblocking on the ssh socket: {e}");
        return;
    }
    std::thread::spawn(move || {
        // A fixed pool, not one worker per CPU (`Runtime::new`'s default).
        // Every thread counts against the agent's `pids.max`, which the
        // keeper shares with the workload, so the default made the control
        // plane's footprint grow with the host: on a 22-CPU host an agent
        // with `pids.max` 32 could not start a shell (adversarial review
        // §4.2). Two workers serve an editor's connections; measured, an
        // idle agent went from 16 pids to 6 on a 12-CPU host.
        let rt = match tokio::runtime::Builder::new_multi_thread()
            .worker_threads(SSH_WORKER_THREADS)
            .enable_all()
            .build()
        {
            Ok(rt) => rt,
            Err(e) => {
                eprintln!("devcroft: ssh: starting tokio runtime: {e}");
                return;
            }
        };
        rt.block_on(async move {
            let listener = match tokio::net::UnixListener::from_std(std_listener) {
                Ok(l) => l,
                Err(e) => {
                    eprintln!("devcroft: ssh: adopting the ssh socket into tokio: {e}");
                    return;
                }
            };
            if let Err(e) = serve(
                listener,
                host_key,
                authorized_key,
                backend,
                remote_forward_port,
            )
            .await
            {
                eprintln!("devcroft: ssh: server exited: {e}");
            }
        });
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use russh::client;
    use russh::keys::Algorithm;
    use russh::keys::key::PrivateKeyWithHashAlg;

    /// `add-session-locale` D6: only `TERM` crosses; the client's locale
    /// never overrides the one `up` resolved.
    #[test]
    fn env_allowlist_is_term_only() {
        assert!(env_allowed("TERM"));
        for name in ["LANG", "LC_ALL", "LC_CTYPE", "LC_TERMINAL", "PATH"] {
            assert!(!env_allowed(name), "{name}");
        }
    }

    /// Accepts any server host key (this crate's own client — `proxy`,
    /// task 6.2 — never verifies one either: `ssh-config`'s
    /// `StrictHostKeyChecking no` already tells a real ssh client not to,
    /// and the socket's filesystem permissions are the actual boundary).
    struct AcceptAnyServerKey;

    impl client::Handler for AcceptAnyServerKey {
        type Error = russh::Error;

        async fn check_server_key(&mut self, _: &PublicKey) -> Result<bool, Self::Error> {
            Ok(true)
        }
    }

    /// Runs the server handler directly over one half of an in-memory
    /// duplex pair — the same `run_stream` entry point `serve` uses per
    /// connection, just without a real `UnixListener` in front of it,
    /// which is exactly the trade `tests/exec.rs`'s `Keeper` tests make
    /// too (protocol-level coverage without a real process boundary; a
    /// real `up`-driven connection is `tests/ssh_up.rs`).
    async fn authenticated_connection(
        client_key: PrivateKey,
        authorized_key: PublicKey,
    ) -> (client::Handle<AcceptAnyServerKey>, bool) {
        let (client, authenticated, _) =
            authenticated_connection_with_transport(client_key, authorized_key).await;
        (client, authenticated)
    }

    async fn authenticated_connection_with_transport(
        client_key: PrivateKey,
        authorized_key: PublicKey,
    ) -> (
        client::Handle<AcceptAnyServerKey>,
        bool,
        std::os::unix::net::UnixStream,
    ) {
        let (client_stream, server_stream) = tokio::net::UnixStream::pair().unwrap();
        let client_stream = client_stream.into_std().unwrap();
        let transport = client_stream.try_clone().unwrap();
        let client_stream = tokio::net::UnixStream::from_std(client_stream).unwrap();

        let host_key = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519).unwrap();
        let server_config = Arc::new(Config {
            keys: vec![host_key],
            ..Default::default()
        });
        let server_handler = SshServer::new(authorized_key, Arc::new(session::LocalSessionBackend));
        tokio::spawn(async move {
            if let Ok(session) =
                server::run_stream(server_config, server_stream, server_handler).await
            {
                let _ = session.await;
            }
        });

        let client_config = Arc::new(client::Config::default());
        let mut handle = client::connect_stream(client_config, client_stream, AcceptAnyServerKey)
            .await
            .unwrap();
        let result = handle
            .authenticate_publickey(
                "devcroft",
                PrivateKeyWithHashAlg::new(Arc::new(client_key), None),
            )
            .await
            .unwrap();
        (handle, result.success(), transport)
    }

    async fn authenticate(client_key: PrivateKey, authorized_key: PublicKey) -> bool {
        authenticated_connection(client_key, authorized_key).await.1
    }

    #[tokio::test]
    async fn normal_keeper_rejects_remote_forwarding() {
        let key = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519).unwrap();
        let (client, authorized) =
            authenticated_connection(key.clone(), key.public_key().clone()).await;
        assert!(authorized);
        assert!(client.tcpip_forward("127.0.0.1", 8082).await.is_err());
    }

    #[tokio::test]
    async fn transport_loss_or_channel_close_reaps_piped_and_pty_sessions() {
        for (pty, close_channel) in [(false, false), (true, false), (false, true), (true, true)] {
            let key = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519).unwrap();
            let (client, authorized, transport) =
                authenticated_connection_with_transport(key.clone(), key.public_key().clone())
                    .await;
            assert!(authorized);
            let mut channel = client.channel_open_session().await.unwrap();
            if pty {
                channel
                    .request_pty(false, "xterm", 80, 24, 0, 0, &[])
                    .await
                    .unwrap();
            }
            // Ignore TERM so this proves escalation as well as connection-drop
            // notification. exec preserves the PID printed by the shell.
            channel
                .exec(
                    true,
                    "trap '' TERM; printf 'SESSION_PID=%s\\n' \"$$\"; exec sleep 30",
                )
                .await
                .unwrap();
            let pid = tokio::time::timeout(std::time::Duration::from_secs(5), async {
                let mut output = Vec::new();
                loop {
                    match channel.wait().await.unwrap() {
                        russh::ChannelMsg::Data { data } => output.extend_from_slice(&data),
                        russh::ChannelMsg::ExitStatus { exit_status } => {
                            panic!("early exit {exit_status}")
                        }
                        _ => {}
                    }
                    if output.contains(&b'\n') {
                        break String::from_utf8(output)
                            .unwrap()
                            .trim()
                            .strip_prefix("SESSION_PID=")
                            .unwrap()
                            .parse::<libc::pid_t>()
                            .unwrap();
                    }
                }
            })
            .await
            .unwrap();
            assert!(pid > 1);
            assert_eq!(unsafe { libc::kill(pid, 0) }, 0, "positive control missing");
            if close_channel {
                channel.close().await.unwrap();
            } else {
                // No SSH disconnect or channel-close packet: destroy the
                // transport while leaving the client handle/channel alive.
                transport.shutdown(std::net::Shutdown::Both).unwrap();
            }
            let gone = tokio::time::timeout(std::time::Duration::from_secs(7), async {
                loop {
                    if unsafe { libc::kill(pid, 0) } == -1
                        && io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
                    {
                        break;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                }
            })
            .await;
            if gone.is_err() {
                // This is the still-live group identified by the positive
                // control, well before its 30-second natural termination.
                unsafe {
                    libc::kill(-pid, libc::SIGKILL);
                }
            }
            assert!(
                gone.is_ok(),
                "session survived cleanup (pty={pty}, close_channel={close_channel})"
            );
            if close_channel {
                // Channel cleanup must leave this authenticated connection and
                // independently opened sessions usable.
                tokio::time::timeout(std::time::Duration::from_secs(5), async {
                    let mut next = client.channel_open_session().await.unwrap();
                    next.exec(true, "printf still-connected").await.unwrap();
                    let mut output = Vec::new();
                    loop {
                        match next.wait().await.unwrap() {
                            russh::ChannelMsg::Data { data } => output.extend_from_slice(&data),
                            russh::ChannelMsg::ExitStatus { exit_status } => {
                                assert_eq!(exit_status, 0);
                                break;
                            }
                            _ => {}
                        }
                    }
                    assert_eq!(output, b"still-connected");
                })
                .await
                .unwrap();
            }
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stdin_eof_drains_buffered_output_before_exit_status() {
        let key = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519).unwrap();
        let (client, authorized) =
            authenticated_connection(key.clone(), key.public_key().clone()).await;
        assert!(authorized);
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            let mut channel = client.channel_open_session().await.unwrap();
            // Accumulate stdin until EOF, then emit a large buffered response.
            // This isolates half-close/exit ordering from stdin/stdout duplex
            // backpressure in a native shell's cat implementation.
            channel
                .exec(true, "output=$(cat); printf %s \"$output\"; exit 29")
                .await
                .unwrap();
            loop {
                match channel.wait().await.unwrap() {
                    russh::ChannelMsg::Success => break,
                    russh::ChannelMsg::Failure => panic!("exec request refused"),
                    _ => {}
                }
            }
            let input = (0..131072)
                .map(|index| b'a' + (index % 26) as u8)
                .collect::<Vec<_>>();
            channel.data_bytes(input.clone()).await.unwrap();
            channel.eof().await.unwrap();
            let mut output = Vec::new();
            let mut status = None;
            while let Some(message) = channel.wait().await {
                match message {
                    russh::ChannelMsg::Data { data } => output.extend_from_slice(&data),
                    russh::ChannelMsg::ExitStatus { exit_status } => {
                        assert_eq!(output, input, "exit status preceded buffered output");
                        status = Some(exit_status);
                    }
                    russh::ChannelMsg::Close => break,
                    _ => {}
                }
            }
            assert_eq!(output, input);
            assert_eq!(status, Some(29));
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn the_authorized_key_is_accepted() {
        let key = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519).unwrap();
        assert!(authenticate(key.clone(), key.public_key().clone()).await);
    }

    #[tokio::test]
    async fn an_authorized_key_file_comment_is_not_part_of_the_wire_identity() {
        let key = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519).unwrap();
        let mut authorized = key.public_key().clone();
        authorized.set_comment("ssh-keygen-label-not-sent-over-the-wire");
        assert!(authenticate(key, authorized).await);
    }

    #[tokio::test]
    async fn any_other_key_is_rejected() {
        let authorized = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519).unwrap();
        let other = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519).unwrap();
        assert!(!authenticate(other, authorized.public_key().clone()).await);
    }
}
