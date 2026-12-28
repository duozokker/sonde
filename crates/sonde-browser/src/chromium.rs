//! Finding, starting and reliably killing real Chromium processes.

use crate::{
    cdp::{CdpConnection, CdpEvent, CdpTransport, ChromiumBackend, EventFilter, LaunchSpec},
    lock,
};
use async_trait::async_trait;
use serde_json::{Value, json};
use sonde_proto::{ErrorCode, Sensitive, SondeConfig, SondeError, SondeResult};
use std::{
    ffi::OsString,
    os::unix::{ffi::OsStrExt, fs::PermissionsExt},
    path::{Path, PathBuf},
    process::Stdio,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    process::{Child, Command},
    sync::{mpsc, watch},
    time::{Instant, sleep, timeout},
};

const LAUNCH_TIMEOUT: Duration = Duration::from_secs(30);
/// Time a persistent profile gets to flush cookies before the group is killed.
const GRACE: Duration = Duration::from_secs(5);

/// Where Chromium draws.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum DisplayMode {
    /// Headed when `DISPLAY` is set (as in the Docker image), headless otherwise.
    #[default]
    Auto,
    Headless,
    /// On the X server named by `DISPLAY`.
    Headed,
    /// Start a private Xvfb and run headed on it.
    Xvfb,
}

impl DisplayMode {
    /// `SONDE_BROWSER_DISPLAY` = `auto`, `headless`, `headed` or `xvfb`.
    fn from_env() -> SondeResult<Self> {
        match std::env::var("SONDE_BROWSER_DISPLAY").as_deref() {
            Err(_) | Ok("" | "auto") => Ok(Self::Auto),
            Ok("headless") => Ok(Self::Headless),
            Ok("headed") => Ok(Self::Headed),
            Ok("xvfb") => Ok(Self::Xvfb),
            Ok(_) => Err(unavailable(
                "unknown SONDE_BROWSER_DISPLAY",
                "Use auto, headless, headed or xvfb.",
            )),
        }
    }
}

fn unavailable(message: &str, fix: &str) -> SondeError {
    SondeError::new(ErrorCode::BrowserUnavailable, message).with_fix(fix)
}

