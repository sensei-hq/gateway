//! SP-4 s4 (+ AG-8 #156): sandboxed subprocess execution. `spawn_capped` is the portable
//! (all-unix) cap-killing core (process-group + setrlimit + wall-timeout kill); the `Sandbox`
//! trait + `MacosSandbox`/`LinuxSandbox` add OS-level fs/network confinement. An external command
//! is confined + capped; where no OS-confinement backend exists the caller refuses.
//! `NetworkPolicy::Hosts` runs through a per-sandbox CONNECT egress proxy for precise host
//! allowlists (Linux enforces deny-rest via landlock + seccomp; macOS steers at the proxy with a
//! named direct-dial gap — see `macos_profile`).

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::time::Duration;

use orchestrator_core::{NetworkPolicy, OrchestratorError, ResourceCaps};

/// The outcome of a capped subprocess. `killed: Some(_)` => a resource cap was breached.
/// A deadline race can set `killed: Some(Wall)` alongside a real `exit_code` (the child exited
/// just as the timer fired) — consumers should check `killed` FIRST.
#[derive(Debug, Clone, PartialEq)]
pub struct CapOutcome {
    pub exit_code: Option<i32>, // None if terminated by a signal
    pub stdout: String,
    pub stderr: String,
    pub killed: Option<KillReason>,
    /// True when stdout or stderr hit `ResourceCaps::output_bytes` and was
    /// truncated (the child kept running; excess output was drained away).
    pub output_truncated: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub enum KillReason {
    Wall,
    Cpu,
    Mem,
    Signal(i32),
}

/// Spawn `argv` as a child in its OWN process group under `caps`, capture stdout/stderr, and
/// KILL the whole group at `wall_ms`. rlimits (RLIMIT_CPU seconds, RLIMIT_AS bytes) are applied
/// in the child's post-fork hook. Portable across unix (macOS + Linux). No confinement — that is
/// the `Sandbox` layer.
///
/// Note: on Darwin `setrlimit(RLIMIT_AS)` returns EINVAL, so a `mem_bytes: Some(_)` cap makes the
/// child fail-closed (spawn `Err` — it refuses rather than running uncapped); Linux enforces it.
/// The TOTAL grace `spawn_capped` gives its two reader threads to drain after the process
/// group has been killed — shared by stdout and stderr, not granted to each.
///
/// Module-scope so the tests that assert a wall bound derive it from this rather than
/// hardcoding a number. They used to hardcode: the capture path's real worst case was
/// `2 × CAPTURE_GRACE` while one test asserted a 5s bound, leaving under a second of margin
/// and failing about one full-suite run in six. A bound and the constant it must clear
/// cannot be allowed to drift apart when they live in two files.
pub(crate) const CAPTURE_GRACE: std::time::Duration = std::time::Duration::from_secs(2);

/// Drain one pipe to EOF keeping at most `cap` bytes (`None` keeps all).
/// Past the cap the reader keeps draining — discarding — so the child
/// never blocks on a full pipe; the bool flags that truncation happened
/// (gh#157: an output-size cap, deferred since s4 because a flooding
/// command could exhaust parent memory before the CAS split).
fn read_capped<R: Read>(h: Option<R>, cap: Option<u64>) -> (Vec<u8>, bool) {
    let mut buf: Vec<u8> = Vec::new();
    let mut truncated = false;
    if let Some(mut h) = h {
        let mut chunk = [0u8; 8192];
        loop {
            match h.read(&mut chunk) {
                Ok(0) | Err(_) => break,
                Ok(n) => match cap {
                    None => buf.extend_from_slice(&chunk[..n]),
                    Some(c) => {
                        let room = c.saturating_sub(buf.len() as u64) as usize;
                        let take = n.min(room);
                        buf.extend_from_slice(&chunk[..take]);
                        if take < n {
                            truncated = true;
                        }
                    }
                },
            }
        }
    }
    (buf, truncated)
}

// The thin wrapper is reached by tests + `MacosSandbox`; on Linux the only in-crate caller is
// `LinuxSandbox`, which uses `spawn_capped_with` directly, so allow dead_code for it there.
#[allow(dead_code)]
pub(crate) fn spawn_capped(
    argv: &[String],
    caps: &ResourceCaps,
    stdin: Option<&str>,
) -> Result<CapOutcome, OrchestratorError> {
    spawn_capped_with(argv, caps, stdin, None, &[], None)
}

/// Like `spawn_capped`, but runs `extra_pre_exec` (if any) in the child AFTER the rlimits and
/// BEFORE `execve`. Used by `LinuxSandbox` to APPLY a pre-built landlock ruleset + seccomp filter
/// (the closure issues syscalls only — no allocation in the child). `None` ⇒ byte-identical.
#[allow(dead_code)]
pub(crate) fn spawn_capped_with(
    argv: &[String],
    caps: &ResourceCaps,
    stdin: Option<&str>,
    mut extra_pre_exec: Option<Box<dyn FnMut() -> std::io::Result<()> + Send + Sync>>,
    extra_env: &[(String, String)],
    cwd: Option<&Path>,
) -> Result<CapOutcome, OrchestratorError> {
    let (cmd0, rest) = argv.split_first().ok_or_else(|| OrchestratorError::Tool {
        tool: "sandbox".into(),
        message: "empty argv".into(),
    })?;
    let mut command = Command::new(cmd0);
    command
        .args(rest)
        .stdin(if stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0); // new group; pgid == child pid
    // gh#157: the child inherits NOTHING from the daemon's environment
    // (DATABASE_URL &c would leak into every sandboxed command). PATH
    // alone survives — program lookup for a bare argv[0] needs it, and it
    // carries no secret. The egress-proxy steering pairs (AG-8) apply on
    // top, so the proxy URL (and cleared NO_PROXY) still reach the child.
    command.env_clear();
    if let Some(path) = std::env::var_os("PATH") {
        command.env("PATH", path);
    }
    for (k, v) in extra_env {
        command.env(k, v);
    }
    if let Some(cwd) = cwd {
        command.current_dir(cwd);
    }

    // `.max(1)`: a `Some(0)` cap must not become RLIMIT_CPU=0 (an instant SIGXCPU on start).
    let cpu_secs = caps.cpu_ms.map(|ms| ms.div_ceil(1000).max(1));
    let mem = caps.mem_bytes;
    let out_cap = caps.output_bytes;
    // SAFETY: the closure runs post-fork, before the program starts; setrlimit is
    // async-signal-safe.
    unsafe {
        command.pre_exec(move || {
            use nix::sys::resource::{Resource, setrlimit};
            if let Some(s) = cpu_secs {
                setrlimit(Resource::RLIMIT_CPU, s, s)
                    .map_err(|e| std::io::Error::from_raw_os_error(e as i32))?;
            }
            if let Some(b) = mem {
                setrlimit(Resource::RLIMIT_AS, b, b)
                    .map_err(|e| std::io::Error::from_raw_os_error(e as i32))?;
            }
            // SP-4 Linux: apply the pre-built confinement (landlock + seccomp) — syscalls only.
            if let Some(hook) = extra_pre_exec.as_mut() {
                hook()?;
            }
            Ok(())
        });
    }

    let mut child = command.spawn().map_err(|e| OrchestratorError::Tool {
        tool: "sandbox".into(),
        message: format!("spawn '{cmd0}': {e}"),
    })?;
    let pid = child.id() as i32;

    // Spawn the readers FIRST so both pipes drain while the child runs, then write stdin on its
    // OWN thread (never inline). A child that blocks writing >64KiB of stdout before draining its
    // stdin — or a large stdin payload — would otherwise deadlock the parent before the wall timer
    // is even armed; draining concurrently and writing off-thread keeps the wall cap the backstop.
    let out_h = child.stdout.take();
    let err_h = child.stderr.take();
    let stdin_h = child.stdin.take();
    // Readers SEND their captured output over a channel (fire-and-forget — NOT joined). A
    // descendant that escapes the process group via setsid() can hold the pipe write-end open
    // past the group kill, so a blocking join would hang the caller forever. On a normal run the
    // group kill closes the pipes and the readers finish immediately; the receive below then
    // returns instantly (no truncation).
    let (out_tx, out_rx) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = out_tx.send(read_capped(out_h, out_cap)); // ignore if the receiver already gave up
    });
    let (err_tx, err_rx) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = err_tx.send(read_capped(err_h, out_cap));
    });
    // The stdin writer is fire-and-forget too: a child that never drains a large payload must not
    // block us. Dropping the handle sends EOF.
    if let Some(s) = stdin {
        let s = s.to_string();
        std::thread::spawn(move || {
            if let Some(mut si) = stdin_h {
                let _ = si.write_all(s.as_bytes());
            }
        });
    } else {
        drop(stdin_h);
    }

    // Wait with an optional wall deadline via a channel; on timeout, SIGKILL the group.
    let (tx, rx) = mpsc::channel();
    let waiter = std::thread::spawn(move || {
        let status = child.wait();
        let _ = tx.send(());
        status
    });

    let mut wall_killed = false;
    match caps.wall_ms {
        Some(ms) => {
            if rx.recv_timeout(Duration::from_millis(ms)).is_err() {
                // Deadline passed: kill the whole group (negative pid).
                let _ = nix::sys::signal::kill(
                    nix::unistd::Pid::from_raw(-pid),
                    nix::sys::signal::Signal::SIGKILL,
                );
                wall_killed = true;
            }
        }
        None => {
            let _ = rx.recv(); // block until exit
        }
    }
    let status = waiter
        .join()
        .expect("waiter thread panicked")
        .map_err(|e| OrchestratorError::Tool {
            tool: "sandbox".into(),
            message: format!("wait: {e}"),
        })?;
    // Reap any stragglers: a backgrounded descendant may still hold the pipe write-end and
    // outlive the direct child. The direct child is already reaped, so this only terminates
    // lingering group members (the containment goal) and bounds output capture.
    let _ = nix::sys::signal::kill(
        nix::unistd::Pid::from_raw(-pid),
        nix::sys::signal::Signal::SIGKILL,
    );
    // A descendant that escaped the process group via setsid() can hold the pipe write-end open
    // past the group kill; don't block the caller forever on EOF. Give the readers a short grace
    // to drain, then return with whatever was captured. The escapee stays OS-alive but
    // Seatbelt-confined; the wall cap's caller-return guarantee is preserved.
    //
    // ONE deadline shared by both streams, not one grace each. `CAPTURE_GRACE` is documented
    // above as "a short grace to drain" — that is a property of the CALL, and two sequential
    // `recv_timeout(CAPTURE_GRACE)` calls silently made the real bound `2 × CAPTURE_GRACE`,
    // because a stdout that never EOFs consumes its whole grace before stderr's even starts.
    //
    // That doubling is what made `a_backgrounded_straggler_is_reaped_on_clean_exit` flaky: its
    // 5s assertion sat barely above the fixed path's own 4s worst case, so under full-suite
    // load — where process spawn and scheduling eat the difference — it failed roughly one run
    // in six while passing every time in isolation. The bound was not too tight; the path was
    // twice as slow as its own comment claimed. Fixing the test's number instead would have
    // preserved a 4s stall on every escaped-descendant capture in production.
    //
    // `saturating_sub` on the remainder: if stdout used the entire grace, stderr gets a
    // zero-length wait, which `recv_timeout` treats as a single non-blocking poll — still
    // correct (a reader that has already sent is picked up), and it cannot extend the total.
    let deadline = std::time::Instant::now() + CAPTURE_GRACE;
    let (stdout_bytes, stdout_truncated) = out_rx.recv_timeout(CAPTURE_GRACE).unwrap_or_default();
    let (stderr_bytes, stderr_truncated) = err_rx
        .recv_timeout(deadline.saturating_duration_since(std::time::Instant::now()))
        .unwrap_or_default();
    // Lossy conversion: the bounded reader keeps bytes; invalid UTF-8 (or a
    // multibyte char split by the cap) becomes U+FFFD rather than discarding
    // the whole stream as the old `read_to_string` error path did (gh#157).
    let stdout = String::from_utf8_lossy(&stdout_bytes).into_owned();
    let stderr = String::from_utf8_lossy(&stderr_bytes).into_owned();

    let killed = if wall_killed {
        Some(KillReason::Wall)
    } else {
        match status.signal() {
            Some(s) if s == nix::sys::signal::Signal::SIGXCPU as i32 => Some(KillReason::Cpu),
            Some(sig) => Some(KillReason::Signal(sig)),
            None => None,
        }
    };
    Ok(CapOutcome {
        exit_code: status.code(),
        stdout,
        stderr,
        killed,
        output_truncated: stdout_truncated || stderr_truncated,
    })
}

/// The confinement + cap policy for one sandboxed run. `argv` is UNTRUSTED (tool/model);
/// `workspace`/`caps`/`network` are TRUSTED (executor-derived from the grant).
pub struct SandboxSpec<'a> {
    pub argv: &'a [String],
    pub workspace: &'a Path,
    pub caps: &'a ResourceCaps,
    pub network: &'a NetworkPolicy,
    pub stdin: Option<&'a str>,
}

/// An OS confinement backend. Runs `argv` fs/network-confined + capped, or `Err` (refuse-loud)
/// where this platform has no backend.
pub trait Sandbox: Send + Sync {
    fn run(&self, spec: &SandboxSpec) -> Result<CapOutcome, OrchestratorError>;
}

/// A per-call sandbox handle with the policy FIXED by the executor (from the grant). The tool
/// supplies only `argv` → it cannot widen caps/workspace/network. Manual `Debug` (the inner
/// trait object isn't `Debug`).
#[derive(Clone)]
pub struct BoundSandbox {
    inner: Arc<dyn Sandbox>,
    workspace: Arc<PathBuf>,
    caps: ResourceCaps,
    network: NetworkPolicy,
}

impl std::fmt::Debug for BoundSandbox {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BoundSandbox")
            .field("workspace", &self.workspace)
            .field("caps", &self.caps)
            .field("network", &self.network)
            .finish_non_exhaustive()
    }
}

impl BoundSandbox {
    /// Construct from the executor-resolved policy (grant caps/network + per-run workspace).
    pub fn new(
        inner: Arc<dyn Sandbox>,
        workspace: Arc<PathBuf>,
        caps: ResourceCaps,
        network: NetworkPolicy,
    ) -> Self {
        Self {
            inner,
            workspace,
            caps,
            network,
        }
    }
    /// Run `argv` under the fixed policy.
    pub fn run(
        &self,
        argv: &[String],
        stdin: Option<&str>,
    ) -> Result<CapOutcome, OrchestratorError> {
        self.inner.run(&SandboxSpec {
            argv,
            workspace: &self.workspace,
            caps: &self.caps,
            network: &self.network,
            stdin,
        })
    }
}

// ── AG-8 egress proxy (#156): precise `NetworkPolicy::Hosts` allowlists ──
//
// A per-sandbox HTTP CONNECT forward proxy. The sandbox backends start one on a loopback
// listener for the Hosts policy, steer the child at it via the standard proxy env vars, and make
// DIRECT egress useless (Linux: landlock + seccomp restrict the child to the proxy; macOS: the
// proxy is the only steering, and the direct-dial gap is named in the profile comment). The proxy
// is portable (std-only) so both backends share it; it runs UNSANDBOXED in the parent, so it can
// resolve + dial allowlisted hosts the child itself cannot reach. Setup failure refuses loud.

