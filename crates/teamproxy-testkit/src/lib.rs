//! Test helpers shared by every teamproxy crate (dev-dependency only).
//!
//! Two habits replace the ones that made tests fail on a busy machine:
//!
//! - **Ports**: an in-process server binds `127.0.0.1:0` itself and the test reads the port it
//!   got (`local_addr`, `ProxyHandle`, `.server.json`). A port that must be known *before* the
//!   server listens is a [`ReservedPort`]: bound (not listening) for the whole test, then turned
//!   into the listener with [`ReservedPort::listen`] — nobody can take it in between. A port nothing
//!   answers on is [`closed_port`]. A spawned daemon is started with `--port 0` and its
//!   `.server.json` names the port it got; only one whose contract under test is "bind the
//!   configured port" gets a [`daemon_port`] (claimed machine-wide).
//! - **Waits**: wait for the signal that the awaited thing is done ([`wait_until`], a channel, a
//!   `Notify`), never a fixed sleep. Every wait has one generous hang guard, [`HANG_GUARD`], that only
//!   stops a test that would otherwise hang. [`NEVER_HAPPENS`] is the one short limit, only for
//!   waits whose event can never happen (the test asserts the deadline fires).
//!
//! `tests/timing_lint.rs` fails when test code takes the old habits up again.

use std::future::Future;
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::process::{Child, Output};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// The one hang guard every test wait uses: generous, so a slow machine never trips it; a wait
/// that succeeds returns as soon as its signal arrives, so it costs nothing.
pub const HANG_GUARD: Duration = Duration::from_secs(60);

/// The one short limit: only for a wait whose event can never happen in that test (a peer that
/// never answers, a lock nobody releases), where the test asserts the deadline fires. Never for a
/// wait that is expected to succeed.
pub const NEVER_HAPPENS: Duration = Duration::from_millis(300);

/// How often a condition is re-checked while waiting.
const POLL: Duration = Duration::from_millis(10);

/// Wait until `done()` holds, re-checking it; panics naming `what` after [`HANG_GUARD`].
pub async fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
    let start = Instant::now();
    while !done() {
        assert!(start.elapsed() < HANG_GUARD, "timed out after {HANG_GUARD:?} waiting for {what}");
        tokio::time::sleep(POLL).await;
    }
}

/// [`wait_until`] for a condition that needs an `.await` (a status read over HTTP).
pub async fn wait_until_async<F, Fut>(what: &str, mut done: F)
where
    F: FnMut() -> Fut,
    Fut: Future<Output = bool>,
{
    let start = Instant::now();
    while !done().await {
        assert!(start.elapsed() < HANG_GUARD, "timed out after {HANG_GUARD:?} waiting for {what}");
        tokio::time::sleep(POLL).await;
    }
}

/// A program that prints something and then never ends, on every OS and without a script: the
/// running test binary itself, told to run only one of its tests. That test's whole body is
/// [`StandIn::print_and_wait`]; in a normal run it returns at once.
pub struct StandIn {
    pub program: std::path::PathBuf,
    pub args: Vec<String>,
    printed: std::path::PathBuf,
}

impl StandIn {
    /// libtest ignores a `--skip` that matches no test, so it can carry the file to the stand-in.
    const MARK: &'static str = "--skip=stand-in:";