fn is_executable(p: &Path) -> bool {
    p.metadata()
        .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

/// `configured`, then `SONDE_CHROMIUM_PATH`, then `PATH`, then Playwright's newest build,
/// then on macOS the installed applications.
/// An explicit path that does not work is an error, never a reason to pick another browser.
pub fn discover_chromium(configured: Option<&Path>) -> SondeResult<PathBuf> {
    let env = |k: &str| std::env::var_os(k).filter(|v| !v.is_empty());
    let explicit = configured
        .map(Path::to_owned)
        .or_else(|| env("SONDE_CHROMIUM_PATH").map(PathBuf::from));
    let playwright = env("PLAYWRIGHT_BROWSERS_PATH")
        .map(PathBuf::from)
        .or_else(|| env("HOME").map(|h| Path::new(&h).join(PLAYWRIGHT_CACHE)));
    let explicitly = explicit.is_some();
    discover_in(explicit, env("PATH"), playwright.as_deref()).or_else(|e| {
        // Applications on macOS are not on the PATH.
        MAC_APPS
            .iter()
            .map(PathBuf::from)
            .find(|p| cfg!(target_os = "macos") && !explicitly && is_executable(p))
            .ok_or(e)
    })
}

const PLAYWRIGHT_CACHE: &str = if cfg!(target_os = "macos") {
    "Library/Caches/ms-playwright"
} else {
    ".cache/ms-playwright"
};

const MAC_APPS: [&str; 2] = [
    "/Applications/Chromium.app/Contents/MacOS/Chromium",
    "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
];

/// Where Playwright's archives keep the executable.
const PLAYWRIGHT_BUILDS: &[&str] = if cfg!(target_os = "macos") {
    &[
        "chrome-mac-arm64/Google Chrome for Testing.app/Contents/MacOS/Google Chrome for Testing",
        "chrome-mac-x64/Google Chrome for Testing.app/Contents/MacOS/Google Chrome for Testing",
        "chrome-mac/Chromium.app/Contents/MacOS/Chromium",
    ]
} else {
    &["chrome-linux64/chrome", "chrome-linux/chrome"]
};

fn discover_in(
    explicit: Option<PathBuf>,
    path: Option<OsString>,
    playwright: Option<&Path>,
) -> SondeResult<PathBuf> {
    const FIX: &str = "Install Chromium, or set SONDE_CHROMIUM_PATH to its executable.";
    if let Some(p) = explicit {
        return if is_executable(&p) {
            Ok(p)
        } else {
            Err(unavailable(
                "the configured Chromium path is not an executable file",
                FIX,
            ))
        };
    }
    const NAMES: [&str; 4] = [
        "chromium",
        "chromium-browser",
        "google-chrome-stable",
        "google-chrome",
    ];
    let dirs: Vec<PathBuf> = path
        .iter()
        .flat_map(std::env::split_paths)
        .filter(|d| d.is_absolute())
        .collect();
    let on_path = NAMES
        .iter()
        .flat_map(|n| dirs.iter().map(move |d| d.join(n)))
        .find(|p| is_executable(p));
    if let Some(p) = on_path {
        return Ok(p);
    }
    let mut builds: Vec<(u32, PathBuf)> = playwright
        .and_then(|d| d.read_dir().ok())
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let revision = e
                .file_name()
                .to_str()?
                .strip_prefix("chromium-")?
                .parse()
                .ok()?;
            PLAYWRIGHT_BUILDS
                .iter()
                .map(|rel| e.path().join(rel))
                .find(|p| is_executable(p))
                .map(|p| (revision, p))
        })
        .collect();
    builds.sort();
    builds
        .pop()
        .map(|(_, p)| p)
        .ok_or_else(|| unavailable("no Chromium found", FIX))
}

/// Only Linux keeps shared memory in a file system of limited size.
#[cfg(not(target_os = "linux"))]
fn shared_memory_is_small() -> bool {
    false
}

/// Chromium needs about this much shared memory; Docker's default is 64 MB.
#[cfg(target_os = "linux")]
fn shared_memory_is_small() -> bool {
    let mut s = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    // SAFETY: the path is NUL-terminated and `s` is only read after statvfs succeeded.
    let size = unsafe {
        if libc::statvfs(c"/dev/shm".as_ptr(), s.as_mut_ptr()) != 0 {
            return true;
        }
        let s = s.assume_init();
        s.f_blocks * s.f_frsize
    };
    size < 512 << 20
}

struct Flags<'a> {
    spec: &'a LaunchSpec,
    headless: bool,
    sandbox: bool,
    small_shm: bool,
    /// Chromium's major version.
    major: u32,
}