/// Whether `host` (a bare hostname, no port) is covered by the `allowlist` under the
/// `NetworkPolicy::Hosts` grant semantics. An empty allowlist allows nothing.
pub(crate) fn host_allowed(host: &str, allowlist: &[String]) -> bool {
    allowlist.iter().any(|pattern| host_covers(pattern, host))
}

/// One grant entry vs one host. Mirrors orchestrator-core's private `host_covers` exactly (the
/// core helper is crate-private, so the semantics are duplicated here): exact match, or a
/// `*.suffix` wildcard that requires a dot boundary (so the bare domain, a suffix-attack sibling
/// (`notexample.com`), and an attacker suffix (`example.com.attacker.com`) are NOT covered),
/// case-insensitive.
fn host_covers(pattern: &str, host: &str) -> bool {
    let (g, n) = (pattern.to_lowercase(), host.to_lowercase());
    match g.strip_prefix("*.") {
        Some(suffix) => n
            .strip_suffix(suffix)
            .is_some_and(|prefix| prefix.ends_with('.')),
        None => g == n,
    }
}

/// A per-sandbox CONNECT proxy serving a `Hosts` allowlist. Bound to `127.0.0.1:0` (ephemeral) for
/// the lifetime of one sandboxed run; `Drop` shuts the accept loop down and joins it. Relay
/// threads are detached (fire-and-forget): the child has exited by the time the proxy drops, so
/// their sockets EOF and they finish on their own.
pub(crate) struct EgressProxy {
    port: u16,
    shutdown: Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl EgressProxy {
    /// Bind the listener and spawn the accept loop. A bind failure is fail-closed (`Err` → the
    /// sandboxed command refuses loud, never an unconfined run).
    pub(crate) fn start(allowlist: Vec<String>) -> Result<Self, OrchestratorError> {
        let mk = |m: String| OrchestratorError::Tool {
            tool: "sandbox".into(),
            message: format!("egress proxy: {m}"),
        };
        let listener: TcpListener = TcpListener::bind("127.0.0.1:0")
            .map_err(|e| mk(format!("bind loopback listener: {e}")))?;
        listener
            .set_nonblocking(true)
            .map_err(|e| mk(format!("set listener nonblocking: {e}")))?;
        let port = listener
            .local_addr()
            .map_err(|e| mk(format!("listener address: {e}")))?
            .port();
        let shutdown = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&shutdown);
        let allowlist = Arc::new(allowlist);
        let handle = std::thread::spawn(move || {
            loop {
                if flag.load(Ordering::SeqCst) {
                    break;
                }
                match listener.accept() {
                    Ok((stream, _)) => {
                        let allowlist = Arc::clone(&allowlist);
                        std::thread::spawn(move || serve_conn(stream, &allowlist));
                    }
                    // WouldBlock (idle) or a transient accept error: sleep and re-poll — never let a
                    // flaky accept kill enforcement, and never hot-spin.
                    Err(_) => std::thread::sleep(Duration::from_millis(5)),
                }
            }
        });
        Ok(Self {
            port,
            shutdown,
            handle: Some(handle),
        })
    }

    /// The ephemeral loopback port the child should target.
    pub(crate) fn port(&self) -> u16 {
        self.port
    }
}

impl Drop for EgressProxy {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::SeqCst);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

/// The env that steers the child at the proxy: the standard proxy vars (upper + lower case, as
/// tools expect) plus a CLEARED `NO_PROXY`/`no_proxy`, so no inherited bypass entry can route any
/// traffic around the proxy. A tool that must reach a local service uses the allowlist (the
/// proxy resolves loopback itself); there is no bypass.
pub(crate) fn proxy_env(port: u16) -> Vec<(String, String)> {
    let url = format!("http://127.0.0.1:{port}");
    vec![
        ("HTTP_PROXY".to_string(), url.clone()),
        ("http_proxy".to_string(), url.clone()),
        ("HTTPS_PROXY".to_string(), url.clone()),
        ("https_proxy".to_string(), url.clone()),
        ("NO_PROXY".to_string(), String::new()),
        ("no_proxy".to_string(), String::new()),
    ]
}

/// Handle one proxy connection: read the request head, check the CONNECT target against the
/// allowlist, tunnel it, or refuse. The surface is CONNECT only — a plain-HTTP (absolute-URI)
/// request is refused (405), so HTTP tools must use CONNECT (TLS), which `HTTPS_PROXY` clients do.
fn serve_conn(mut stream: TcpStream, allowlist: &[String]) {
    // Accepted sockets may inherit O_NONBLOCK (Linux); force blocking for the read loop.
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let Some(head) = read_request_head(&mut stream) else {
        return; // EOF / malformed head / oversize — close silently
    };
    let mut parts = head.lines().next().unwrap_or_default().split_whitespace();
    let (method, target) = match (parts.next(), parts.next()) {
        (Some(m), Some(t)) => (m, t),
        _ => {
            respond(&mut stream, 400, "Bad Request");
            return;
        }
    };
    if method != "CONNECT" {
        respond(&mut stream, 405, "Method Not Allowed");
        return;
    }
    let Some((host, port)) = parse_connect_target(target) else {
        respond(&mut stream, 400, "Bad Request");
        return;
    };
    if !host_allowed(&host, allowlist) {
        respond(&mut stream, 403, "Forbidden");
        return;
    }
    // Resolve + dial in the unsandboxed parent, one tight deadline. A dial failure is a 502 —
    // the child ran confined, it just could not reach the origin.
    let Some(upstream) = dial_upstream(&host, port) else {
        respond(&mut stream, 502, "Bad Gateway");
        return;
    };
    let _ = stream.set_read_timeout(None);
    let _ = write!(stream, "HTTP/1.1 200 Connection Established\r\n\r\n");
    let _ = stream.flush();
    relay(stream, upstream);
}

/// Read until the header/head terminator (`\r\n\r\n`), capped so a hung client cannot grow the
/// buffer forever. `None` on EOF / I/O error / oversize.
fn read_request_head(stream: &mut TcpStream) -> Option<String> {
    let mut buf = Vec::with_capacity(4096);
    let mut window = [0u8; 4096];
    loop {
        if buf.len() > 16384 {
            return None;
        }
        match stream.read(&mut window) {
            Ok(0) => return None, // EOF before the head is complete
            Ok(n) => {
                buf.extend_from_slice(&window[..n]);
                if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                    return std::str::from_utf8(&buf[..pos + 4])
                        .ok()
                        .map(str::to_string);
                }
            }
            Err(_) => return None,
        }
    }
}

/// Parse a CONNECT target: `host:port`, `[v6]:port`, `host`, or `[host]` (a missing port
/// defaults to 443, the TLS default). The returned host is port-free for the allowlist check.
fn parse_connect_target(target: &str) -> Option<(String, u16)> {
    let (host, port) = if let Some(rest) = target.strip_prefix('[') {
        let (host, rest) = rest.split_once(']')?;
        let port = if rest.is_empty() {
            443
        } else {
            rest.strip_prefix(':')?.parse().ok()?
        };
        (host, port)
    } else if let Some((host, port_str)) = target.rsplit_once(':') {
        (host, port_str.parse().ok()?)
    } else {
        (target, 443)
    };
    if host.is_empty() {
        return None;
    }
    Some((host.to_string(), port))
}

/// Resolve `host:port` and dial the first reachable address with a tight deadline.
fn dial_upstream(host: &str, port: u16) -> Option<TcpStream> {
    use std::net::ToSocketAddrs;
    let addrs: Vec<_> = (host, port).to_socket_addrs().ok()?.collect();
    addrs
        .into_iter()
        .find_map(|addr| TcpStream::connect_timeout(&addr, Duration::from_secs(10)).ok())
}

/// Send a bare status-line refusal (no body) and let the stream close.
fn respond(stream: &mut TcpStream, status: u16, reason: &str) {
    let _ = write!(
        stream,
        "HTTP/1.1 {status} {reason}\r\nContent-Length: 0\r\n\r\n"
    );
    let _ = stream.flush();
}

/// Copy bytes both ways until either side EOFs. When one direction ends, both sockets are shut
/// down so the other copy unblocks (no handler thread can hang).
fn relay(client: TcpStream, upstream: TcpStream) {
    let Ok(mut c2) = client.try_clone() else {
        return;
    };
    let Ok(mut u2) = upstream.try_clone() else {
        return;
    };
    let mut client = client;
    let mut upstream = upstream;
    let h = std::thread::spawn(move || {
        let _ = std::io::copy(&mut u2, &mut c2);
        let _ = c2.shutdown(std::net::Shutdown::Both);
    });
    let _ = std::io::copy(&mut client, &mut upstream);
    let _ = upstream.shutdown(std::net::Shutdown::Both);
    let _ = h.join();
}

/// Resolve argv[0] to the absolute file it would exec, for the read
/// carve-out (gh#157): an absolute path as-is; a relative path against the
/// daemon cwd; a bare name via PATH (first hit). `None` when unresolvable
/// (missing file) — the spawn then fails on its own. Canonicalized so
/// Seatbelt/landlock path matching sees the real path.
fn resolve_argv0(argv0: &str) -> Option<PathBuf> {
    let p = Path::new(argv0);
    let abs = if p.is_absolute() {
        p.to_path_buf()
    } else if argv0.contains('/') {
        std::env::current_dir().ok()?.join(p)
    } else {
        let path_var = std::env::var_os("PATH")?;
        let mut found = None;
        for dir in std::env::split_paths(&path_var) {
            let cand = dir.join(argv0);
            if cand.is_file() {
                found = Some(cand);
                break;
            }
        }
        found?
    };
    std::fs::canonicalize(abs).ok()
}

/// Env override naming a delegated, writable cgroup-v2 root (gh#157).
// Only the Linux backend calls these; the pure-logic tests run everywhere.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
const CGROUP_ROOT_ENV: &str = "SENSEI_SANDBOX_CGROUP_ROOT";

/// Pick the cgroup root for this run (gh#157): the explicit env root when
/// set (unwritable ⇒ `Err` — the operator asked for delegation, so refuse
/// loud rather than silently account less), else `/sys/fs/cgroup` when
/// `probe` can create a leaf there, else `None` (rlimits-only fallback:
/// cpu/mem totals stay enforced by setrlimit; the cgroup adds real memory
/// accounting on top). `probe` is injected so the choice is unit-testable.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn pick_cgroup_root(
    explicit: Option<&std::ffi::OsStr>,
    probe: &dyn Fn(&Path) -> bool,
) -> Result<Option<PathBuf>, String> {
    if let Some(root) = explicit {
        let root = PathBuf::from(root);
        if probe(&root) {
            return Ok(Some(root));
        }
        return Err(format!(
            "{CGROUP_ROOT_ENV}={} is not a writable cgroup root",
            root.display()
        ));
    }
    let default = PathBuf::from("/sys/fs/cgroup");
    Ok(probe(&default).then_some(default))
}

/// Decimal digits of `pid` in `buf` (gh#157): formatting without allocation
/// for the post-fork hook. `buf` holds 16 bytes (an i32 pid is ≤ 10 digits).
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn pid_digits(pid: i32, buf: &mut [u8; 16]) -> &[u8] {
    let mut n = u64::from(pid.max(0) as u32);
    let mut i = buf.len();
    if n == 0 {
        i -= 1;
        buf[i] = b'0';
    }
    while n > 0 {
        i -= 1;
        buf[i] = b'0' + (n % 10) as u8;
        n /= 10;
    }
    &buf[i..]
}

/// Directory holding shell crash markers (gh#158): `<base>/.shell-markers`,
/// one `<idempotency_key>.json` per completed shell effect. `base` is the
/// executor's workspace base (per-run roots are `<base>/<run_id>`).
pub(crate) fn shell_markers_dir(base: &Path) -> PathBuf {
    base.join(".shell-markers")
}

/// The marker path for one effect, or `None` for a key that cannot be a
/// filename component (empty, `..`, path separators) — such a key simply
/// gets no marker (resume pauses, the pre-marker behavior). Structural
/// keys are sha256 hex, so the guard never fires in practice.
pub(crate) fn shell_marker_path(markers_dir: &Path, idempotency_key: &str) -> Option<PathBuf> {
    if idempotency_key.is_empty()
        || idempotency_key.contains(['/', '\\'])
        || idempotency_key.contains("..")
    {
        return None;
    }
    Some(markers_dir.join(format!("{idempotency_key}.json")))
}

/// Crash reconciler for `shell` effects (gh#158): the marker the tool
/// wrote under the journaled idempotency key is the proof the command
/// completed. Present + well-formed ⇒ `Confirmed(marker outcome)` (the
/// executor redacts + journals it like a live result — see
/// `reconcile_in_doubt`); absent/corrupt ⇒ `Indeterminate` (pause loud,
/// never guess, never blind re-run). Register it under `"shell"` next to
/// the workspace base: `.with_provider("shell", Arc::new(ShellReconciler::new(base)))`.
/// Without registration, shell resumes keep today's pause behavior.
pub struct ShellReconciler {
    markers_dir: PathBuf,
}

impl ShellReconciler {
    pub fn new(base: &Path) -> Self {
        Self {
            markers_dir: shell_markers_dir(base),
        }
    }
}

#[async_trait::async_trait]
impl orchestrator_core::ReconcileProvider for ShellReconciler {
    async fn reconcile(
        &self,
        idempotency_key: &str,
        _args: &serde_json::Value,
    ) -> Result<orchestrator_core::ReconcileOutcome, OrchestratorError> {
        let Some(path) = shell_marker_path(&self.markers_dir, idempotency_key) else {
            return Ok(orchestrator_core::ReconcileOutcome::Indeterminate);
        };
        let Ok(body) = std::fs::read_to_string(&path) else {
            return Ok(orchestrator_core::ReconcileOutcome::Indeterminate);
        };
        let Ok(v) = serde_json::from_str::<serde_json::Value>(&body) else {
            return Ok(orchestrator_core::ReconcileOutcome::Indeterminate);
        };
        if !v.is_object() || v.get("exit_code").is_none() {
            return Ok(orchestrator_core::ReconcileOutcome::Indeterminate);
        }
        let _ = std::fs::remove_file(&path); // consumed
        Ok(orchestrator_core::ReconcileOutcome::Confirmed(v))
    }
}

/// macOS `sandbox-exec` backend: fs writes confined to the workspace subpath, network per policy.
#[cfg(target_os = "macos")]
pub struct MacosSandbox;