    /// `test`: full path of the test that calls [`StandIn::print_and_wait`].
    pub fn new(test: &str) -> Self {
        static SEQ: AtomicU32 = AtomicU32::new(0);
        let printed = std::env::temp_dir().join(format!(
            "teamproxy-stand-in-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let mark = format!("{}{}", Self::MARK, printed.display());
        Self {
            program: std::env::current_exe().expect("the running test binary"),
            args: vec![test.to_string(), "--exact".to_string(), "--nocapture".to_string(), mark],
            printed,
        }
    }

    pub fn print_and_wait(text: &str) {
        let Some(printed) = std::env::args().find_map(|a| a.strip_prefix(Self::MARK).map(str::to_string)) else {
            return;
        };
        println!("{text}");
        // Renamed into place: a reader never sees the file without the pid.
        let partial = format!("{printed}.tmp");
        std::fs::write(&partial, std::process::id().to_string()).unwrap();
        std::fs::rename(&partial, &printed).unwrap();
        wait_until_blocking("the stand-in to be stopped", || false);
    }

    /// Done once the stand-in has printed its text.
    pub fn has_printed(&self) -> impl Future<Output = ()> {
        let printed = self.printed.clone();
        async move { wait_until("the stand-in to print", || printed.exists()).await }
    }

    /// Its process id, known once it [has printed](Self::has_printed).
    pub fn pid(&self) -> u32 {
        std::fs::read_to_string(&self.printed).unwrap().parse().unwrap()
    }
}

impl Drop for StandIn {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.printed);
    }
}

/// [`wait_until`] for synchronous tests (threads, child processes).
pub fn wait_until_blocking(what: &str, mut done: impl FnMut() -> bool) {
    let start = Instant::now();
    while !done() {
        assert!(start.elapsed() < HANG_GUARD, "timed out after {HANG_GUARD:?} waiting for {what}");
        std::thread::sleep(POLL);
    }
}

/// Await `fut` under [`HANG_GUARD`]; panics naming `what` if it hangs.
pub async fn within<F: Future>(what: &str, fut: F) -> F::Output {
    tokio::time::timeout(HANG_GUARD, fut)
        .await
        .unwrap_or_else(|_| panic!("{what} did not finish within {HANG_GUARD:?}"))
}

/// Await `fut` that must never finish; the [`NEVER_HAPPENS`] deadline firing is the expected
/// outcome. Panics naming `what` if it finished.
pub async fn never_finishes<F: Future>(what: &str, fut: F) {
    assert!(tokio::time::timeout(NEVER_HAPPENS, fut).await.is_err(), "{what} finished but never should");
}

/// Wait for `child` under [`HANG_GUARD`]; past it the child (exact pid) is killed and the test
/// fails instead of hanging.
pub fn wait_child(child: Child) -> Output {
    wait_child_or_kill(child).unwrap_or_else(|| panic!("child did not exit within {HANG_GUARD:?}"))
}

/// [`wait_child`] without the panic (for `Drop` cleanup): `None` when the child had to be killed.
pub fn wait_child_or_kill(mut child: Child) -> Option<Output> {
    let start = Instant::now();
    loop {
        if matches!(child.try_wait(), Ok(Some(_)) | Err(_)) {
            return child.wait_with_output().ok();
        }
        if start.elapsed() > HANG_GUARD {
            let _ = child.kill();
            let _ = child.wait();
            return None;
        }
        std::thread::sleep(POLL);
    }
}

/// A loopback port bound (but not listening) for as long as this value lives: no other socket —
/// another test's `bind(…:0)` or any program — can take it. [`ReservedPort::listen`] turns the
/// very same socket into the server's listener, so a port the test had to know in advance is never
/// released before the server owns it. Until then a connect is refused (Linux, Windows) or left
/// unanswered (macOS) — probe it with a connect timeout, or use [`closed_port`] for a port that
/// must stay closed.
pub struct ReservedPort {
    socket: socket2::Socket,
    port: u16,
}

impl ReservedPort {
    /// Reserve a fresh `127.0.0.1` port.
    pub fn new() -> Self {
        let socket = socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::STREAM, None).unwrap();
        socket.bind(&SocketAddr::from(([127, 0, 0, 1], 0)).into()).unwrap();
        let port = socket.local_addr().unwrap().as_socket().unwrap().port();
        Self { socket, port }
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    /// Start listening on the reserved port (the server now owns it).
    pub fn listen(self) -> TcpListener {
        self.socket.listen(128).unwrap();
        self.socket.into()
    }