impl Flags<'_> {
    fn build(&self) -> Vec<OsString> {
        let spec = self.spec;
        let mut profile = OsString::from("--user-data-dir=");
        profile.push(&spec.user_data_dir);
        let mut args: Vec<OsString> = vec![profile];
        let mut add = |s: &str| args.push(s.into());

        // Egress: everything through the validating proxy, or not at all.
        add(&format!("--proxy-server=http://{}", spec.proxy));
        // Chromium would otherwise reach loopback and link-local hosts directly.
        add("--proxy-bypass-list=<-loopback>");
        // The proxy resolves names. A local lookup would leak them and skip its checks.
        add("--host-resolver-rules=MAP * ~NOTFOUND , EXCLUDE 127.0.0.1");
        // Renamed at some point; unknown switches are ignored.
        add("--webrtc-ip-handling-policy=disable_non_proxied_udp");
        add("--force-webrtc-ip-handling-policy=disable_non_proxied_udp");
        add("--disable-quic");

        add("--remote-debugging-port=0");
        for quiet in [
            "--no-first-run",
            "--no-default-browser-check",
            "--no-service-autorun",
            "--no-pings",
            "--disable-background-networking",
            "--disable-breakpad",
            "--disable-client-side-phishing-detection",
            "--disable-component-update",
            "--disable-default-apps",
            "--disable-domain-reliability",
            "--disable-extensions",
            "--disable-search-engine-choice-screen",
            "--disable-sync",
            "--hide-crash-restore-bubble",
            "--metrics-recording-only",
            "--mute-audio",
            "--password-store=basic",
            // MediaRouter would multicast on the local network.
            "--disable-features=MediaRouter,DialMediaRouteProvider,OptimizationHints,Translate,\
             AutofillServerCommunication,InterestFeedContentSuggestions,GlobalMediaControls,\
             NetworkTimeServiceQuerying",
            // Sessions are watched and driven without ever having focus.
            "--disable-background-timer-throttling",
            "--disable-backgrounding-occluded-windows",
            "--disable-renderer-backgrounding",
            // An agent closing the last tab must not end the session.
            "--keep-alive-for-test",
        ] {
            add(quiet);
        }
        add(&format!(
            "--window-size={},{}",
            spec.viewport.width, spec.viewport.height
        ));
        if self.headless {
            add("--headless=new");
        }
        if !self.sandbox {
            add("--no-sandbox");
        }
        if self.small_shm {
            add("--disable-dev-shm-usage");
        }
        if spec.stealth {
            add("--disable-blink-features=AutomationControlled");
        }
        if let Some(ua) = &spec.user_agent {
            add(&format!("--user-agent={ua}"));
        } else if spec.stealth && self.headless {
            // Chrome's reduced user agent, minus the "Headless".
            let system = if cfg!(target_os = "macos") {
                "Macintosh; Intel Mac OS X 10_15_7"
            } else {
                "X11; Linux x86_64"
            };
            add(&format!(
                "--user-agent=Mozilla/5.0 ({system}) AppleWebKit/537.36 \
                 (KHTML, like Gecko) Chrome/{}.0.0.0 Safari/537.36",
                self.major
            ));
        }
        add("about:blank");
        args
    }
}

/// Child environment. Built from scratch: the server's own holds API tokens.
fn child_command(program: &Path) -> Command {
    const KEEP: [&str; 15] = [
        "PATH",
        "HOME",
        "USER",
        "LANG",
        "LC_ALL",
        "TZ",
        "TMPDIR",
        "DISPLAY",
        "XAUTHORITY",
        "XDG_RUNTIME_DIR",
        "XDG_CONFIG_HOME",
        "XDG_CACHE_HOME",
        "FONTCONFIG_PATH",
        "FONTCONFIG_FILE",
        "LD_LIBRARY_PATH",
    ];
    let mut c = Command::new(program);
    c.env_clear()
        .envs(KEEP.iter().filter_map(|k| Some((k, std::env::var_os(k)?))))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        .kill_on_drop(true);
    c
}

/// A child that leads its own process group. Dropping it kills the whole group.
struct Group {
    pgid: libc::pid_t,
    /// Set once the leader is reaped and the group was killed, after which the id may
    /// belong to someone else.
    done: Arc<Mutex<bool>>,
    exited: watch::Receiver<bool>,
}

fn signal_group(pgid: libc::pid_t, signal: libc::c_int) -> bool {
    // SAFETY: plain syscall. pgid > 1 is checked where `Group` is made.
    unsafe { libc::killpg(pgid, signal) == 0 }
}

impl Group {
    /// Must run inside a Tokio runtime.
    fn supervise(mut child: Child) -> SondeResult<Self> {
        let pgid = child
            .id()
            .and_then(|p| libc::pid_t::try_from(p).ok())
            .filter(|p| *p > 1)
            .ok_or_else(|| unavailable("the browser exited at once", "Try again."))?;
        let done = Arc::new(Mutex::new(false));
        let (tx, exited) = watch::channel(false);
        let flag = done.clone();
        tokio::spawn(async move {
            // Runtime shutdown drops this future; the group must not outlive it.
            let reaper = Reaper { pgid, done: flag };
            let _ = child.wait().await;
            drop(reaper);
            tx.send_replace(true);
        });
        Ok(Self { pgid, done, exited })
    }