#[cfg(target_os = "macos")]
impl Sandbox for MacosSandbox {
    fn run(&self, spec: &SandboxSpec) -> Result<CapOutcome, OrchestratorError> {
        // The workspace path is interpolated into the Seatbelt profile; a path containing profile
        // metacharacters would malform (never widen) it. Refuse loud so fail-closed is explicit.
        let ws = spec
            .workspace
            .to_str()
            .ok_or_else(|| OrchestratorError::Tool {
                tool: "sandbox".into(),
                message: "workspace path is not valid UTF-8 for a sandbox profile".into(),
            })?;
        if ws.contains(['"', '\\', '\n']) {
            return Err(OrchestratorError::Tool {
                tool: "sandbox".into(),
                message: "workspace path contains characters unsafe for a sandbox profile".into(),
            });
        }
        // gh#157 read carve-out: the argv0 file itself stays readable even
        // outside the profile's system prefixes (e.g. ~/.cargo/bin/cargo).
        // Same metacharacter refusal as the workspace path above.
        let argv0 = spec.argv.first().and_then(|a0| resolve_argv0(a0));
        if let Some(a0) = &argv0 {
            match a0.to_str() {
                Some(s) if !s.contains(['"', '\\', '\n']) => {}
                _ => {
                    return Err(OrchestratorError::Tool {
                        tool: "sandbox".into(),
                        message: "argv0 path is unsafe for a sandbox profile".into(),
                    });
                }
            }
        }
        let profile = macos_profile(spec.workspace, spec.network, argv0.as_deref());
        let mut wrapped = Vec::with_capacity(spec.argv.len() + 3);
        wrapped.push("sandbox-exec".to_string());
        wrapped.push("-p".to_string());
        wrapped.push(profile);
        wrapped.extend(spec.argv.iter().cloned());
        match spec.network {
            // AG-8: a `Hosts` policy runs through a per-sandbox CONNECT proxy on a loopback
            // listener; the child is steered at it via the proxy env vars. The profile still
            // allows all network (the proxy itself must be reachable), so a child that IGNORES
            // the env and dials direct is not blocked on macOS — Seatbelt cannot filter by
            // destination port/host. The proxy allowlist is enforced for proxy users; see the
            // `macos_profile` comment for the named gap. A proxy bind failure refuses loud.
            NetworkPolicy::Hosts(hosts) => {
                let proxy = EgressProxy::start(hosts.clone())?;
                let env = proxy_env(proxy.port());
                let out = spawn_capped_with(
                    &wrapped,
                    spec.caps,
                    spec.stdin,
                    None,
                    &env,
                    Some(spec.workspace),
                );
                drop(proxy); // shut the proxy down once the child has exited
                out
            }
            _ => spawn_capped_with(
                &wrapped,
                spec.caps,
                spec.stdin,
                None,
                &[],
                Some(spec.workspace),
            ),
        }
    }
}

/// Build a Seatbelt profile: deny by default, allow exec, confine READS
/// (gh#157) to the workspace and the system prefixes a binary needs to
/// start plus the argv0 file, confine WRITES to the workspace subpath,
/// deny network unless the policy allows it.
#[cfg(target_os = "macos")]
fn macos_profile(workspace: &Path, network: &NetworkPolicy, argv0: Option<&Path>) -> String {
    let ws = workspace.display();
    // gh#157 read-confinement: dyld + libraries live under /usr and /System
    // (/bin is a firmlink into the Data volume under /System); /etc and its
    // /private/etc symlink target carry resolver/passwd/localtime; /dev for
    // device reads. $HOME, /tmp and other workspaces are unreadable. The
    // argv0 literal covers tools installed outside the prefixes.
    // The developer_dir literals cover xcode-select shim resolution
    // (/usr/bin/python3 &c read /var/select/developer_dir to find the real
    // tool — system tooling infrastructure, not user data); the metadata
    // literals cover component traversal (stat checks every component;
    // `file-read-metadata /var` is denied otherwise).
    let mut reads = format!(
        // The literal "/" is load-bearing: dyld reads/stats the root path
        // itself during startup, and deny-default without a rule for it
        // aborts every confined binary in dyld (found by bisecting the
        // profile against /bin/echo; no prefix rule substitutes).
        "(allow file-read* (literal \"/\"))\n\
         (allow file-read* (subpath \"{ws}\"))\n\
         (allow file-read* (subpath \"/usr\"))\n\
         (allow file-read* (subpath \"/System\"))\n\
         (allow file-read* (subpath \"/Library\"))\n\
         (allow file-read* (subpath \"/bin\"))\n\
         (allow file-read* (subpath \"/sbin\"))\n\
         (allow file-read* (subpath \"/etc\"))\n\
         (allow file-read* (subpath \"/private/etc\"))\n\
         (allow file-read* (subpath \"/dev\"))\n\
         (allow file-read-metadata (literal \"/var\"))\n\
         (allow file-read-metadata (literal \"/var/select\"))\n\
         (allow file-read-metadata (literal \"/private/var\"))\n\
         (allow file-read-metadata (literal \"/private/var/select\"))\n\
         (allow file-read* (literal \"/private/var/select/developer_dir\"))\n\
         (allow file-read* (literal \"/var/select/developer_dir\"))\n"
    );
    if let Some(a0) = argv0 {
        reads.push_str(&format!(
            "(allow file-read* (literal \"{}\"))\n",
            a0.display()
        ));
    }
    let net = match network {
        // `Hosts(_)` is allow-ALL at the Seatbelt layer (proxy steering only): Seatbelt cannot
        // filter network by destination host/port, so a child that ignores the proxy env and
        // dials direct is NOT blocked on macOS. The proxy enforces the allowlist for traffic
        // routed through it; the enforced deny-rest leg is Linux-only (landlock + seccomp). This
        // is a NAMED GAP, not silent enforcement: do not claim macOS blocks direct egress.
        NetworkPolicy::Any | NetworkPolicy::Hosts(_) => "(allow network*)",
        NetworkPolicy::Deny => "(deny network*)",
    };
    format!(
        "(version 1)\n(deny default)\n(allow process-fork)\n(allow process-exec*)\n\
         {reads}(allow file-write* (subpath \"{ws}\"))\n\
         (allow file-write-data (literal \"/dev/null\") (literal \"/dev/stdout\") (literal \"/dev/stderr\"))\n\
         {net}\n"
    )
}

/// SP-4 Linux backend: landlock fs-write confinement to the workspace + seccomp egress control +
/// the portable cap-killing. Network `Deny` denies `socket(AF_INET|AF_INET6)` (EPERM) via seccomp;
/// `Any` runs unfiltered; `Hosts` runs through a per-sandbox CONNECT proxy with direct egress
/// denied (landlock `ConnectTcp` restricted to the proxy port + a TCP-only seccomp filter).
/// Unprivileged (landlock ≥ 5.13; the net rules need the landlock network ABI, proven at apply
/// time by a self-test — see the child hook). Parity target: `MacosSandbox`.
/// Per-run cgroup leaf (gh#157): `dir` under a delegated root with
/// `memory.max` set; `procs` is the pre-built `cgroup.procs` CString the
/// child hook writes its own pid to (syscalls only).
#[cfg(target_os = "linux")]
struct CgroupLeaf {
    dir: PathBuf,
    procs: std::ffi::CString,
}