    /// [`ReservedPort::listen`] as a tokio listener (call inside a runtime).
    pub fn listen_tokio(self) -> tokio::net::TcpListener {
        let std = self.listen();
        std.set_nonblocking(true).unwrap();
        tokio::net::TcpListener::from_std(std).unwrap()
    }
}

impl Default for ReservedPort {
    fn default() -> Self {
        Self::new()
    }
}

/// A port nothing listens on for the whole test run: connections to it are refused at once and
/// `bind(…:0)` never hands it out. It is the local port of a loopback connection held open until
/// the process exits — not a bound-but-not-listening socket, to which macOS answers a connect with
/// silence (a ~8 s timeout) instead of a refusal. Never hand it to a server that must bind it.
pub fn closed_port() -> u16 {
    // shortcut: on macOS an explicit SO_REUSEADDR bind of this exact port would still succeed; no
    // test binds an ephemeral port by number (servers bind 0 or a ReservedPort, daemons a
    // `daemon_port` below the range), so upgrade only if one ever must.
    static HELD: Mutex<Vec<(TcpListener, TcpStream, TcpStream)>> = Mutex::new(Vec::new());
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    let (server, _) = listener.accept().unwrap();
    let port = client.local_addr().unwrap().port();
    HELD.lock().unwrap_or_else(|e| e.into_inner()).push((listener, client, server));
    port
}

/// The low end of the OS ephemeral port range `bind(…:0)` draws from (Linux reads it from
/// `/proc`; elsewhere the IANA dynamic range macOS and Windows use).
pub fn ephemeral_port_low() -> u32 {
    std::fs::read_to_string("/proc/sys/net/ipv4/ip_local_port_range")
        .ok()
        .and_then(|s| s.split_whitespace().next()?.parse().ok())
        .unwrap_or(49_152)
}

/// A free port for a **separate process** whose contract under test is "bind the configured
/// port" (a daemon started from the config's `proxy.port`). A daemon whose port is not the point
/// is started with `--port 0` and its `.server.json` read instead; in-process servers bind 0 or a
/// [`ReservedPort`]. The port lies below the ephemeral range, which `bind(…:0)` never hands out,
/// and is claimed machine-wide with an OS file lock held until this test process exits, so no
/// other test process (another lane running this suite) picks it meanwhile; each call gives a
/// different port, free on both loopbacks.
pub fn daemon_port() -> u16 {
    let claims_dir = daemon_port_claims_dir();
    let low = ephemeral_port_low();
    claim_daemon_port_in(&claims_dir)
        .unwrap_or_else(|| panic!("no free port below the ephemeral range (starts at {low})"))
}

fn claim_daemon_port_in(claims_dir: &std::path::Path) -> Option<u16> {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    static CLAIMS: Mutex<Vec<std::fs::File>> = Mutex::new(Vec::new());
    let _ = std::fs::create_dir_all(claims_dir);
    let low = ephemeral_port_low();
    let floor = low / 3;
    let span = low - floor;
    let base = std::process::id().wrapping_mul(7919);
    for _ in 0..span {
        let port = (floor + base.wrapping_add(NEXT.fetch_add(1, Ordering::Relaxed)) % span) as u16;
        // The lock dies with its holder, so a crashed run never keeps a port claimed.
        let claim = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(claims_dir.join(port.to_string()));
        let Ok(claim) = claim else { continue };
        if claim.try_lock().is_err() {
            continue;
        }
        let v4_free = TcpListener::bind(("127.0.0.1", port)).is_ok();
        let v6_taken =
            matches!(TcpListener::bind(("::1", port)), Err(e) if e.kind() == std::io::ErrorKind::AddrInUse);
        if v4_free && !v6_taken {
            CLAIMS.lock().unwrap_or_else(|e| e.into_inner()).push(claim);
            return Some(port);
        }
    }
    None
}