    fn signal(&self, signal: libc::c_int) {
        if !*lock(&self.done) {
            signal_group(self.pgid, signal);
        }
    }

    async fn wait(&self, limit: Duration) -> bool {
        let mut exited = self.exited.clone();
        // An error means the supervisor is gone, and with it the group.
        timeout(limit, async { drop(exited.wait_for(|e| *e).await) })
            .await
            .is_ok()
    }

    /// Kill everything and wait until no member is left.
    async fn kill(&self) {
        self.signal(libc::SIGKILL);
        self.wait(GRACE).await;
        let end = Instant::now() + Duration::from_secs(2);
        while signal_group(self.pgid, 0) && Instant::now() < end {
            sleep(Duration::from_millis(5)).await;
        }
    }
}

impl Drop for Group {
    fn drop(&mut self) {
        self.signal(libc::SIGKILL);
    }
}

/// Kills what is left of a group when its leader ends.
struct Reaper {
    pgid: libc::pid_t,
    done: Arc<Mutex<bool>>,
}
impl Drop for Reaper {
    fn drop(&mut self) {
        let mut done = lock(&self.done);
        signal_group(self.pgid, libc::SIGKILL);
        *done = true;
    }
}

/// Kill Chromium processes that a killed server left behind in `root` or below it.
/// Call only while holding the lock on `root`: every match is an orphan then.
pub(crate) fn reap_orphans(root: &Path) -> usize {
    let mut killed = 0;
    for pid in processes_using(root) {
        // SAFETY: plain syscall on a pid whose command line was just checked.
        killed += usize::from(unsafe { libc::kill(pid, libc::SIGKILL) } == 0);
    }
    killed
}

#[cfg(target_os = "linux")]
fn processes_using(root: &Path) -> Vec<libc::pid_t> {
    let mut needle = b"--user-data-dir=".to_vec();
    needle.extend_from_slice(root.as_os_str().as_bytes());
    let inside = |arg: &[u8]| {
        let rest = arg.strip_prefix(needle.as_slice());
        rest.is_some_and(|r| r.is_empty() || r.starts_with(b"/"))
    };
    let all = std::fs::read_dir("/proc").into_iter().flatten().flatten();
    all.filter_map(|entry| {
        let pid = entry.file_name().to_str()?.parse().ok()?;
        let cmdline = std::fs::read(entry.path().join("cmdline")).ok()?;
        (pid > 1 && cmdline.split(|b| *b == 0).any(inside)).then_some(pid)
    })
    .collect()
}

/// Without `/proc`, `ps` knows. It joins the arguments with spaces.
#[cfg(not(target_os = "linux"))]
fn processes_using(root: &Path) -> Vec<libc::pid_t> {
    let mut needle = b" --user-data-dir=".to_vec();
    needle.extend_from_slice(root.as_os_str().as_bytes());
    let Ok(ps) = std::process::Command::new("/bin/ps")
        .args(["-axww", "-o", "pid=,command="])
        .output()
    else {
        return Vec::new();
    };
    ps.stdout
        .split(|b| *b == b'\n')
        .filter_map(|line| {
            let end = line.windows(needle.len()).position(|w| w == needle)? + needle.len();
            matches!(line.get(end), None | Some(b'/' | b' ')).then_some(())?;
            let pid = std::str::from_utf8(line).ok()?.split_whitespace().next()?;
            pid.parse().ok().filter(|pid| *pid > 1)
        })
        .collect()
}

/// Starts real Chromium processes.
pub struct RealChromiumBackend {
    configured: Option<PathBuf>,
    display: DisplayMode,
    sandbox: bool,
    /// Executable and major version, once found.
    found: Mutex<Option<(PathBuf, u32)>>,
    xvfb: tokio::sync::Mutex<Option<(Group, String)>>,
}