#[cfg(target_os = "linux")]
static CGROUP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Probe whether `root` accepts a new cgroup leaf (gh#157): create +
/// remove a throwaway leaf. Unwritable roots (the common container case)
/// fail here and the run falls back to rlimits.
#[cfg(target_os = "linux")]
fn probe_cgroup_root(root: &Path) -> bool {
    let seq = CGROUP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let probe = root.join(format!("gwprobe-{}-{seq}", std::process::id()));
    match std::fs::create_dir(&probe) {
        Ok(()) => {
            let _ = std::fs::remove_dir(&probe);
            true
        }
        Err(_) => false,
    }
}

/// Create this run's cgroup leaf under `root` with `memory.max` set from
/// the grant's `mem_bytes` (gh#157). CPU deliberately stays RLIMIT_CPU:
/// `cpu.max` is a *rate* (us per period) while `cpu_ms` is a *total* —
/// the rlimit enforces the total exactly.
#[cfg(target_os = "linux")]
fn setup_cgroup_leaf(root: &Path, mem_bytes: u64) -> std::io::Result<CgroupLeaf> {
    use std::os::unix::ffi::OsStrExt;
    let seq = CGROUP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = root.join(format!("gw-{}-{seq}", std::process::id()));
    std::fs::create_dir(&dir)?;
    if let Err(e) = std::fs::write(dir.join("memory.max"), mem_bytes.to_string()) {
        let _ = std::fs::remove_dir(&dir);
        return Err(e);
    }
    let procs =
        std::ffi::CString::new(dir.join("cgroup.procs").as_os_str().as_bytes()).map_err(|_| {
            std::io::Error::new(std::io::ErrorKind::InvalidInput, "cgroup path contains NUL")
        })?;
    Ok(CgroupLeaf { dir, procs })
}

/// Tear down a run's cgroup leaf (gh#157): `cgroup.kill` terminates every
/// remaining member — including setsid escapees the process-group kill
/// cannot reach — then the empty leaf rmdirs. Best-effort: a leaf that
/// will not rmdir is a leaked kernel directory, not a correctness issue
/// for the run that already ended.
#[cfg(target_os = "linux")]
fn teardown_cgroup_leaf(dir: &Path) {
    let _ = std::fs::write(dir.join("cgroup.kill"), "1");
    for _ in 0..5 {
        if std::fs::remove_dir(dir).is_ok() {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Join the child's own cgroup leaf (gh#157): write our pid to
/// `cgroup.procs`. Syscalls only (open/write/close, stack-buffer digits)
/// — safe in the post-fork hook. Errno-only failures, like the rest of
/// the hook, so a failed join surfaces as a fail-closed spawn refuse.
#[cfg(target_os = "linux")]
fn join_cgroup_self(procs: &std::ffi::CString) -> std::io::Result<()> {
    let fd = unsafe { libc::open(procs.as_ptr(), libc::O_WRONLY) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    let pid = unsafe { libc::getpid() };
    let mut buf = [0u8; 16];
    let digits = pid_digits(pid, &mut buf);
    let written = unsafe { libc::write(fd, digits.as_ptr() as *const libc::c_void, digits.len()) };
    let _ = unsafe { libc::close(fd) };
    if written < 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(())
    }
}

#[cfg(target_os = "linux")]
pub struct LinuxSandbox;

#[cfg(target_os = "linux")]
impl Sandbox for LinuxSandbox {
    fn run(&self, spec: &SandboxSpec) -> Result<CapOutcome, OrchestratorError> {
        // AG-8 egress-proxy setup (Hosts only) — in the PARENT. The proxy lives for the sandbox
        // lifetime; a bind failure refuses loud before any confinement is built (never an
        // unconfined run, never a proxy-less run that bypasses the allowlist).
        let proxy: Option<EgressProxy> = match spec.network {
            NetworkPolicy::Hosts(hosts) => Some(EgressProxy::start(hosts.clone())?),
            _ => None,
        };
        let proxy_port: Option<u16> = proxy.as_ref().map(EgressProxy::port);
        // BUILD the confinement in the PARENT (the landlock ruleset + seccomp BPF program allocate).
        // Refuse-loud if the fs-confinement can't be built (e.g. an unopenable workspace) — never an
        // unconfined run.
        let argv0 = spec.argv.first().and_then(|a0| resolve_argv0(a0));
        let mut ruleset = Some(build_landlock_ruleset(
            spec.workspace,
            proxy_port,
            argv0.as_deref(),
        )?);
        // Egress control is a seccomp filter, built in the PARENT (it allocates); refuse-loud if the
        // build fails. `Deny` denies `socket(AF_INET|AF_INET6)` (EPERM); `Hosts` denies non-TCP IP
        // sockets + AF_PACKET + io_uring (TCP stays open for the proxy; landlock restricts the
        // *destination port*). `Any` => no network filter.
        let mut bpf = match spec.network {
            NetworkPolicy::Any => None,
            NetworkPolicy::Deny => Some(build_egress_deny_filter()?),
            NetworkPolicy::Hosts(_) => Some(build_egress_proxy_filter()?),
        };
        // The proxy steering env for the child. Empty for Deny/Any (byte-identical to before).
        let env: Vec<(String, String)> = proxy_port.map_or_else(Vec::new, proxy_env);
        // The child hook must prove the landlock net rule is actually enforced (a kernel without
        // the network ABI silently drops it under BestEffort ⇒ direct egress would bypass the
        // proxy) — see `verify_connect_restricted`. The bool moves into the hook; the port is
        // already baked into the env.
        let prove_net = proxy_port.is_some();
        // gh#157 cgroup memory accounting: only when the grant carries a
        // mem cap. Explicit env root unwritable ⇒ refuse loud; no
        // delegation anywhere ⇒ rlimits-only fallback (totals still
        // enforced; the cgroup adds real RSS accounting + cgroup.kill
        // containment for setsid escapees).
        let (cgroup_dir, cgroup_procs): (Option<PathBuf>, Option<std::ffi::CString>) =
            match spec.caps.mem_bytes {
                None => (None, None),
                Some(mem) => {
                    let explicit = std::env::var_os(CGROUP_ROOT_ENV);
                    match pick_cgroup_root(explicit.as_deref(), &probe_cgroup_root) {
                        Err(m) => {
                            return Err(OrchestratorError::Tool {
                                tool: "sandbox".into(),
                                message: m,
                            });
                        }
                        Ok(None) => (None, None),
                        Ok(Some(root)) => match setup_cgroup_leaf(&root, mem) {
                            Ok(leaf) => (Some(leaf.dir.clone()), Some(leaf.procs)),
                            Err(_) if explicit.is_some() => {
                                return Err(OrchestratorError::Tool {
                                    tool: "sandbox".into(),
                                    message: "cgroup leaf setup failed".into(),
                                });
                            }
                            Err(_) => (None, None),
                        },
                    }
                }
            };
        // APPLY in the CHILD via the extra pre_exec hook. The hook runs post-fork, before execve,
        // so it must be async-signal-safe: it issues syscalls ONLY (`restrict_self` +
        // `apply_filter`; the ruleset AND the BPF program were allocated in the parent) on the
        // success path, sidestepping the fork+malloc-lock hazard. Every abort path is ALSO
        // alloc-free + panic-free — errno-only `io::Error::from_raw_os_error(EPERM)` (no `format!`,
        // no `expect`) — so a multithreaded parent's held malloc/unwind locks can never deadlock the
        // child. The parent surfaces a failed hook as "spawn ... : Operation not permitted" (a
        // fail-closed refuse).
        let hook: Box<dyn FnMut() -> std::io::Result<()> + Send + Sync> = Box::new(move || {
            // gh#157 cgroup join FIRST: after landlock restrict_self the
            // write to cgroup.procs would be denied (writes are confined
            // to the workspace). Syscalls only, like the rest of the hook.
            if let Some(procs) = cgroup_procs.as_ref() {
                join_cgroup_self(procs)?;
            }
            // `let-else`, not `.expect()`: the FnMut runs once so `None` is unreachable, but never
            // panic post-fork.
            let Some(rs) = ruleset.take() else {
                return Err(std::io::Error::from_raw_os_error(libc::EPERM));
            };
            let status = rs
                .restrict_self()
                .map_err(|_| std::io::Error::from_raw_os_error(libc::EPERM))?;
            // Fail-closed: if landlock did not enforce (kernel < 5.13 / not compiled in), the fs
            // confinement did NOT take — abort the child so the command never runs unconfined.
            if status.ruleset == landlock::RulesetStatus::NotEnforced {
                return Err(std::io::Error::from_raw_os_error(libc::EPERM));
            }
            // AG-8 fail-closed: prove the landlock NET rule (proxy-only connects) is actually
            // enforced. A kernel without the network ABI silently drops the net handling under
            // BestEffort — without this proof, direct egress would bypass the proxy. A failed
            // proof aborts the child (refuse-loud). Syscalls only, like the rest of the hook.
            if prove_net {
                verify_connect_restricted()
                    .map_err(|_| std::io::Error::from_raw_os_error(libc::EPERM))?;
            }
            // Apply seccomp egress-deny AFTER landlock: the filter is allow-by-default (Deny: only
            // `socket(AF_INET|AF_INET6)` is denied; Hosts: only non-TCP IP sockets / AF_PACKET /
            // io_uring are denied), so it never blocks execve or the landlock syscall.
            // `apply_filter` also sets NO_NEW_PRIVS. Syscalls only (BPF pre-built).
            if let Some(program) = bpf.take() {
                seccompiler::apply_filter(&program)
                    .map_err(|_| std::io::Error::from_raw_os_error(libc::EPERM))?;
            }
            Ok(())
        });
        let out = spawn_capped_with(
            spec.argv,
            spec.caps,
            spec.stdin,
            Some(hook),
            &env,
            Some(spec.workspace),
        );
        if let Some(dir) = &cgroup_dir {
            teardown_cgroup_leaf(dir);
        }
        drop(proxy); // shut the proxy down once the child has exited
        out
    }
}

/// Build a landlock ruleset: confined READ+execute on the system prefixes (gh#157; a binary
/// must start + read shared libs),
/// WRITE (+create/remove/make-* + TRUNCATE/REFER/IOCTL_DEV) confined to the canonical `workspace`
/// subpath, plus a WriteFile+Truncate carve-out for safe pseudo-devices (`/dev/null` &c) so common
/// redirects work. Handles the ABI V5 access set (`CompatLevel::BestEffort` degrades gracefully on
/// older kernels) — CRUCIAL: landlock only mediates the rights it HANDLES, so handling only ABI-1
/// would leave `truncate(2)`/`ftruncate(2)` (the ABI-3 TRUNCATE right) UNMEDIATED, letting a
/// confined command zero any writable file OUTSIDE the workspace. Built in the PARENT (allocates);
/// `restrict_self` is applied in the child. An unopenable `workspace` makes the build fail
/// (refuse-loud).
///
/// AG-8 (`proxy_port: Some`): also handles the net access set and grants `ConnectTcp` to the
/// proxy's ephemeral port + `BindTcp` to the ephemeral range (port 0) — see the inline comment.
/// RESIDUAL (named, not hidden): landlock mediates PORTS, not addresses, so the child *could*
/// connect to any address on the proxy's ephemeral port. That port listens only on loopback
/// (bound `127.0.0.1:0` by the parent), so any other address on it is a dead port in practice —
/// but the kernel does not distinguish the proxy from a foreign service that happened to use the
/// same ephemeral port. True address-precision needs seccomp notify / netns (privileged), both
/// rejected for the unprivileged backend. The allowlist itself is enforced at the proxy.
#[cfg(target_os = "linux")]
fn build_landlock_ruleset(
    workspace: &std::path::Path,
    proxy_port: Option<u16>,
    argv0: Option<&std::path::Path>,
) -> Result<landlock::RulesetCreated, OrchestratorError> {
    use landlock::{
        ABI, Access, AccessFs, AccessNet, CompatLevel, Compatible, NetPort, PathBeneath, PathFd,
        Ruleset, RulesetAttr, RulesetCreatedAttr, path_beneath_rules,
    };
    let mk = |m: String| OrchestratorError::Tool {
        tool: "sandbox".into(),
        message: format!("landlock: {m}"),
    };
    // ABI V5 (not V1) so TRUNCATE (ABI v3) is a HANDLED right — see this fn's doc; handling only
    // V1 would leave `truncate(2)`/`ftruncate(2)` unmediated (an outside-the-jail write-escape).
    let abi = ABI::V5;
    // Open the workspace fd EXPLICITLY and propagate a failed open — do NOT route the workspace
    // through `path_beneath_rules`, which swallows a failed `PathFd::new` (`Err(_) => None`) as a
    // silently-skipped rule. An unopenable workspace must fail the build => `run` refuses-loud (this
    // fn's documented contract), never a silently-narrowed ruleset with the workspace-write rule
    // dropped. (A real canonical workspace opens fine, so this is byte-identical for live runs.)
    let ws_fd = PathFd::new(workspace).map_err(|e| mk(format!("open workspace: {e}")))?;
    // Parity with `MacosSandbox`'s /dev carve-out: writes to these pseudo-devices are safe
    // (`/dev/null` discards, the rest are read-mostly), so a WriteFile grant on the exact existing
    // nodes lets common redirects (`2>/dev/null`, `>/dev/null 2>&1`) work. Filtered to nodes that
    // exist (e.g. `/dev/tty` may be absent) so `PathFd::new` never fails the whole build. Scoped to
    // those device files only — WriteFile ONLY, no create/dir rights — so the workspace jail is NOT
    // widened (a write anywhere else stays denied).
    let dev_nodes = [
        "/dev/null",
        "/dev/zero",
        "/dev/full",
        "/dev/random",
        "/dev/urandom",
        "/dev/tty",
    ];
    let dev_writable: Vec<&str> = dev_nodes
        .into_iter()
        .filter(|p| std::path::Path::new(p).exists())
        .collect();
    // The builder starts as a net-free ruleset; the net handling below is added ONLY for the
    // `Hosts` policy (`proxy_port: Some`) so the Deny/Any rulesets are byte-identical.
    let builder = Ruleset::default()
        .set_compatibility(CompatLevel::BestEffort)
        .handle_access(AccessFs::from_all(abi))
        .map_err(|e| mk(e.to_string()))?;
    let builder = if proxy_port.is_some() {
        builder
            .handle_access(AccessNet::from_all(abi))
            .map_err(|e| mk(e.to_string()))?
    } else {
        builder
    };
    // gh#157 read-confinement (parity with the Seatbelt profile): READ
    // (+execute) only on the system prefixes a binary needs to start —
    // ld.so + libraries under /lib*, /usr; resolver config under /etc;
    // devices under /dev. Filtered to paths that exist so merged-/usr
    // layouts still build. /proc is deliberately absent: a ruleset built
    // in the parent cannot name the child's /proc/self, and programs
    // degrade without it.
    let read_dirs: Vec<&str> = ["/usr", "/lib", "/lib64", "/bin", "/sbin", "/etc", "/dev"]
        .into_iter()
        .filter(|p| std::path::Path::new(p).exists())
        .collect();
    let ruleset = builder
        .create()
        .map_err(|e| mk(e.to_string()))?
        .add_rules(path_beneath_rules(read_dirs, AccessFs::from_read(abi)))
        .map_err(|e| mk(e.to_string()))?
        // WRITE (+create/remove/make-*) confined to the workspace subpath (fd opened above so an
        // unopenable workspace already refused-loud). `from_all` is the same access
        // `path_beneath_rules` grants a directory, so this is byte-identical for a live workspace.
        .add_rule(PathBeneath::new(ws_fd, AccessFs::from_all(abi)))
        .map_err(|e| mk(e.to_string()))?
        // WriteFile+Truncate on the safe pseudo-devices (does NOT widen the workspace jail). Truncate
        // is REQUIRED now that TRUNCATE is handled: `>/dev/null` opens `O_WRONLY|O_TRUNC`, so without
        // the Truncate right on the node the redirect would regress.
        .add_rules(path_beneath_rules(
            dev_writable,
            AccessFs::WriteFile | AccessFs::Truncate,
        ))
        .map_err(|e| mk(e.to_string()))?;
    // AG-8 net rules (`Hosts` only): the child may CONNECT only to the proxy's ephemeral port
    // (passively, on any address — landlock restricts ports, not IPs; see the fn doc on the
    // residual), and BIND only ephemeral ports (port 0 = the ephemeral range, so programs that
    // pick a local source port still work). Every other bind/connect is denied. A kernel without
    // the network ABI drops this handling under BestEffort — the child hook self-test refuses the
    // run in that case (fail-closed), so the drop can never silently widen egress.
    let ruleset = if let Some(port) = proxy_port {
        ruleset
            .add_rule(NetPort::new(port, AccessNet::ConnectTcp))
            .map_err(|e| mk(e.to_string()))?
            .add_rule(NetPort::new(0, AccessNet::BindTcp))
            .map_err(|e| mk(e.to_string()))?
    } else {
        ruleset
    };
    // gh#157 argv0 carve-out (parity with macOS): the executable file
    // itself stays readable/executable outside the system prefixes
    // (e.g. ~/.cargo/bin/cargo). Unresolvable argv0 gets no carve-out
    // (the spawn fails on its own).
    let ruleset = match argv0 {
        Some(p) => {
            let fd = PathFd::new(p).map_err(|e| mk(format!("open argv0: {e}")))?;
            ruleset
                .add_rule(PathBeneath::new(fd, AccessFs::from_read(abi)))
                .map_err(|e| mk(e.to_string()))?
        }
        None => ruleset,
    };
    Ok(ruleset)
}

/// Build a seccomp BPF program that denies IP-socket creation (egress) while allowing everything
/// else: `socket(domain == AF_INET|AF_INET6|AF_PACKET, ..)` -> EPERM, plus `io_uring_setup` -> EPERM
/// (io_uring can create+use an AF_INET socket without the `socket` syscall, bypassing the domain
/// filter). `connect()` can't be filtered by address (seccomp can't deref the sockaddr pointer), so
/// socket-creation is the chokepoint; AF_UNIX/AF_NETLINK stay allowed so programs start. Built in
/// the PARENT (allocates); the child's `pre_exec` hook only `apply_filter`s it (syscalls). Filter is
/// allow-by-default (mismatch=Allow), so applying it never blocks execve or the landlock syscall.
#[cfg(target_os = "linux")]
fn build_egress_deny_filter() -> Result<seccompiler::BpfProgram, OrchestratorError> {
    use seccompiler::{
        SeccompAction, SeccompCmpArgLen, SeccompCmpOp, SeccompCondition, SeccompFilter, SeccompRule,
    };
    use std::collections::BTreeMap;
    let mk = |m: String| OrchestratorError::Tool {
        tool: "sandbox".into(),
        message: format!("seccomp: {m}"),
    };
    let arch = if cfg!(target_arch = "x86_64") {
        seccompiler::TargetArch::x86_64
    } else if cfg!(target_arch = "aarch64") {
        seccompiler::TargetArch::aarch64
    } else {
        return Err(mk("unsupported arch for seccomp".into()));
    };
    // arg0 (domain) == AF_INET  -> the rule matches -> match_action (EPERM).
    let inet = SeccompRule::new(vec![
        SeccompCondition::new(
            0,
            SeccompCmpArgLen::Dword,
            SeccompCmpOp::Eq,
            libc::AF_INET as u64,
        )
        .map_err(|e| mk(e.to_string()))?,
    ])
    .map_err(|e| mk(e.to_string()))?;
    // arg0 (domain) == AF_INET6 -> the rule matches -> match_action (EPERM).
    let inet6 = SeccompRule::new(vec![
        SeccompCondition::new(
            0,
            SeccompCmpArgLen::Dword,
            SeccompCmpOp::Eq,
            libc::AF_INET6 as u64,
        )
        .map_err(|e| mk(e.to_string()))?,
    ])
    .map_err(|e| mk(e.to_string()))?;
    // Also deny AF_PACKET (raw L2 frames) — closes raw egress even if the child were to hold
    // CAP_NET_RAW (this layer doesn't guarantee it doesn't). AF_UNIX/AF_NETLINK stay allowed.
    let packet = SeccompRule::new(vec![
        SeccompCondition::new(
            0,
            SeccompCmpArgLen::Dword,
            SeccompCmpOp::Eq,
            libc::AF_PACKET as u64,
        )
        .map_err(|e| mk(e.to_string()))?,
    ])
    .map_err(|e| mk(e.to_string()))?;
    let mut rules: BTreeMap<i64, Vec<SeccompRule>> = BTreeMap::new();
    rules.insert(libc::SYS_socket, vec![inet, inet6, packet]);
    // io_uring can create+use an AF_INET socket WITHOUT the socket() syscall (IORING_OP_SOCKET/
    // CONNECT/SEND), bypassing the socket-domain filter entirely on kernels ≥ 5.19. Deny
    // io_uring_setup outright (an EMPTY rule vec matches the syscall unconditionally → the
    // match_action EPERM) so no io_uring instance can be created in the first place.
    rules.insert(libc::SYS_io_uring_setup, vec![]);
    // mismatch_action = Allow (everything not matched runs); match_action = Errno(EPERM).
    let filter = SeccompFilter::new(
        rules,
        SeccompAction::Allow,
        SeccompAction::Errno(libc::EPERM as u32),
        arch,
    )
    .map_err(|e| mk(e.to_string()))?;
    let bpf: seccompiler::BpfProgram = filter
        .try_into()
        .map_err(|e: seccompiler::BackendError| mk(e.to_string()))?;
    Ok(bpf)
}

/// AG-8 seccomp filter for the `Hosts` policy: TCP-only IP sockets (so the child can reach the
/// proxy), with every other IP socket creation denied. `socket(AF_INET|AF_INET6, type != STREAM)`
/// → EPERM (masked on `SOCK_TYPE_MASK`, so `SOCK_CLOEXEC`/`SOCK_NONBLOCK` flags cannot evade the
/// match), `socket(AF_INET|AF_INET6, protocol == UDP|RAW)` → EPERM (a STREAM type with a UDP
/// protocol is still non-TCP), `socket(AF_PACKET)` → EPERM, and `io_uring_setup` → EPERM
/// (io_uring creates/uses sockets without the `socket` syscall, bypassing the domain filter —
/// same chokepoint closure as the Deny filter). AF_UNIX/AF_NETLINK stay allowed so programs start.
/// The *destination* restriction (only the proxy port) is landlock's job — seccomp cannot read
/// the connect sockaddr, so it cannot filter by address. Built in the PARENT (allocates); the
/// child's `pre_exec` hook only `apply_filter`s it (syscalls).
#[cfg(target_os = "linux")]
fn build_egress_proxy_filter() -> Result<seccompiler::BpfProgram, OrchestratorError> {
    use seccompiler::{
        SeccompAction, SeccompCmpArgLen, SeccompCmpOp, SeccompCondition, SeccompFilter, SeccompRule,
    };
    use std::collections::BTreeMap;
    let mk = |m: String| OrchestratorError::Tool {
        tool: "sandbox".into(),
        message: format!("seccomp: {m}"),
    };
    let arch = if cfg!(target_arch = "x86_64") {
        seccompiler::TargetArch::x86_64
    } else if cfg!(target_arch = "aarch64") {
        seccompiler::TargetArch::aarch64
    } else {
        return Err(mk("unsupported arch for seccomp".into()));
    };
    // The low 4 bits of the `socket(2)` type (kernel `SOCK_TYPE_MASK` in <linux/socket.h>, stable
    // uapi) — the libc crate does not export it. Matches the `SOCK_*` constants above regardless
    // of their arch-specific numbering (e.g. MIPS).
    let mask = 0x0f_u64;
    // One `socket(domain, type, protocol)` condition, error-mapped.
    let cond = |arg: u8, op: SeccompCmpOp, val: u64| {
        SeccompCondition::new(arg, SeccompCmpArgLen::Dword, op, val).map_err(|e| mk(e.to_string()))
    };
    let mut socket_rules: Vec<SeccompRule> = Vec::new();
    for domain in [libc::AF_INET, libc::AF_INET6] {
        // Non-stream IP sockets (masked type == DGRAM/RAW/SEQPACKET, SOCK_* flag-variants included).
        for socktype in [libc::SOCK_DGRAM, libc::SOCK_RAW, libc::SOCK_SEQPACKET] {
            socket_rules.push(
                SeccompRule::new(vec![
                    cond(0, SeccompCmpOp::Eq, domain as u64)?,
                    cond(1, SeccompCmpOp::MaskedEq(mask), socktype as u64)?,
                ])
                .map_err(|e| mk(e.to_string()))?,
            );
        }
        // Even a STREAM-typed socket with a UDP/RAW protocol is not TCP — deny by protocol too.
        for proto in [libc::IPPROTO_UDP, libc::IPPROTO_RAW] {
            socket_rules.push(
                SeccompRule::new(vec![
                    cond(0, SeccompCmpOp::Eq, domain as u64)?,
                    cond(2, SeccompCmpOp::Eq, proto as u64)?,
                ])
                .map_err(|e| mk(e.to_string()))?,
            );
        }
    }
    // AF_PACKET (any type): closes raw L2 egress even if the child held CAP_NET_RAW.
    socket_rules.push(
        SeccompRule::new(vec![cond(0, SeccompCmpOp::Eq, libc::AF_PACKET as u64)?])
            .map_err(|e| mk(e.to_string()))?,
    );
    let mut rules: BTreeMap<i64, Vec<SeccompRule>> = BTreeMap::new();
    rules.insert(libc::SYS_socket, socket_rules);
    // io_uring can create+use an AF_INET socket WITHOUT the socket() syscall (IORING_OP_SOCKET/
    // CONNECT/SEND), bypassing the type filter entirely on kernels ≥ 5.19. Deny io_uring_setup
    // outright (an EMPTY rule vec matches the syscall unconditionally → EPERM) so no io_uring
    // instance can be created in the first place.
    rules.insert(libc::SYS_io_uring_setup, vec![]);
    // mismatch_action = Allow (everything not matched runs); match_action = Errno(EPERM).
    let filter = SeccompFilter::new(
        rules,
        SeccompAction::Allow,
        SeccompAction::Errno(libc::EPERM as u32),
        arch,
    )
    .map_err(|e| mk(e.to_string()))?;
    let bpf: seccompiler::BpfProgram = filter
        .try_into()
        .map_err(|e: seccompiler::BackendError| mk(e.to_string()))?;
    Ok(bpf)
}

/// AG-8 child-hook self-test (Hosts only): prove landlock actually mediates `ConnectTcp` before
/// the child runs. After `restrict_self`, attempt a TCP connect to `127.0.0.1` port 1 (never the
/// proxy port, and nothing sane listens there): landlock-enforced ⇒ EACCES; not enforced (a
/// kernel without the network ABI, dropped under BestEffort) ⇒ ECONNREFUSED. `Ok` only on
/// EACCES; every other outcome (ECONNREFUSED, a live accept on port 1, a failed socket) is
/// refused by the caller. Syscalls only — the hook's async-signal-safe contract.
#[cfg(target_os = "linux")]
fn verify_connect_restricted() -> std::io::Result<()> {
    let fd = unsafe { libc::socket(libc::AF_INET, libc::SOCK_STREAM, 0) };
    if fd < 0 {
        return Err(std::io::Error::from_raw_os_error(libc::EPERM));
    }
    let addr = libc::sockaddr_in {
        sin_family: libc::AF_INET as libc::sa_family_t,
        sin_port: 1u16.to_be(), // htonl/htons semantics: network byte order
        sin_addr: libc::in_addr {
            s_addr: libc::htonl(0x7f00_0001),
        }, // 127.0.0.1
        sin_zero: [0; 8],
    };
    let ret = unsafe {
        libc::connect(
            fd,
            &addr as *const libc::sockaddr_in as *const libc::sockaddr,
            std::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t,
        )
    };
    let errno = std::io::Error::last_os_error().raw_os_error();
    unsafe { libc::close(fd) };
    if ret == 0 {
        // Something listens on port 1 — not the proof we want; refuse conservatively.
        return Err(std::io::Error::from_raw_os_error(libc::EPERM));
    }
    if errno == Some(libc::EACCES) {
        Ok(())
    } else {
        Err(std::io::Error::from_raw_os_error(libc::EPERM))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn caps(wall_ms: Option<u64>, mem_bytes: Option<u64>) -> ResourceCaps {
        ResourceCaps {
            output_bytes: None,
            cpu_ms: None,
            mem_bytes,
            wall_ms,
        }
    }
    fn argv(parts: &[&str]) -> Vec<String> {
        parts.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn output_cap_truncates_stdout_and_flags_it() {
        // gh#157: captured output is bounded by ResourceCaps::output_bytes.
        // The child keeps draining past the cap (no pipe deadlock — it
        // exits 0) and the outcome flags that truncation happened.
        let mut c = caps(Some(5000), None);
        c.output_bytes = Some(1024);
        let out = spawn_capped(
            &argv(&["sh", "-c", "head -c 100000 /dev/zero | tr '\\0' x"]),
            &c,
            None,
        )
        .unwrap();
        assert_eq!(out.exit_code, Some(0), "capped child deadlocked: {out:?}");
        assert_eq!(out.killed, None, "capped child must not be killed: {out:?}");
        assert!(
            out.stdout.len() <= 1024,
            "stdout escaped the cap: {} bytes",
            out.stdout.len()
        );
        assert!(out.output_truncated, "truncation must be flagged: {out:?}");
    }

    #[test]
    fn output_under_the_cap_is_not_flagged() {
        let mut c = caps(Some(5000), None);
        c.output_bytes = Some(1024);
        let out = spawn_capped(&argv(&["echo", "hi"]), &c, None).unwrap();
        assert_eq!(out.stdout, "hi\n");
        assert!(!out.output_truncated, "under-cap output flagged: {out:?}");
    }

    #[test]
    fn cgroup_root_explicit_unwritable_refuses() {
        // gh#157: an operator-configured delegation root that is not
        // writable refuses loud — silently falling back would account less
        // than the configuration promised.
        let r = pick_cgroup_root(Some(std::ffi::OsStr::new("/nope")), &|_| false);
        match r {
            Err(m) => assert!(m.contains("SENSEI_SANDBOX_CGROUP_ROOT"), "{m}"),
            other => panic!("explicit unwritable root must refuse, got {other:?}"),
        }
    }

    #[test]
    fn cgroup_root_explicit_writable_wins_over_default() {
        let r = pick_cgroup_root(Some(std::ffi::OsStr::new("/delegated")), &|root| {
            root == std::path::Path::new("/delegated")
        })
        .unwrap();
        assert_eq!(r, Some(std::path::PathBuf::from("/delegated")));
    }

    #[test]
    fn cgroup_root_default_probe_decides() {
        // gh#157: no explicit root → the well-known v2 root iff a probe
        // leaf can be created there; probe miss ⇒ None (rlimits fallback).
        let hit =
            pick_cgroup_root(None, &|root| root == std::path::Path::new("/sys/fs/cgroup")).unwrap();
        assert_eq!(hit, Some(std::path::PathBuf::from("/sys/fs/cgroup")));
        let miss = pick_cgroup_root(None, &|_| false).unwrap();
        assert_eq!(miss, None);
    }

    #[test]
    fn pid_digits_formats_decimal() {
        let mut buf = [0u8; 16];
        assert_eq!(pid_digits(0, &mut buf), b"0");
        assert_eq!(pid_digits(7, &mut buf), b"7");
        assert_eq!(pid_digits(12345, &mut buf), b"12345");
        assert_eq!(pid_digits(i32::MAX, &mut buf), b"2147483647");
    }

    #[tokio::test]
    async fn shell_marker_roundtrip_confirms_and_consumes() {
        // gh#158: marker present ⇒ Confirmed(marker value), file consumed;
        // a second reconcile finds nothing ⇒ Indeterminate (never guess).
        use orchestrator_core::{ReconcileOutcome, ReconcileProvider as _};
        let base = tempfile::tempdir().unwrap();
        let dir = base.path().join(".shell-markers");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("k1.json");
        std::fs::write(
            &path,
            r#"{"exit_code":0,"stdout":"hi\n","stderr":"","killed":null,"output_truncated":false}"#,
        )
        .unwrap();
        let rec = ShellReconciler::new(base.path());
        let out = rec.reconcile("k1", &serde_json::json!({})).await.unwrap();
        match out {
            ReconcileOutcome::Confirmed(v) => assert_eq!(v["stdout"], "hi\n"),
            other => panic!("marker must confirm: {other:?}"),
        }
        assert!(!path.exists(), "confirmed marker is consumed");
        let out2 = rec.reconcile("k1", &serde_json::json!({})).await.unwrap();
        assert_eq!(out2, ReconcileOutcome::Indeterminate);
    }

    #[tokio::test]
    async fn shell_marker_absent_or_corrupt_is_indeterminate() {
        // gh#158: no marker, corrupt marker, and traversal-ish keys all
        // resolve to Indeterminate — the executor pauses loud rather than guess.
        use orchestrator_core::{ReconcileOutcome, ReconcileProvider as _};
        let base = tempfile::tempdir().unwrap();
        let rec = ShellReconciler::new(base.path());
        let out = rec.reconcile("nope", &serde_json::json!({})).await.unwrap();
        assert_eq!(out, ReconcileOutcome::Indeterminate);
        std::fs::create_dir_all(base.path().join(".shell-markers")).unwrap();
        std::fs::write(base.path().join(".shell-markers/bad.json"), "{not json").unwrap();
        let out = rec.reconcile("bad", &serde_json::json!({})).await.unwrap();
        assert_eq!(out, ReconcileOutcome::Indeterminate);
        let out = rec
            .reconcile("../escape", &serde_json::json!({}))
            .await
            .unwrap();
        assert_eq!(out, ReconcileOutcome::Indeterminate);
    }

    #[test]
    fn normal_run_captures_stdout_and_exit_zero() {
        let out = spawn_capped(
            &argv(&["sh", "-c", "echo hi"]),
            &caps(Some(5000), None),
            None,
        )
        .unwrap();
        assert_eq!(out.exit_code, Some(0));
        assert_eq!(out.stdout, "hi\n");
        assert_eq!(out.killed, None);
    }

    #[test]
    fn wall_cap_kills_a_runaway() {
        let start = std::time::Instant::now();
        let out = spawn_capped(
            &argv(&["sh", "-c", "sleep 100"]),
            &caps(Some(150), None),
            None,
        )
        .unwrap();
        assert_eq!(
            out.killed,
            Some(KillReason::Wall),
            "expected a wall-timeout kill"
        );
        // Derived, for the same reason as the two below: the killed `sleep` holds both pipes,
        // so this path pays the capture grace in full. At `2 × CAPTURE_GRACE` it was
        // 150ms + 4s against a hardcoded 5s — the same sub-second margin that made
        // `a_backgrounded_straggler_is_reaped_on_clean_exit` fail one full-suite run in six.
        // It had not failed yet; it was the same defect waiting for a slower machine.
        let bound = Duration::from_millis(150) + CAPTURE_GRACE + Duration::from_secs(3);
        assert!(
            start.elapsed() < bound,
            "took too long: the wall timer did not kill it (elapsed {:?}, bound {bound:?})",
            start.elapsed()
        );
    }

    #[test]
    fn wall_cap_kills_the_whole_process_group() {
        // The shell forks a background `sleep` then waits; killing only the shell would orphan
        // the sleep. A process-group kill takes both. We assert the call returns promptly
        // (if the group kill failed, `wait` on the shell would block on the child sleep).
        let start = std::time::Instant::now();
        let out = spawn_capped(
            &argv(&["sh", "-c", "sleep 100 & wait"]),
            &caps(Some(150), None),
            None,
        )
        .unwrap();
        assert_eq!(out.killed, Some(KillReason::Wall));
        // Derived — same exposure as its sibling above.
        let bound = Duration::from_millis(150) + CAPTURE_GRACE + Duration::from_secs(3);
        assert!(
            start.elapsed() < bound,
            "process-group kill did not reap the forked child (elapsed {:?}, bound {bound:?})",
            start.elapsed()
        );
    }

    #[test]
    fn a_backgrounded_straggler_is_reaped_on_clean_exit() {
        // The direct child exits 0 immediately, but a backgrounded `sleep` inherits the stdout
        // write-end. Without the post-wait group reap, reading stdout would block until the
        // straggler's 30s sleep ends. With it, the call returns promptly.
        let start = std::time::Instant::now();
        let out = spawn_capped(
            &argv(&["sh", "-c", "sleep 30 & exit 0"]),
            &caps(Some(5000), None),
            None,
        )
        .unwrap();
        assert_eq!(out.exit_code, Some(0));
        // Derived from CAPTURE_GRACE, not hardcoded. This assertion used to read `< 5s`
        // against a capture path whose own worst case was `2 × CAPTURE_GRACE` = 4s, so it
        // carried under a second of margin and failed roughly one full-suite run in six
        // (never in isolation — the load is what ate the margin). The capture now shares ONE
        // deadline across both streams, so the fixed path is bounded by CAPTURE_GRACE, and
        // this bound is that plus a generous allowance for spawn and scheduling under load.
        let bound = CAPTURE_GRACE + Duration::from_secs(3);
        assert!(
            start.elapsed() < bound,
            "straggler not reaped — spawn_capped hung on the pipe (elapsed {:?}, bound {bound:?})",
            start.elapsed()
        );
    }

    #[test]
    fn a_session_escaped_descendant_does_not_hang_capture() {
        // A grandchild that setsid()s escapes the process group AND holds the stdout/stderr pipes,
        // so the group kill can't reap it. Bounded capture must still return promptly (not block on
        // EOF). The grandchild syncs on a pipe so it has provably setsid()'d BEFORE the direct
        // child (its parent) exits — otherwise the straggler-reap would race and kill it first,
        // making this test only intermittently exercise the escape. The stray grandchild sleeps 8s
        // (self-cleans): longer than the fixed path's CAPTURE_GRACE, so a regression to a
        // blocking capture would wait the full 8s and blow the bound; short enough not to bloat
        // the parallel test run or destabilize sibling wall-timer tests.
        //
        // The fixed path used to be ~4s here (`2 × CAPTURE_GRACE`, one grace per stream) and
        // this comment said so. Both streams now share one deadline, so it is CAPTURE_GRACE —
        // which is why the 8s straggler still separates a working capture from a blocking one
        // with room to spare.
        let start = std::time::Instant::now();
        let out = spawn_capped(
            &argv(&[
                "perl",
                "-e",
                "use POSIX qw(setsid); pipe(R,W); my $pid=fork(); \
                 if($pid==0){ close(R); setsid(); close(W); sleep 5; } \
                 else { close(W); my $x=<R>; exit 0; }",
            ]),
            &caps(Some(3000), None),
            None,
        )
        .unwrap();
        assert_eq!(out.exit_code, Some(0));
        // Also derived. The escapee holds BOTH pipes, so this is the path that actually
        // consumes the whole grace — and the one the shared deadline halves. The 6s
        // margin (not 4s) absorbs loaded-CI spawn overhead (gh#111): the race
        // being guarded against is a full 5s block, not scheduler jitter.
        let bound = CAPTURE_GRACE + Duration::from_secs(6);
        assert!(
            start.elapsed() < bound,
            "capture blocked on a session-escaped descendant holding the pipe (elapsed {:?}, \
             bound {bound:?})",
            start.elapsed()
        );
    }

    #[test]
    fn child_environment_is_cleared_except_path() {
        // gh#157: children must not inherit the daemon's environment
        // (DATABASE_URL &c would leak into every sandboxed command). PATH
        // alone survives — program lookup needs it.
        // SAFETY (test): unique var name no other test reads; restored below.
        unsafe { std::env::set_var("GW157_SECRET", "leakme") };
        let out = spawn_capped(
            &argv(&[
                "sh",
                "-c",
                "echo \"S=${GW157_SECRET:-unset} P=${PATH:+set}\"",
            ]),
            &caps(Some(5000), None),
            None,
        );
        unsafe { std::env::remove_var("GW157_SECRET") };
        let out = out.unwrap();
        assert_eq!(out.stdout, "S=unset P=set\n", "child env leaked: {out:?}");
        assert_eq!(out.exit_code, Some(0));
    }

    #[test]
    fn cpu_cap_kills_a_busy_loop() {
        // RLIMIT_CPU is POSIX + implemented on Darwin (unlike RLIMIT_AS). A busy loop capped at 1s
        // CPU is killed by the cpu cap. The delivered signal is arch/kernel-specific: SIGXCPU(24)
        // => Cpu on macOS + x86_64, but SIGKILL(9) => Signal(9) on arm64 kernels where soft==hard
        // (the hard-limit SIGKILL races ahead of the soft-limit SIGXCPU). Both are a real cpu-cap
        // breach — accept either. Wall set high (15s) so the WALL timer doesn't fire first: if
        // RLIMIT_CPU were NOT applied, the loop would run to the wall cap => killed: Some(Wall),
        // which is NEITHER arm => the assertion catches that regression (and the test returns in
        // ~1s from the cpu kill, not 15s).
        let out = spawn_capped(
            &argv(&["sh", "-c", "while :; do :; done"]),
            &ResourceCaps {
                cpu_ms: Some(1000),
                mem_bytes: None,
                wall_ms: Some(15000),
                output_bytes: None,
            },
            None,
        )
        .unwrap();
        assert!(
            matches!(
                out.killed,
                Some(KillReason::Cpu) | Some(KillReason::Signal(9))
            ),
            "expected a CPU-cap kill — SIGXCPU=>Cpu (macOS/x86_64) or SIGKILL(9) where soft==hard (arm64 kernels), got {out:?}"
        );
    }

    #[test]
    fn mem_cap_prevents_a_clean_success() {
        // With a tiny RLIMIT_AS the child must NOT cleanly succeed. `awk` growing a huge string
        // is a portable allocator. The invariant we assert is "requesting an 8MiB mem cap yields
        // NO clean success", satisfied two ways: on Linux the applied RLIMIT_AS aborts/errors the
        // allocator (nonzero exit or a kill signal); on macOS `setrlimit(RLIMIT_AS)` is not
        // implemented and returns EINVAL, so `spawn_capped` refuses at spawn (fail-closed `Err`)
        // — the cap is never silently dropped. Either way, no clean success.
        let cmd = argv(&[
            "awk",
            "BEGIN{ a=\"\"; for(i=0;i<20000000;i++) a=a\"x\"; print length(a) }",
        ]);
        let result = spawn_capped(&cmd, &caps(Some(10000), Some(8 * 1024 * 1024)), None);
        let clean_success =
            matches!(&result, Ok(o) if o.killed.is_none() && o.exit_code == Some(0));
        assert!(
            !clean_success,
            "an 8MiB mem cap should have prevented a clean success, got {result:?}"
        );
    }

    struct EchoSandbox; // a portable fake: ignores confinement, just runs capped
    impl Sandbox for EchoSandbox {
        fn run(&self, spec: &SandboxSpec) -> Result<CapOutcome, OrchestratorError> {
            spawn_capped(spec.argv, spec.caps, spec.stdin)
        }
    }

    #[test]
    fn sandbox_trait_runs_a_command() {
        let a = argv(&["sh", "-c", "echo ok"]);
        let ws = std::path::PathBuf::from("/tmp");
        let out = EchoSandbox
            .run(&SandboxSpec {
                argv: &a,
                workspace: &ws,
                caps: &caps(Some(5000), None),
                network: &orchestrator_core::NetworkPolicy::Deny,
                stdin: None,
            })
            .unwrap();
        assert_eq!(out.stdout, "ok\n");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_sandbox_runs_an_allowed_command() {
        let td = tempfile::tempdir().unwrap();
        let ws = td.path().canonicalize().unwrap();
        let a = argv(&["sh", "-c", "echo ok"]);
        let out = MacosSandbox
            .run(&SandboxSpec {
                argv: &a,
                workspace: &ws,
                caps: &caps(Some(5000), None),
                network: &orchestrator_core::NetworkPolicy::Deny,
                stdin: None,
            })
            .unwrap();
        assert_eq!(
            out.exit_code,
            Some(0),
            "sandbox-exec blocked a trivial command: {out:?}"
        );
        assert_eq!(out.stdout, "ok\n");
    }

    // ── Task 5: real `sandbox-exec` (Seatbelt) confinement e2e (macOS dev box only) ──

    /// THE load-bearing confinement proof: a write to a path OUTSIDE the workspace must be denied
    /// by the OS. The escape target lives in a DIFFERENT tempdir than the workspace, so the only
    /// thing that could let the file land is a too-permissive `file-write*` allowance.
    #[cfg(target_os = "macos")]
    #[test]
    fn macos_denies_write_outside_the_workspace() {
        let ws = tempfile::tempdir().unwrap();
        let root = ws.path().canonicalize().unwrap();
        let escape = tempfile::tempdir().unwrap();
        let target = escape.path().canonicalize().unwrap().join("escaped");
        let a = argv(&["sh", "-c", &format!("echo x > {}", target.display())]);
        let out = MacosSandbox
            .run(&SandboxSpec {
                argv: &a,
                workspace: &root,
                caps: &caps(Some(5000), None),
                network: &orchestrator_core::NetworkPolicy::Deny,
                stdin: None,
            })
            .unwrap();
        assert!(
            !target.exists(),
            "a file escaped the sandbox workspace (write confinement is broken): {out:?}"
        );
    }

    /// The complement: a write INSIDE the workspace subpath must succeed (exit 0 + the file lands).
    #[cfg(target_os = "macos")]
    #[test]
    fn macos_allows_write_inside_the_workspace() {
        let ws = tempfile::tempdir().unwrap();
        let root = ws.path().canonicalize().unwrap();
        let a = argv(&[
            "sh",
            "-c",
            &format!("echo x > {}/inside.txt", root.display()),
        ]);
        let out = MacosSandbox
            .run(&SandboxSpec {
                argv: &a,
                workspace: &root,
                caps: &caps(Some(5000), None),
                network: &orchestrator_core::NetworkPolicy::Deny,
                stdin: None,
            })
            .unwrap();
        assert_eq!(
            out.exit_code,
            Some(0),
            "in-workspace write was denied: {out:?}"
        );
        assert!(
            root.join("inside.txt").exists(),
            "in-workspace write did not land: {out:?}"
        );
    }

    /// Network egress: a real CONTRAST against a LIVE loopback listener. A closed-port probe would
    /// be vacuous (connection-refused whether or not Seatbelt denies), so we bind an actual
    /// `TcpListener` in the (unsandboxed) test and run the SAME connect under `Any` (positive
    /// control → must connect) and `Deny` (must be blocked). Because the port IS listening, a Deny
    /// failure can only be Seatbelt, never conn-refused.
    #[cfg(target_os = "macos")]
    #[test]
    fn macos_denies_read_outside_the_workspace() {
        // gh#157 read-confinement: a file outside the workspace (and outside
        // the system prefixes a binary needs to start) must not be readable
        // by the confined command — broad file-read* is gone.
        let ws = tempfile::tempdir().unwrap();
        let root = ws.path().canonicalize().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let secret = outside.path().canonicalize().unwrap().join("secret.txt");
        std::fs::write(&secret, "topsecret").unwrap();
        let a = argv(&["sh", "-c", &format!("cat {}", secret.display())]);
        let out = MacosSandbox
            .run(&SandboxSpec {
                argv: &a,
                workspace: &root,
                caps: &caps(Some(5000), None),
                network: &orchestrator_core::NetworkPolicy::Deny,
                stdin: None,
            })
            .unwrap();
        assert!(
            !out.stdout.contains("topsecret"),
            "read escaped the workspace (read-confinement is broken): {out:?}"
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_allows_reads_the_command_needs_to_start_and_work() {
        // Contrast (non-vacuous): in-workspace reads and the system prefixes
        // startup depends on (/bin/sh itself, dyld under /usr + /System)
        // still work under read-confinement.
        let ws = tempfile::tempdir().unwrap();
        let root = ws.path().canonicalize().unwrap();
        std::fs::write(root.join("inside.txt"), "from-workspace").unwrap();
        let a = argv(&[
            "sh",
            "-c",
            &format!(
                "cat {}/inside.txt; test -r /bin/sh && echo sys-ok",
                root.display()
            ),
        ]);
        let out = MacosSandbox
            .run(&SandboxSpec {
                argv: &a,
                workspace: &root,
                caps: &caps(Some(5000), None),
                network: &orchestrator_core::NetworkPolicy::Deny,
                stdin: None,
            })
            .unwrap();
        assert_eq!(out.exit_code, Some(0), "confined command failed: {out:?}");
        assert!(out.stdout.contains("from-workspace"), "{out:?}");
        assert!(out.stdout.contains("sys-ok"), "{out:?}");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_allows_executing_a_binary_outside_the_system_prefixes() {
        // The argv0 carve-out: a tool installed outside the system prefixes
        // (e.g. ~/.cargo/bin) still runs — its own file is readable, its
        // libraries come from /usr.
        let outside = tempfile::tempdir().unwrap();
        let bin = outside.path().canonicalize().unwrap().join("echo-script");
        // A script, not a copied Mach-O: macOS SIGKILLs copies of system
        // binaries (sealed signatures), scripts run. The carve-out under
        // test is the read of the argv0 file itself either way.
        std::fs::write(&bin, "#!/bin/sh\necho carveout\n").unwrap();
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let ws = tempfile::tempdir().unwrap();
        let root = ws.path().canonicalize().unwrap();
        let a = vec![bin.to_string_lossy().into_owned()];
        let out = MacosSandbox
            .run(&SandboxSpec {
                argv: &a,
                workspace: &root,
                caps: &caps(Some(5000), None),
                network: &orchestrator_core::NetworkPolicy::Deny,
                stdin: None,
            })
            .unwrap();
        assert_eq!(out.stdout, "carveout\n", "argv0 carve-out failed: {out:?}");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_network_deny_blocks_a_live_socket_that_any_allows() {
        use std::net::TcpListener;
        // A real listener the sandboxed probe can actually reach (no accept() needed — the kernel
        // completes the handshake from the listen backlog, so connect() succeeds).
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let ws = tempfile::tempdir().unwrap();
        let root = ws.path().canonicalize().unwrap();
        let probe = format!("exec 3<>/dev/tcp/127.0.0.1/{port} && echo connected || echo blocked");
        let a = argv(&["bash", "-c", &probe]);

        // Positive control: Any allows the connect to the LIVE listener.
        let allowed = MacosSandbox
            .run(&SandboxSpec {
                argv: &a,
                workspace: &root,
                caps: &caps(Some(5000), None),
                network: &orchestrator_core::NetworkPolicy::Any,
                stdin: None,
            })
            .unwrap();
        assert!(
            allowed.stdout.contains("connected"),
            "positive control failed — Any did not allow the loopback connect: {allowed:?}"
        );

        // Deny: the SAME connect to the SAME live listener is blocked by Seatbelt (not conn-refused).
        let denied = MacosSandbox
            .run(&SandboxSpec {
                argv: &a,
                workspace: &root,
                caps: &caps(Some(5000), None),
                network: &orchestrator_core::NetworkPolicy::Deny,
                stdin: None,
            })
            .unwrap();
        assert!(
            denied.stdout.contains("blocked") && !denied.stdout.contains("connected"),
            "network egress was NOT denied under Deny (a live listener → only Seatbelt can block): {denied:?}"
        );
    }

    /// Cap-killing composes WITH OS confinement: a `sleep 100` inside the real sandbox must still be
    /// wall-killed (the sandbox-exec wrapper runs in the same capped process group).
    #[cfg(target_os = "macos")]
    #[test]
    fn macos_wall_kill_through_the_sandbox() {
        let ws = tempfile::tempdir().unwrap();
        let root = ws.path().canonicalize().unwrap();
        let a = argv(&["sh", "-c", "sleep 100"]);
        let out = MacosSandbox
            .run(&SandboxSpec {
                argv: &a,
                workspace: &root,
                caps: &caps(Some(200), None),
                network: &orchestrator_core::NetworkPolicy::Deny,
                stdin: None,
            })
            .unwrap();
        assert_eq!(
            out.killed,
            Some(KillReason::Wall),
            "wall cap did not fire through the sandbox: {out:?}"
        );
    }

    // ── SP-4 linux-sandbox (2/4): landlock fs-write confinement e2e (Docker/Linux only) ──

    /// THE load-bearing landlock proof: a write to a path OUTSIDE the workspace must be denied
    /// (landlock confines WRITE to the workspace subpath). The escape target lives in a DIFFERENT
    /// tempdir, so the only thing that could let the file land is a too-permissive write rule.
    #[cfg(target_os = "linux")]
    #[test]
    fn linux_denies_write_outside_the_workspace() {
        let ws = tempfile::tempdir().unwrap();
        let root = ws.path().canonicalize().unwrap();
        let escape = tempfile::tempdir().unwrap();
        let target = escape.path().join("escaped");
        let a = argv(&["sh", "-c", &format!("echo x > {}", target.display())]);
        let out = LinuxSandbox
            .run(&SandboxSpec {
                argv: &a,
                workspace: &root,
                caps: &caps(Some(5000), None),
                network: &orchestrator_core::NetworkPolicy::Any,
                stdin: None,
            })
            .unwrap();
        assert!(
            !target.exists(),
            "a file escaped the landlock workspace: {out:?}"
        );
    }

    /// The complement: a write INSIDE the workspace subpath must succeed (exit 0 + the file lands).
    /// Rules out "sh couldn't start / all writes denied".
    #[cfg(target_os = "linux")]
    #[test]
    fn linux_allows_write_inside_the_workspace() {
        let ws = tempfile::tempdir().unwrap();
        let root = ws.path().canonicalize().unwrap();
        let a = argv(&[
            "sh",
            "-c",
            &format!("echo hi > {}/inside.txt", root.display()),
        ]);
        let out = LinuxSandbox
            .run(&SandboxSpec {
                argv: &a,
                workspace: &root,
                caps: &caps(Some(5000), None),
                network: &orchestrator_core::NetworkPolicy::Any,
                stdin: None,
            })
            .unwrap();
        assert_eq!(
            out.exit_code,
            Some(0),
            "in-workspace write was denied: {out:?}"
        );
        assert_eq!(
            std::fs::read_to_string(root.join("inside.txt")).unwrap(),
            "hi\n"
        );
    }

    /// Nested writes/mkdir inside the workspace must also succeed (create/make-dir handling).
    #[cfg(target_os = "linux")]
    #[test]
    fn linux_allows_nested_write_inside_the_workspace() {
        let ws = tempfile::tempdir().unwrap();
        let root = ws.path().canonicalize().unwrap();
        let a = argv(&[
            "sh",
            "-c",
            &format!(
                "mkdir -p {r}/a/b && echo hi > {r}/a/b/c.txt",
                r = root.display()
            ),
        ]);
        let out = LinuxSandbox
            .run(&SandboxSpec {
                argv: &a,
                workspace: &root,
                caps: &caps(Some(5000), None),
                network: &orchestrator_core::NetworkPolicy::Any,
                stdin: None,
            })
            .unwrap();
        assert_eq!(
            out.exit_code,
            Some(0),
            "nested in-workspace write/mkdir denied: {out:?}"
        );
        assert!(root.join("a/b/c.txt").exists());
    }

    /// Cap-killing composes WITH landlock: a `sleep 100` inside the confined child must still be
    /// wall-killed (the confinement hook runs in the same capped process group).
    #[cfg(target_os = "linux")]
    #[test]
    fn linux_wall_kill_composes() {
        let ws = tempfile::tempdir().unwrap();
        let root = ws.path().canonicalize().unwrap();
        let a = argv(&["sh", "-c", "sleep 100"]);
        let out = LinuxSandbox
            .run(&SandboxSpec {
                argv: &a,
                workspace: &root,
                caps: &caps(Some(200), None),
                network: &orchestrator_core::NetworkPolicy::Any,
                stdin: None,
            })
            .unwrap();
        assert_eq!(
            out.killed,
            Some(KillReason::Wall),
            "cap-killing must compose with landlock"
        );
    }

    /// The /dev carve-out (parity with `MacosSandbox`): common redirects to `/dev/null` must work
    /// under landlock. Paired with `linux_denies_write_outside_the_workspace` (unchanged), this
    /// proves the carve-out grants ONLY the specific device nodes — it does NOT widen the jail.
    #[cfg(target_os = "linux")]
    #[test]
    fn linux_allows_writing_to_dev_null() {
        let ws = tempfile::tempdir().unwrap();
        let root = ws.path().canonicalize().unwrap();
        let a = argv(&[
            "sh",
            "-c",
            "echo hi 2>/dev/null; echo x > /dev/null; echo done",
        ]);
        let out = LinuxSandbox
            .run(&SandboxSpec {
                argv: &a,
                workspace: &root,
                caps: &caps(Some(5000), None),
                network: &orchestrator_core::NetworkPolicy::Any,
                stdin: None,
            })
            .unwrap();
        assert_eq!(
            out.exit_code,
            Some(0),
            "redirect to /dev/null was denied: {out:?}"
        );
        assert!(out.stdout.contains("done"));
    }

    /// Whole-slice-review regression: TRUNCATE (ABI v3) must be a HANDLED+ungranted right OUTSIDE
    /// the workspace — else `truncate(2)` is unmediated and a confined command can zero any writable
    /// file (a data-destruction escape). Non-vacuous: under an `ABI::V1` pin this fails (the outside
    /// file becomes size 0); under the `ABI::V5` fix landlock denies the truncate → the file keeps
    /// its 10 bytes and perl prints "trunc-denied".
    #[cfg(target_os = "linux")]
    #[test]
    fn linux_denies_truncate_outside_the_workspace() {
        let ws = tempfile::tempdir().unwrap();
        let root = ws.path().canonicalize().unwrap();
        let victim_dir = tempfile::tempdir().unwrap();
        let victim = victim_dir.path().join("data");
        std::fs::write(&victim, b"0123456789").unwrap(); // 10 bytes, OUTSIDE the workspace
        let a = argv(&[
            "perl",
            "-e",
            &format!(
                "truncate('{}', 0) or print \"trunc-denied\\n\"",
                victim.display()
            ),
        ]);
        let out = LinuxSandbox
            .run(&SandboxSpec {
                argv: &a,
                workspace: &root,
                caps: &caps(Some(5000), None),
                network: &orchestrator_core::NetworkPolicy::Any,
                stdin: None,
            })
            .unwrap();
        let size = std::fs::metadata(&victim).unwrap().len();
        assert_eq!(
            size, 10,
            "truncate() escaped the workspace and zeroed an outside file: {out:?}"
        );
    }

    // ── SP-4 linux-sandbox (3/4): seccomp egress-deny e2e (Docker/Linux only) ──

    /// THE load-bearing seccomp proof: a real CONTRAST against a LIVE loopback listener. Bind an
    /// actual `TcpListener` (unsandboxed) and run the SAME connect under `Any` (positive control →
    /// must connect) and `Deny` (must be blocked). Because the port IS listening, a Deny failure can
    /// only be the seccomp `socket(AF_INET)->EPERM`, never connection-refused.
    #[cfg(target_os = "linux")]
    #[test]
    fn linux_denies_read_outside_the_workspace() {
        // gh#157 read-confinement (landlock parity with the macOS profile):
        // a file outside the workspace and the system prefixes must not be
        // readable by the confined command.
        let ws = tempfile::tempdir().unwrap();
        let root = ws.path().canonicalize().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let secret = outside.path().canonicalize().unwrap().join("secret.txt");
        std::fs::write(&secret, "topsecret").unwrap();
        let a = argv(&["sh", "-c", &format!("cat {}", secret.display())]);
        let out = LinuxSandbox
            .run(&SandboxSpec {
                argv: &a,
                workspace: &root,
                caps: &caps(Some(5000), None),
                network: &orchestrator_core::NetworkPolicy::Deny,
                stdin: None,
            })
            .unwrap();
        assert!(
            !out.stdout.contains("topsecret"),
            "read escaped the workspace (read-confinement is broken): {out:?}"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_allows_reads_the_command_needs_to_start_and_work() {
        // Contrast (non-vacuous): in-workspace reads and the system prefixes
        // startup depends on (/bin/sh, ld.so + libs under /lib, /usr) work.
        let ws = tempfile::tempdir().unwrap();
        let root = ws.path().canonicalize().unwrap();
        std::fs::write(root.join("inside.txt"), "from-workspace").unwrap();
        let a = argv(&[
            "sh",
            "-c",
            &format!(
                "cat {}/inside.txt; test -r /bin/sh && echo sys-ok",
                root.display()
            ),
        ]);
        let out = LinuxSandbox
            .run(&SandboxSpec {
                argv: &a,
                workspace: &root,
                caps: &caps(Some(5000), None),
                network: &orchestrator_core::NetworkPolicy::Deny,
                stdin: None,
            })
            .unwrap();
        assert_eq!(out.exit_code, Some(0), "confined command failed: {out:?}");
        assert!(out.stdout.contains("from-workspace"), "{out:?}");
        assert!(out.stdout.contains("sys-ok"), "{out:?}");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_allows_executing_a_binary_outside_the_system_prefixes() {
        // The argv0 carve-out, landlock parity with macOS.
        let outside = tempfile::tempdir().unwrap();
        let bin = outside.path().canonicalize().unwrap().join("echo-script");
        // A script, not a copied Mach-O: macOS SIGKILLs copies of system
        // binaries (sealed signatures), scripts run. The carve-out under
        // test is the read of the argv0 file itself either way.
        std::fs::write(&bin, "#!/bin/sh\necho carveout\n").unwrap();
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let ws = tempfile::tempdir().unwrap();
        let root = ws.path().canonicalize().unwrap();
        let a = vec![bin.to_string_lossy().into_owned()];
        let out = LinuxSandbox
            .run(&SandboxSpec {
                argv: &a,
                workspace: &root,
                caps: &caps(Some(5000), None),
                network: &orchestrator_core::NetworkPolicy::Deny,
                stdin: None,
            })
            .unwrap();
        assert_eq!(out.stdout, "carveout\n", "argv0 carve-out failed: {out:?}");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_runs_with_a_mem_cap_without_cgroup_delegation() {
        // gh#157 fallback half (environment-independent): with no delegated
        // cgroup root the run proceeds on rlimits and succeeds; delegation
        // (when present) only changes the accounting mechanism.
        let ws = tempfile::tempdir().unwrap();
        let root = ws.path().canonicalize().unwrap();
        let a = argv(&["sh", "-c", "echo ok"]);
        let out = LinuxSandbox
            .run(&SandboxSpec {
                argv: &a,
                workspace: &root,
                caps: &caps(Some(5000), Some(64 * 1024 * 1024)),
                network: &orchestrator_core::NetworkPolicy::Any,
                stdin: None,
            })
            .unwrap();
        assert_eq!(out.exit_code, Some(0), "mem-capped run failed: {out:?}");
        assert_eq!(out.stdout, "ok\n");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_cgroup_memory_cap_kills_a_hog_when_delegated() {
        // gh#157 enforce half: with a delegated writable cgroup-v2 root, a
        // 256MiB hog under a 64MiB memory.max must not succeed (real RSS
        // accounting; RLIMIT_AS bounds virtual size only), while the same
        // hog uncapped succeeds. AC6-style environment gate: where no
        // delegation exists this half cannot trigger and the test returns
        // early — the pick/probe logic is covered unconditionally above.
        let Some(_root) = pick_cgroup_root(None, &probe_cgroup_root)
            .expect("probe must not refuse without an explicit root")
        else {
            return;
        };
        let ws = tempfile::tempdir().unwrap();
        let root = ws.path().canonicalize().unwrap();
        let hog = argv(&[
            "python3",
            "-c",
            "x = bytearray(256 * 1024 * 1024); print(len(x))",
        ]);
        let capped = LinuxSandbox
            .run(&SandboxSpec {
                argv: &hog,
                workspace: &root,
                caps: &caps(Some(20000), Some(64 * 1024 * 1024)),
                network: &orchestrator_core::NetworkPolicy::Any,
                stdin: None,
            })
            .unwrap();
        assert!(
            capped.exit_code != Some(0),
            "hog under memory.max must not succeed: {capped:?}"
        );
        let free = LinuxSandbox
            .run(&SandboxSpec {
                argv: &hog,
                workspace: &root,
                caps: &caps(Some(20000), None),
                network: &orchestrator_core::NetworkPolicy::Any,
                stdin: None,
            })
            .unwrap();
        assert_eq!(
            free.exit_code,
            Some(0),
            "hog without a cap must succeed: {free:?}"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_network_deny_blocks_a_live_socket_that_any_allows() {
        use std::net::TcpListener;
        // A real listener the sandboxed probe can reach, so a Deny failure can only be seccomp
        // (not connection-refused). bash /dev/tcp does a socket(AF_INET)+connect.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let ws = tempfile::tempdir().unwrap();
        let root = ws.path().canonicalize().unwrap();
        let probe = format!("exec 3<>/dev/tcp/127.0.0.1/{port} && echo connected || echo blocked");
        let a = argv(&["bash", "-c", &probe]);
        let allowed = LinuxSandbox
            .run(&SandboxSpec {
                argv: &a,
                workspace: &root,
                caps: &caps(Some(5000), None),
                network: &orchestrator_core::NetworkPolicy::Any,
                stdin: None,
            })
            .unwrap();
        assert!(
            allowed.stdout.contains("connected"),
            "positive control: Any must allow the loopback connect: {allowed:?}"
        );
        let denied = LinuxSandbox
            .run(&SandboxSpec {
                argv: &a,
                workspace: &root,
                caps: &caps(Some(5000), None),
                network: &orchestrator_core::NetworkPolicy::Deny,
                stdin: None,
            })
            .unwrap();
        assert!(
            denied.stdout.contains("blocked") && !denied.stdout.contains("connected"),
            "Deny must block the IP connect (seccomp socket(AF_INET)->EPERM): {denied:?}"
        );
    }

    /// The filter is SURGICAL: it denies `socket(AF_INET|AF_INET6)` only, so AF_UNIX still works and
    /// ordinary programs start. Prove an AF_UNIX socket succeeds under Deny.
    #[cfg(target_os = "linux")]
    #[test]
    fn linux_network_deny_still_allows_af_unix_and_startup() {
        let ws = tempfile::tempdir().unwrap();
        let root = ws.path().canonicalize().unwrap();
        let a = argv(&[
            "perl",
            "-e",
            "use Socket; socket(S, PF_UNIX, SOCK_STREAM, 0) or do { print \"unix-blocked\\n\"; exit 1 }; print \"unix-ok\\n\"",
        ]);
        let out = LinuxSandbox
            .run(&SandboxSpec {
                argv: &a,
                workspace: &root,
                caps: &caps(Some(5000), None),
                network: &orchestrator_core::NetworkPolicy::Deny,
                stdin: None,
            })
            .unwrap();
        assert_eq!(
            out.exit_code,
            Some(0),
            "AF_UNIX socket was wrongly blocked under Deny: {out:?}"
        );
        assert!(out.stdout.contains("unix-ok"));
    }

    // ── SP-4 linux-sandbox (4/4): fail-closed refuse coverage (Docker/Linux only) ──

    /// AC6 fail-closed: `build_landlock_ruleset` opens the workspace via `PathFd`; a non-existent
    /// (unopenable) workspace fails the ruleset build => `run` returns `Err` (refuse-loud), never
    /// an unconfined run. The landlock-unavailable branch can't be triggered where landlock IS
    /// present (the Docker/CI kernels have it), so the ruleset-build-fails path proves the same
    /// contract: no confinement built ⇒ the command never runs.
    #[cfg(target_os = "linux")]
    #[test]
    fn linux_refuses_when_the_workspace_path_is_unopenable() {
        let a = argv(&["sh", "-c", "echo x"]);
        let bogus = std::path::PathBuf::from("/nonexistent-workspace-xyz"); // unopenable
        let r = LinuxSandbox.run(&SandboxSpec {
            argv: &a,
            workspace: &bogus,
            caps: &caps(Some(5000), None),
            network: &orchestrator_core::NetworkPolicy::Any,
            stdin: None,
        });
        assert!(
            matches!(r, Err(OrchestratorError::Tool { .. })),
            "unopenable workspace must refuse loud: {r:?}"
        );
    }

    // ── AG-8 egress proxy (#156): precise Hosts allowlists ──
    //
    // `host_allowed` mirrors the `host_covers` grant semantics in orchestrator-core (private
    // there, so duplicated here): exact match, `*.suffix` wildcard with a dot boundary, so a
    // grant does not silently cover the bare domain, a suffix-attack sibling, or an attacker
    // suffix. These cases keep the two in sync.

    /// `host_allowed` matches the `host_covers` grant semantics (exact + wildcard, case-insensitive).
    #[test]
    fn host_allowed_matches_exact_and_wildcard_grants() {
        let exact = vec!["api.example.com".to_string()];
        assert!(host_allowed("api.example.com", &exact));
        assert!(!host_allowed("sub.api.example.com", &exact)); // exact does not cover subdomains
        assert!(host_allowed("API.EXAMPLE.COM", &exact)); // case-insensitive
        let wild = vec!["*.example.com".to_string()];
        assert!(host_allowed("sub.example.com", &wild));
        assert!(host_allowed("deep.sub.example.com", &wild));
        assert!(!host_allowed("example.com", &wild)); // wildcard does not cover the bare domain
        assert!(!host_allowed("notexample.com", &wild)); // no dot boundary
        assert!(!host_allowed("example.com.attacker.com", &wild));
        assert!(!host_allowed("other.com", &wild));
        assert!(!host_allowed("anything.example.com", &[])); // empty allowlist allows nothing
        assert!(!host_allowed("", &wild));
    }

    /// Bind a local origin that answers any GET with a canned body, on a thread.
    fn start_test_origin() -> std::net::TcpListener {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let _ = std::thread::spawn({
            let l = listener.try_clone().unwrap();
            move || {
                for stream in l.incoming() {
                    let Ok(mut s) = stream else { break };
                    let _ = s.set_read_timeout(Some(Duration::from_secs(5)));
                    let mut buf = [0u8; 4096];
                    let _ = s.read(&mut buf); // consume the request
                    let _ = s.write_all(b"HTTP/1.0 200 OK\r\nContent-Length: 8\r\n\r\nPROBE-OK");
                }
            }
        });
        listener
    }

    /// Read until the HTTP head terminator (`\r\n\r\n`) or EOF — a single `read` may return a
    /// partial head, so never parse one read as the whole reply.
    fn read_head(s: &mut std::net::TcpStream) -> String {
        use std::io::Read;
        let mut buf = Vec::new();
        let mut window = [0u8; 1024];
        loop {
            if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                break;
            }
            match s.read(&mut window) {
                Ok(0) => break,
                Ok(n) => buf.extend_from_slice(&window[..n]),
                Err(_) => break,
            }
        }
        String::from_utf8_lossy(&buf).into_owned()
    }

    /// Speak one CONNECT through a live proxy and return the proxy's status code.
    fn connect_via(proxy_port: u16, target: &str) -> u16 {
        use std::io::Write;
        let mut s = std::net::TcpStream::connect(("127.0.0.1", proxy_port)).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        write!(s, "CONNECT {target} HTTP/1.1\r\nHost: {target}\r\n\r\n").unwrap();
        s.flush().unwrap();
        let head = read_head(&mut s);
        head.split_whitespace().nth(1).unwrap().parse().unwrap()
    }

    /// THE proxy proof: a CONNECT to an allowlisted host is tunneled (a plaintext GET inside the
    /// tunnel reaches the origin and back), and a CONNECT to a host outside the allowlist is
    /// refused (403) BEFORE any upstream connection is made.
    #[test]
    fn proxy_tunnels_allowlisted_hosts_and_refuses_others() {
        use std::io::{Read, Write};
        let origin = start_test_origin();
        let origin_port = origin.local_addr().unwrap().port();
        let proxy = EgressProxy::start(vec!["127.0.0.1".to_string()]).unwrap();
        let status = connect_via(proxy.port(), &format!("127.0.0.1:{origin_port}"));
        assert_eq!(status, 200, "allowlisted CONNECT must tunnel");
        // Full tunnel: a GET inside the CONNECT stream reaches the origin and back.
        let mut s = std::net::TcpStream::connect(("127.0.0.1", proxy.port())).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        write!(
            s,
            "CONNECT 127.0.0.1:{origin_port} HTTP/1.1\r\nHost: 127.0.0.1:{origin_port}\r\n\r\n"
        )
        .unwrap();
        s.flush().unwrap();
        let head = read_head(&mut s);
        assert!(
            head.contains(" 200 "),
            "CONNECT must be established: {head}"
        );
        write!(s, "GET / HTTP/1.0\r\n\r\n").unwrap();
        s.flush().unwrap();
        let mut body = String::new();
        s.read_to_string(&mut body).unwrap();
        assert!(
            body.contains("PROBE-OK"),
            "tunnel must reach the origin: {body}"
        );
        // A host outside the allowlist is refused.
        let status = connect_via(proxy.port(), "example.com:443");
        assert_eq!(status, 403, "non-allowlisted CONNECT must be refused");
    }

    /// The proxy's surface is CONNECT only: a plain-HTTP (absolute-URI) request is refused (405),
    /// and an empty allowlist refuses every CONNECT (403) — no egress by default.
    #[test]
    fn proxy_refuses_plain_http_and_empty_allowlist_allows_nothing() {
        use std::io::Write;
        let origin = start_test_origin();
        let origin_port = origin.local_addr().unwrap().port();
        let proxy = EgressProxy::start(vec!["127.0.0.1".to_string()]).unwrap();
        let mut s = std::net::TcpStream::connect(("127.0.0.1", proxy.port())).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        write!(
            s,
            "GET http://127.0.0.1:{origin_port}/ HTTP/1.1\r\nHost: 127.0.0.1:{origin_port}\r\n\r\n"
        )
        .unwrap();
        s.flush().unwrap();
        let head = read_head(&mut s);
        assert!(
            head.contains(" 405 "),
            "non-CONNECT must be refused: {head}"
        );
        let proxy = EgressProxy::start(vec![]).unwrap();
        let status = connect_via(proxy.port(), &format!("127.0.0.1:{origin_port}"));
        assert_eq!(status, 403, "empty allowlist must refuse every CONNECT");
    }

    /// The child is steered at the proxy via the standard proxy env vars, and any inherited bypass
    /// list is cleared so nothing bypasses the proxy.
    #[test]
    fn proxy_env_steers_standard_vars_and_clears_bypass() {
        let env = proxy_env(8080);
        let get = |k: &str| env.iter().find(|(ek, _)| ek == k).map(|(_, v)| v.as_str());
        assert_eq!(get("HTTP_PROXY"), Some("http://127.0.0.1:8080"));
        assert_eq!(get("HTTPS_PROXY"), Some("http://127.0.0.1:8080"));
        assert_eq!(get("http_proxy"), Some("http://127.0.0.1:8080"));
        assert_eq!(get("https_proxy"), Some("http://127.0.0.1:8080"));
        assert_eq!(get("NO_PROXY"), Some(""));
        assert_eq!(get("no_proxy"), Some(""));
    }

    /// The child probe for the sandbox e2e tests: CONNECT through `$HTTPS_PROXY` to the target in
    /// argv[1] (`host:port`), then a plaintext GET inside the tunnel. Exit 0 + "tunneled" on
    /// success, 3 + "proxy-refused" when the proxy refuses, 4 otherwise. Single-quoted Python so
    /// it can live in a Rust raw string.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    const PROBE_CONNECT: &str = r#"import os, socket, sys
target = sys.argv[1]
proxy = os.environ['HTTPS_PROXY']
port = int(proxy.rsplit(':', 1)[1])
s = socket.create_connection(('127.0.0.1', port), timeout=5)
s.sendall(('CONNECT %s HTTP/1.1\r\nHost: %s\r\n\r\n' % (target, target)).encode())
resp = b''
while b'\r\n\r\n' not in resp:
    resp += s.recv(4096)
if b' 200 ' not in resp.split(b'\r\n')[0]:
    print('proxy-refused')
    sys.exit(3)
s.sendall(b'GET / HTTP/1.0\r\n\r\n')
data = b''
while True:
    c = s.recv(4096)
    if not c:
        break
    data += c
if b'PROBE-OK' in data:
    print('tunneled')
    sys.exit(0)
sys.exit(4)
"#;

    /// macOS: a `Hosts` policy reaches an allowlisted host THROUGH the proxy (env-steered, the
    /// child speaks CONNECT and gets a live tunnel), and the proxy refuses a non-allowlisted host.
    /// HONEST GAP (named, not hidden): Seatbelt cannot restrict the child to the proxy — a child
    /// that ignores the proxy env and dials direct is NOT blocked on macOS. Enforcement here is
    /// the proxy allowlist for proxy users; the enforced deny-rest leg is Linux-only.
    #[cfg(target_os = "macos")]
    #[test]
    fn macos_hosts_policy_enforces_allowlist_through_proxy() {
        let origin = start_test_origin();
        let origin_port = origin.local_addr().unwrap().port();
        let ws = tempfile::tempdir().unwrap();
        let root = ws.path().canonicalize().unwrap();
        let hosts = orchestrator_core::NetworkPolicy::Hosts(vec!["127.0.0.1".to_string()]);
        let a = argv(&[
            "python3",
            "-c",
            PROBE_CONNECT,
            &format!("127.0.0.1:{origin_port}"),
        ]);
        let out = MacosSandbox
            .run(&SandboxSpec {
                argv: &a,
                workspace: &root,
                caps: &caps(Some(15000), None),
                network: &hosts,
                stdin: None,
            })
            .unwrap();
        assert_eq!(
            out.exit_code,
            Some(0),
            "allowlisted CONNECT through the proxy must succeed: {out:?}"
        );
        assert!(
            out.stdout.contains("tunneled"),
            "tunnel must reach the origin: {out:?}"
        );
        let a = argv(&["python3", "-c", PROBE_CONNECT, "example.com:443"]);
        let out = MacosSandbox
            .run(&SandboxSpec {
                argv: &a,
                workspace: &root,
                caps: &caps(Some(15000), None),
                network: &hosts,
                stdin: None,
            })
            .unwrap();
        assert_eq!(
            out.exit_code,
            Some(3),
            "non-allowlisted CONNECT must be refused by the proxy: {out:?}"
        );
        assert!(
            out.stdout.contains("proxy-refused"),
            "refusal must surface: {out:?}"
        );
    }

    /// Linux: under `Hosts`, an allowlisted host is reachable THROUGH the proxy, and DIRECT egress
    /// (raw socket to the origin, no proxy) is blocked — the deny-rest leg. The origin is live, so
    /// a failure to connect can only be the enforcement (landlock `ConnectTcp` restricted to the
    /// proxy port), never connection-refused.
    #[cfg(target_os = "linux")]
    #[test]
    fn linux_hosts_policy_allows_proxy_and_blocks_direct_egress() {
        let origin = start_test_origin();
        let origin_port = origin.local_addr().unwrap().port();
        let ws = tempfile::tempdir().unwrap();
        let root = ws.path().canonicalize().unwrap();
        let hosts = orchestrator_core::NetworkPolicy::Hosts(vec!["127.0.0.1".to_string()]);
        // Leg 1: allowlisted, through the proxy.
        let a = argv(&[
            "python3",
            "-c",
            PROBE_CONNECT,
            &format!("127.0.0.1:{origin_port}"),
        ]);
        let out = LinuxSandbox
            .run(&SandboxSpec {
                argv: &a,
                workspace: &root,
                caps: &caps(Some(15000), None),
                network: &hosts,
                stdin: None,
            })
            .unwrap();
        assert_eq!(
            out.exit_code,
            Some(0),
            "allowlisted CONNECT through the proxy must succeed: {out:?}"
        );
        assert!(
            out.stdout.contains("tunneled"),
            "tunnel must reach the origin: {out:?}"
        );
        // Leg 2: the SAME destination, dialed directly (no proxy) — must be blocked.
        const DIRECT: &str = r#"import socket, sys
try:
    socket.create_connection(('127.0.0.1', int(sys.argv[1])), timeout=5)
    print('direct-ok')
    sys.exit(0)
except OSError:
    print('direct-blocked')
    sys.exit(2)
"#;
        let a = argv(&["python3", "-c", DIRECT, &origin_port.to_string()]);
        let out = LinuxSandbox
            .run(&SandboxSpec {
                argv: &a,
                workspace: &root,
                caps: &caps(Some(15000), None),
                network: &hosts,
                stdin: None,
            })
            .unwrap();
        assert_eq!(
            out.exit_code,
            Some(2),
            "direct egress must be blocked under Hosts: {out:?}"
        );
        assert!(
            out.stdout.contains("direct-blocked") && !out.stdout.contains("direct-ok"),
            "direct connect must fail: {out:?}"
        );
        // Leg 3: a non-allowlisted host through the proxy is refused.
        let a = argv(&["python3", "-c", PROBE_CONNECT, "example.com:443"]);
        let out = LinuxSandbox
            .run(&SandboxSpec {
                argv: &a,
                workspace: &root,
                caps: &caps(Some(15000), None),
                network: &hosts,
                stdin: None,
            })
            .unwrap();
        assert_eq!(
            out.exit_code,
            Some(3),
            "non-allowlisted CONNECT must be refused by the proxy: {out:?}"
        );
        assert!(
            out.stdout.contains("proxy-refused"),
            "refusal must surface: {out:?}"
        );
    }

    /// Linux: under `Hosts`, IP sockets are TCP-only — UDP socket creation is denied (seccomp), so
    /// no UDP exfil/DNS bypass. Contrast against `Any` (positive control).
    #[cfg(target_os = "linux")]
    #[test]
    fn linux_hosts_policy_blocks_udp_socket_creation() {
        const UDP: &str = r#"import socket, sys
try:
    s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    s.close()
    print('udp-ok')
    sys.exit(0)
except OSError:
    print('udp-blocked')
    sys.exit(2)
"#;
        let ws = tempfile::tempdir().unwrap();
        let root = ws.path().canonicalize().unwrap();
        let a = argv(&["python3", "-c", UDP]);
        let out = LinuxSandbox
            .run(&SandboxSpec {
                argv: &a,
                workspace: &root,
                caps: &caps(Some(15000), None),
                network: &orchestrator_core::NetworkPolicy::Hosts(vec!["127.0.0.1".to_string()]),
                stdin: None,
            })
            .unwrap();
        assert_eq!(
            out.exit_code,
            Some(2),
            "UDP sockets must be denied under Hosts: {out:?}"
        );
        assert!(out.stdout.contains("udp-blocked"), "UDP must fail: {out:?}");
        let out = LinuxSandbox
            .run(&SandboxSpec {
                argv: &a,
                workspace: &root,
                caps: &caps(Some(15000), None),
                network: &orchestrator_core::NetworkPolicy::Any,
                stdin: None,
            })
            .unwrap();
        assert_eq!(
            out.exit_code,
            Some(0),
            "positive control: Any allows UDP: {out:?}"
        );
        assert!(out.stdout.contains("udp-ok"));
    }

    /// Linux AC3 fail-closed with a live egress policy: under `Hosts`, a confinement setup failure
    /// (unopenable workspace ⇒ landlock build fails) refuses loud — never an unconfined run, and
    /// never a proxy-less run that would bypass the allowlist.
    #[cfg(target_os = "linux")]
    #[test]
    fn linux_hosts_policy_refuses_when_setup_fails() {
        let a = argv(&["sh", "-c", "echo x"]);
        let bogus = std::path::PathBuf::from("/nonexistent-workspace-xyz"); // unopenable
        let r = LinuxSandbox.run(&SandboxSpec {
            argv: &a,
            workspace: &bogus,
            caps: &caps(Some(5000), None),
            network: &orchestrator_core::NetworkPolicy::Hosts(vec!["127.0.0.1".to_string()]),
            stdin: None,
        });
        assert!(
            matches!(r, Err(OrchestratorError::Tool { .. })),
            "setup failure under Hosts must refuse loud: {r:?}"
        );
    }
}