/// Where [`daemon_port`] keeps its claim files (empty, one per port it ever looked at — bounded by
/// the range below the ephemeral one). One folder per account: on a shared temp dir another
/// account's folder is not writable here, which would make every port look claimed.
fn daemon_port_claims_dir() -> std::path::PathBuf {
    daemon_port_claims_dir_in(
        &std::env::temp_dir(),
        std::env::var("USER").ok().as_deref(),
        std::env::var("USERNAME").ok().as_deref(),
        std::env::var("LOGNAME").ok().as_deref(),
        std::env::var("HOME").ok().as_deref(),
        std::env::var("USERPROFILE").ok().as_deref(),
    )
}

fn sanitize_account_token(raw: &str) -> String {
    raw.chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        .collect()
}

fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf29ce484222325;
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

fn daemon_port_claims_dir_in(
    temp_dir: &std::path::Path,
    user: Option<&str>,
    username: Option<&str>,
    logname: Option<&str>,
    home: Option<&str>,
    userprofile: Option<&str>,
) -> std::path::PathBuf {
    let account = [user, username, logname]
        .into_iter()
        .flatten()
        .map(sanitize_account_token)
        .find(|s| !s.is_empty())
        .or_else(|| {
            [home, userprofile]
                .into_iter()
                .flatten()
                .map(str::trim)
                .find(|s| !s.is_empty())
                .map(|h| format!("home-{:016x}", fnv1a_64(h.as_bytes())))
        })
        .unwrap_or_else(|| format!("pid-{}", std::process::id()));
    temp_dir.join(format!("teamproxy-testkit-daemon-ports-{account}"))
}

/// Send `request` to `127.0.0.1:port` and read the whole answer until the peer closes, under
/// [`HANG_GUARD`].
pub async fn raw_http(port: u16, request: &[u8]) -> String {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    stream.write_all(request).await.unwrap();
    let mut out = Vec::new();
    let _ = within("reading the whole answer", stream.read_to_end(&mut out)).await;
    String::from_utf8_lossy(&out).to_string()
}