impl RealChromiumBackend {
    pub fn new(chromium_path: Option<PathBuf>, display: DisplayMode) -> Self {
        Self {
            configured: chromium_path,
            display,
            sandbox: true,
            found: Mutex::default(),
            xvfb: tokio::sync::Mutex::default(),
        }
    }

    /// Reads `SONDE_BROWSER_DISPLAY` and `SONDE_CHROMIUM_NO_SANDBOX=1`. Finding no
    /// Chromium is reported by `launch`, so a search-only server still starts.
    pub fn from_config(config: &SondeConfig) -> SondeResult<Self> {
        let backend = Self::new(config.chromium_path.clone(), DisplayMode::from_env()?);
        if std::env::var("SONDE_CHROMIUM_NO_SANDBOX").as_deref() == Ok("1") {
            tracing::warn!("Chromium's sandbox is off: a browser exploit would own this account");
            return Ok(backend.without_sandbox());
        }
        Ok(backend)
    }

    /// Turn off Chromium's sandbox. Only for hosts that cannot provide one.
    #[must_use]
    pub fn without_sandbox(mut self) -> Self {
        self.sandbox = false;
        self
    }

    async fn executable(&self) -> SondeResult<(PathBuf, u32)> {
        if let Some(f) = lock(&self.found).clone() {
            return Ok(f);
        }
        let exe = discover_chromium(self.configured.as_deref())?;
        let output = child_command(&exe)
            .arg("--version")
            .stdout(Stdio::piped())
            .output();
        let output = timeout(LAUNCH_TIMEOUT, output)
            .await
            .map_err(|_| SondeError::timeout("chromium --version", 30_000))?
            .map_err(|_| unavailable("Chromium could not be started", "Check the executable."))?;
        let major = parse_major(&String::from_utf8_lossy(&output.stdout))
            .ok_or_else(|| unavailable("this is not Chromium", "Check SONDE_CHROMIUM_PATH."))?;
        *lock(&self.found) = Some((exe.clone(), major));
        Ok((exe, major))
    }

    /// `None` means headless.
    async fn display(&self) -> SondeResult<Option<OsString>> {
        let inherited = std::env::var_os("DISPLAY").filter(|d| !d.is_empty());
        match self.display {
            DisplayMode::Headless => Ok(None),
            DisplayMode::Auto => Ok(inherited),
            // macOS has one screen and no DISPLAY.
            DisplayMode::Headed if cfg!(target_os = "macos") => Ok(Some(OsString::new())),
            DisplayMode::Headed => inherited
                .map(Some)
                .ok_or_else(|| unavailable("DISPLAY is not set", "Set DISPLAY, or use xvfb.")),
            DisplayMode::Xvfb => {
                let mut slot = self.xvfb.lock().await;
                if let Some((group, name)) = &*slot
                    && !*group.exited.borrow()
                {
                    return Ok(Some(name.into()));
                }
                let started = start_xvfb().await?;
                let name = started.1.clone();
                *slot = Some(started);
                Ok(Some(name.into()))
            }
        }
    }
}

fn parse_major(version: &str) -> Option<u32> {
    version
        .split_whitespace()
        .find_map(|w| w.split_once('.')?.0.parse().ok())
}

async fn start_xvfb() -> SondeResult<(Group, String)> {
    let failed = || unavailable("Xvfb did not start", "Install xvfb, or use headless.");
    // Xvfb picks a free display and reports it on stdout.
    let mut child = child_command(Path::new("Xvfb"))
        .args([
            "-displayfd",
            "1",
            "-screen",
            "0",
            "1920x1080x24",
            "-nolisten",
            "tcp",
        ])
        .stdout(Stdio::piped())
        .spawn()
        .map_err(|_| failed())?;
    let stdout = child.stdout.take().ok_or_else(failed)?;
    let group = Group::supervise(child)?;
    let mut line = String::new();
    let _ = timeout(
        Duration::from_secs(10),
        BufReader::new(stdout).read_line(&mut line),
    )
    .await;
    let number: u32 = line.trim().parse().map_err(|_| failed())?;
    Ok((group, format!(":{number}")))
}

/// Explain a failed start from Chromium's own output, without repeating that output.
fn launch_error(log: &[String]) -> SondeError {
    let said = |s: &str| log.iter().any(|l| l.contains(s));
    if said("No usable sandbox") || said("SUID sandbox") || said("Failed to move to new namespace")
    {
        return unavailable(
            "Chromium's sandbox needs user namespaces, which this host blocks",
            "Allow them (an AppArmor profile on Ubuntu, docker/seccomp-chromium.json in Docker). \
             As a last resort set SONDE_CHROMIUM_NO_SANDBOX=1.",
        );
    }
    if said("Missing X server") || said("cannot open display") {
        return unavailable(
            "the X display cannot be reached",
            "Check DISPLAY, or set SONDE_BROWSER_DISPLAY=headless.",
        );
    }
    if said("profile appears to be in use") {
        return SondeError::new(ErrorCode::Conflict, "profile is already in use");
    }
    unavailable(
        "Chromium exited while starting",
        "Run it by hand with --headless=new to see why.",
    )
}

fn devtools_url(line: &str) -> Option<url::Url> {
    let url = line.trim().strip_prefix("DevTools listening on ")?;
    let url = url::Url::parse(url).ok()?;
    let loopback = matches!(url.host(), Some(url::Host::Ipv4(ip)) if ip.is_loopback());
    (url.scheme() == "ws" && loopback).then_some(url)
}

#[async_trait]
impl ChromiumBackend for RealChromiumBackend {
    async fn launch(&self, spec: LaunchSpec) -> SondeResult<Arc<dyn CdpTransport>> {
        let (exe, major) = self.executable().await?;
        let display = self.display().await?;
        // Leftovers of a crash, or of a container with another hostname, would make
        // Chromium refuse the profile. The pool guarantees a single user.
        for stale in ["SingletonLock", "SingletonSocket", "SingletonCookie"] {
            let _ = std::fs::remove_file(spec.user_data_dir.join(stale));
        }
        let flags = Flags {
            spec: &spec,
            headless: display.is_none(),
            sandbox: self.sandbox,
            small_shm: shared_memory_is_small(),
            major,
        };
        let mut command = child_command(&exe);
        command.args(flags.build()).stderr(Stdio::piped());
        if let Some(d) = display {
            command.env("DISPLAY", d);
        }
        let mut child = command
            .spawn()
            .map_err(|_| unavailable("Chromium could not be started", "Check the executable."))?;
        let stderr = child.stderr.take();
        let group = Group::supervise(child)?;

        let mut lines = BufReader::new(
            stderr.ok_or_else(|| SondeError::internal("Chromium's stderr is missing"))?,
        )
        .lines();
        let mut log = Vec::new();
        let found = timeout(LAUNCH_TIMEOUT, async {
            while let Ok(Some(line)) = lines.next_line().await {
                if let Some(url) = devtools_url(&line) {
                    return Some(url);
                }
                if log.len() < 100 {
                    log.push(line);
                }
            }
            None
        })
        .await
        .map_err(|_| SondeError::timeout("Chromium start", LAUNCH_TIMEOUT.as_millis() as u64))?;
        let url = found.ok_or_else(|| launch_error(&log))?;
        // Keep the pipe drained. The text can name visited sites, so it is not logged.
        tokio::spawn(async move { while let Ok(Some(_)) = lines.next_line().await {} });

        let connection = CdpConnection::connect(url.as_str()).await?;
        Ok(Arc::new(ChromiumProcess {
            connection,
            group,
            ws_url: url.to_string().into(),
            stopping: AtomicBool::new(false),
        }))
    }
}