/// True when something accepts connections on `127.0.0.1:port`.
pub fn port_open(port: u16) -> bool {
    TcpStream::connect(("127.0.0.1", port)).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Another listener (a parallel test, any program) binding the reserved port is refused until
    /// `listen` hands the very socket to the server.
    #[test]
    fn a_reserved_port_cannot_be_taken_and_becomes_the_listener() {
        let reserved = ReservedPort::new();
        let port = reserved.port();
        assert!(TcpListener::bind(("127.0.0.1", port)).is_err(), "reserved port {port} was taken");
        let listener = reserved.listen();
        assert_eq!(listener.local_addr().unwrap().port(), port);
        assert!(port_open(port));
    }

    /// The closed port is refused at once (no connect timeout) and neither a plain bind of the
    /// port nor any `bind(…:0)` (every in-process test server) can take it.
    #[test]
    fn a_closed_port_is_refused_at_once_and_never_taken() {
        let ports: Vec<u16> = (0..8).map(|_| closed_port()).collect();
        for &port in &ports {
            let socket = socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::STREAM, None).unwrap();
            let addr: socket2::SockAddr = SocketAddr::from(([127, 0, 0, 1], port)).into();
            assert!(socket.bind(&addr).is_err(), "closed port {port} was taken");
            let started = Instant::now();
            assert!(!port_open(port), "something answered on closed port {port}");
            assert!(started.elapsed() < Duration::from_secs(5), "connect to {port} was not refused at once");
        }
        let fresh: Vec<TcpListener> = (0..256).map(|_| TcpListener::bind("127.0.0.1:0").unwrap()).collect();
        for l in &fresh {
            assert!(!ports.contains(&l.local_addr().unwrap().port()), "bind(:0) handed out a closed port");
        }
    }

    /// Another test process (played by a second lock on the same claim file) can never take a
    /// daemon port this process handed out.
    #[test]
    fn a_daemon_port_is_claimed_machine_wide() {
        let port = daemon_port();
        let claim = daemon_port_claims_dir().join(port.to_string());
        let other = std::fs::OpenOptions::new().write(true).open(claim).unwrap();
        assert!(other.try_lock().is_err(), "daemon port {port} is not claimed");
    }

    /// On a shared temp dir (`/tmp` with no `TMPDIR`) another account's claims folder, which this
    /// account cannot write, never makes every port look claimed: each account has its own.
    #[test]
    fn daemon_port_claims_are_kept_per_account() {
        let dir = daemon_port_claims_dir();
        let name = dir.file_name().unwrap().to_string_lossy().to_string();
        let account = std::env::var("USER").or_else(|_| std::env::var("USERNAME")).unwrap_or_default();
        assert!(name.starts_with("teamproxy-testkit-daemon-ports-"), "{name}");
        assert!(account.is_empty() || name.ends_with(&account), "{name} must name the account {account}");
    }

    #[test]
    fn daemon_port_claims_dir_falls_back_to_logname_and_home_hash_and_avoids_collision() {
        let root = std::env::temp_dir().join(format!("tp-testkit-claims-fallback-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();

        // Reproduce the collision scene: another account already occupies the empty-suffix path
        // (represented as an unwritable non-directory blocker on every OS).
        let shared_collision = root.join("teamproxy-testkit-daemon-ports-");
        std::fs::write(&shared_collision, b"foreign-owner").unwrap();
        assert_eq!(
            claim_daemon_port_in(&shared_collision),
            None,
            "an unwritable/colliding claims path must fail to claim a port"
        );

        // 1) USER/USERNAME absent -> LOGNAME separates this account and claims cleanly.
        let via_logname = daemon_port_claims_dir_in(&root, None, None, Some("ci-worker"), None, None);
        assert_ne!(via_logname, shared_collision);
        assert!(
            via_logname.file_name().unwrap().to_string_lossy().ends_with("ci-worker"),
            "LOGNAME fallback expected: {}",
            via_logname.display()
        );
        assert!(claim_daemon_port_in(&via_logname).is_some());

        // 2) USER/USERNAME/LOGNAME all absent -> HOME hash separates distinct users.
        let home_a = daemon_port_claims_dir_in(&root, None, None, None, Some("/home/alice"), None);
        let home_b = daemon_port_claims_dir_in(&root, None, None, None, Some("/home/bob"), None);
        assert_ne!(home_a, shared_collision);
        assert_ne!(home_b, shared_collision);
        assert_ne!(home_a, home_b, "distinct HOME paths must hash to distinct claim folders");
        assert!(claim_daemon_port_in(&home_a).is_some());

        // 3) Even when every env var is empty/unset, suffix must never be empty.
        let no_env = daemon_port_claims_dir_in(&root, Some(""), None, Some(""), Some(""), None);
        assert_ne!(no_env, shared_collision);
        assert!(claim_daemon_port_in(&no_env).is_some());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_daemon_port_is_below_the_ephemeral_range_distinct_and_bindable() {
        let low = ephemeral_port_low();
        let (a, b) = (daemon_port(), daemon_port());
        assert_ne!(a, b);
        for port in [a, b] {
            assert!(u32::from(port) < low, "daemon port {port} is inside the ephemeral range (starts at {low})");
            TcpListener::bind(("127.0.0.1", port)).unwrap();
        }
    }

    #[tokio::test(start_paused = true)]
    async fn wait_until_returns_on_the_signal_and_never_finishes_fires_on_silence() {
        let flag = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let f = flag.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(30)).await;
            f.store(true, Ordering::SeqCst);
        });
        wait_until("the flag", || flag.load(Ordering::SeqCst)).await;
        never_finishes("a pending future", std::future::pending::<()>()).await;
    }
}