struct ChromiumProcess {
    connection: CdpConnection,
    group: Group,
    ws_url: Sensitive,
    stopping: AtomicBool,
}

#[async_trait]
impl CdpTransport for ChromiumProcess {
    async fn call(
        &self,
        session: Option<&str>,
        method: &'static str,
        params: Value,
    ) -> SondeResult<Value> {
        self.connection.call(session, method, params).await
    }
    fn subscribe(&self, filter: EventFilter) -> mpsc::UnboundedReceiver<CdpEvent> {
        self.connection.subscribe(filter)
    }
    fn ws_url(&self) -> Sensitive {
        self.ws_url.clone()
    }
    fn closed(&self) -> watch::Receiver<bool> {
        self.connection.closed()
    }
    async fn shutdown(&self, graceful: bool) {
        if graceful && !self.stopping.swap(true, Ordering::Relaxed) {
            let close = self.connection.call(None, "Browser.close", json!({}));
            let _ = timeout(GRACE, close).await;
            if !self.group.wait(GRACE).await {
                self.group.signal(libc::SIGTERM);
                self.group.wait(Duration::from_secs(2)).await;
            }
        }
        self.group.kill().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sonde_proto::Viewport;

    fn spec() -> LaunchSpec {
        LaunchSpec {
            user_data_dir: "/data/p".into(),
            proxy: ([127, 0, 0, 1], 4321).into(),
            viewport: Viewport::default(),
            stealth: true,
            user_agent: None,
        }
    }
    fn args(spec: &LaunchSpec, headless: bool, sandbox: bool) -> Vec<String> {
        Flags {
            spec,
            headless,
            sandbox,
            small_shm: false,
            major: 161,
        }
        .build()
        .into_iter()
        .map(|a| a.into_string().unwrap())
        .collect()
    }

    #[test]
    fn traffic_cannot_bypass_the_proxy() {
        let a = args(&spec(), true, true);
        for flag in [
            "--proxy-server=http://127.0.0.1:4321",
            "--proxy-bypass-list=<-loopback>",
            "--webrtc-ip-handling-policy=disable_non_proxied_udp",
            "--disable-quic",
            "--user-data-dir=/data/p",
            "--remote-debugging-port=0",
        ] {
            assert!(a.iter().any(|x| x == flag), "{flag}");
        }
    }

    #[test]
    fn stealth_headless_and_sandbox_flags() {
        let has = |a: &[String], s: &str| a.iter().any(|x| x.starts_with(s));
        let a = args(&spec(), true, true);
        assert!(has(&a, "--disable-blink-features=AutomationControlled"));
        assert!(has(&a, "--headless=new"));
        assert!(has(&a, "--user-agent=Mozilla/5.0"));
        assert!(!has(&a, "--no-sandbox"));

        let mut plain = spec();
        plain.stealth = false;
        let a = args(&plain, false, false);
        assert!(!has(&a, "--disable-blink-features"));
        assert!(!has(&a, "--headless"));
        assert!(!has(&a, "--user-agent"));
        assert!(has(&a, "--no-sandbox"));

        plain.user_agent = Some("Mine/1".into());
        assert!(has(&args(&plain, false, true), "--user-agent=Mine/1"));
    }

    #[test]
    fn discovery_order() {
        let tmp = tempfile::tempdir().unwrap();
        let make = |rel: &str, mode: u32| {
            let p = tmp.path().join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(&p, "").unwrap();
            std::fs::set_permissions(&p, PermissionsExt::from_mode(mode)).unwrap();
            p
        };
        let pw = tmp.path().join("pw");
        let none = discover_in(None, None, Some(&pw)).unwrap_err();
        assert_eq!(none.code, ErrorCode::BrowserUnavailable);

        let build = PLAYWRIGHT_BUILDS[0];
        make(&format!("pw/chromium-999/{build}"), 0o755);
        let newest = make(&format!("pw/chromium-1260/{build}"), 0o755);
        make(&format!("pw/chromium-2000/{build}"), 0o644); // incomplete install
        make(&format!("pw/chromium_headless_shell-3000/{build}"), 0o755);
        assert_eq!(discover_in(None, None, Some(&pw)).unwrap(), newest);

        let chrome = make("bin/google-chrome", 0o755);
        let path = Some(tmp.path().join("bin").into_os_string());
        assert_eq!(discover_in(None, path.clone(), Some(&pw)).unwrap(), chrome);
        assert!(discover_in(Some("/nope".into()), path, Some(&pw)).is_err());
    }

    #[test]
    fn parses_chromium_output() {
        assert_eq!(
            parse_major("Google Chrome for Testing 161.0.8219.4 "),
            Some(161)
        );
        assert_eq!(parse_major("Chromium 160.1.2.3 built on Debian"), Some(160));
        assert_eq!(parse_major("bash"), None);
        assert!(
            devtools_url("DevTools listening on ws://127.0.0.1:4/devtools/browser/x").is_some()
        );
        assert!(devtools_url("DevTools listening on ws://10.0.0.1:4/devtools/browser/x").is_none());
        assert!(devtools_url("something else").is_none());
        let e = launch_error(&["x:FATAL: No usable sandbox! secret".into()]);
        assert!(e.message.contains("user namespaces") && !e.message.contains("secret"));
    }

    fn alive(pid: libc::pid_t) -> bool {
        // A zombie still answers kill(0), so ask for its state.
        let ps = std::process::Command::new("ps")
            .args(["-o", "stat=", "-p", &pid.to_string()])
            .output()
            .unwrap();
        !matches!(ps.stdout.trim_ascii().first(), None | Some(b'Z'))
    }

    /// A shell leading a group with a child that ignores SIGTERM.
    async fn family() -> (Group, libc::pid_t) {
        let mut child = child_command(Path::new("/bin/sh"))
            .args(["-c", "(trap '' TERM; sleep 60) & echo $!; wait"])
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut line = String::new();
        BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut line)
            .await
            .unwrap();
        let grandchild = line.trim().parse().unwrap();
        assert!(alive(grandchild));
        (Group::supervise(child).unwrap(), grandchild)
    }

    async fn gone(pid: libc::pid_t) {
        for _ in 0..400 {
            if !alive(pid) {
                return;
            }
            sleep(Duration::from_millis(10)).await;
        }
        panic!("process {pid} survived");
    }

    #[tokio::test]
    async fn the_whole_group_dies_on_kill_drop_and_leader_exit() {
        let (group, child) = family().await;
        group.kill().await;
        gone(child).await;

        let (group, child) = family().await;
        drop(group);
        gone(child).await;

        let (group, child) = family().await;
        // SAFETY: the leader is our own child.
        unsafe { libc::kill(group.pgid, libc::SIGKILL) };
        assert!(group.wait(GRACE).await);
        gone(child).await;
        // The id is free now; a later drop must not signal it.
        assert!(*lock(&group.done));
    }

    #[tokio::test]
    async fn orphans_under_the_data_dir_are_reaped() {
        let tmp = tempfile::tempdir().unwrap();
        let start = |dir: &Path| {
            Command::new("/bin/sh")
                // Waits without a child, which would share the command line until its exec.
                .args(["-c", "read x", "x"])
                .arg(format!("--user-data-dir={}/p", dir.display()))
                .stdin(Stdio::piped())
                .kill_on_drop(true)
                .spawn()
                .unwrap()
        };
        let mut mine = start(tmp.path());
        // Shares the prefix, but is another directory.
        let mut other = start(Path::new(&format!("{}x", tmp.path().display())));
        // The command line appears once exec has happened.
        let mut killed = 0;
        for _ in 0..200 {
            killed = reap_orphans(tmp.path());
            if killed > 0 {
                break;
            }
            sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(killed, 1);
        mine.wait().await.unwrap();
        assert!(other.try_wait().unwrap().is_none());
    }
}
