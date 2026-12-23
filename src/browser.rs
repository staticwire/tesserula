//! Sign-in in a Chromium profile that lives only as long as the sign-in.

use std::ffi::OsString;
use std::os::fd::OwnedFd;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use command_fds::{CommandFdExt, FdMapping};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::net::unix::pipe;
use tokio::process::{Child, Command};
use tokio::sync::watch;

use crate::cdp::{CdpError, Connection};
use crate::jar::{Cookie, Jar, in_site};

/// Google sign-in that returns to `YouTube` once it is done.
pub const SIGN_IN_URL: &str = "https://accounts.google.com/ServiceLogin?service=youtube&continue=https%3A%2F%2Fwww.youtube.com%2F";

/// Variables that Chromium and Xvfb inherit beside `LC_*`; the others can hold secrets.
const INHERITED: [&str; 15] = [
    "PATH",
    "TMPDIR",
    "TZ",
    "LANG",
    "LANGUAGE",
    "FONTCONFIG_FILE",
    "FONTCONFIG_PATH",
    "http_proxy",
    "https_proxy",
    "all_proxy",
    "no_proxy",
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "ALL_PROXY",
    "NO_PROXY",
];

/// How long each step of a shutdown may take before Chromium is killed.
const CLOSE_TIMEOUT: Duration = Duration::from_secs(10);

/// How to run Chromium for a sign-in.
///
/// Chromium and Xvfb inherit only `PATH`, `TMPDIR`, `TZ`, `LANG`, `LANGUAGE`, `LC_*`, the proxy
/// variables, `FONTCONFIG_FILE` and `FONTCONFIG_PATH`; Chromium also `DISPLAY` and `XAUTHORITY`.
#[derive(Debug, Clone)]
pub struct SignInConfig {
    /// Chromium or Chrome binary.
    pub chromium: PathBuf,
    /// Directory that holds the throwaway profile.
    pub work_dir: PathBuf,
    /// First page; the Google sign-in unless a test needs another.
    pub url: String,
    /// X server for Chromium's window: the one in `DISPLAY` when it is set, otherwise a
    /// private one started from this binary. Google refuses sign-ins from headless Chromium,
    /// so Chromium always has a window.
    pub xvfb: PathBuf,
    /// Chromium's sandbox; containers without user namespaces need it off.
    pub sandbox: bool,
    /// Width and height of the window in pixels.
    pub window: (u32, u32),
    /// How long Chromium may take to open its debugging port.
    pub start_timeout: Duration,
    /// How often to look for session cookies.
    pub poll: Duration,
    /// Wait after the session cookies appear, while `YouTube` sets the rest.
    pub settle: Duration,
}

impl SignInConfig {
    #[must_use]
    pub fn new(chromium: impl Into<PathBuf>, work_dir: impl Into<PathBuf>) -> Self {
        Self {
            chromium: chromium.into(),
            work_dir: work_dir.into(),
            url: SIGN_IN_URL.to_owned(),
            xvfb: PathBuf::from("Xvfb"),
            sandbox: true,
            window: (1280, 800),
            start_timeout: Duration::from_secs(30),
            poll: Duration::from_secs(2),
            settle: Duration::from_secs(10),
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum SignInError {
    #[error("cannot start the browser: {0}")]
    Io(#[from] std::io::Error),
    #[error("the browser did not open its debugging port in time")]
    StartTimeout,
    #[error("the browser exited during the sign-in")]
    Exited,
    #[error("the browser has no page")]
    NoPage,
    #[error("browser protocol failed: {0}")]
    Cdp(#[from] CdpError),
}

/// Cookies and user agent of a finished sign-in.
#[derive(Debug, Clone)]
pub struct SignedIn {
    pub jar: Jar,
    /// User agent of the browser that signed in; checks send the same one.
    pub user_agent: String,
}

/// The sign-in tab, attached over CDP for a screencast and for input.
#[derive(Debug, Clone)]
pub struct Page {
    conn: Connection,
    session: String,
    /// Turns true once the cookies of a sign-in are collected.
    done: Arc<watch::Sender<bool>>,
}

impl Page {
    /// Sends `method` to the tab.
    pub async fn call(&self, method: &str, params: Value) -> Result<Value, CdpError> {
        self.conn.call(Some(&self.session), method, params).await
    }

    /// Turns true once the cookies of a sign-in are collected.
    pub(crate) fn done(&self) -> watch::Receiver<bool> {
        self.done.subscribe()
    }

    /// Events of this tab only.
    #[must_use]
    pub fn events(&self) -> PageEvents {
        PageEvents {
            rx: self.conn.events(),
            session: self.session.clone(),
        }
    }
}

/// Stream of the events of one tab.
#[derive(Debug)]
pub struct PageEvents {
    rx: tokio::sync::broadcast::Receiver<Value>,
    session: String,
}

impl PageEvents {
    /// Next event as `(method, params)`, or `None` once the connection is gone.
    pub async fn next(&mut self) -> Option<(String, Value)> {
        loop {
            match self.rx.recv().await {
                Ok(mut v) if v["sessionId"] == self.session.as_str() => {
                    let method = v["method"].as_str().unwrap_or_default().to_owned();
                    return Some((method, v["params"].take()));
                }
                Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                Err(tokio::sync::broadcast::error::RecvError::Closed) => return None,
            }
        }
    }
}

/// Logs where the sign-in tab goes, so an address the browser refuses shows up in the log.
async fn log_navigations(mut events: PageEvents) {
    while let Some((method, params)) = events.next().await {
        let frame = &params["frame"];
        if method != "Page.frameNavigated" || frame.get("parentId").is_some() {
            continue;
        }
        if let Some(url) = frame["unreachableUrl"].as_str() {
            tracing::warn!(
                url = without_query(url),
                "the sign-in tab cannot open an address"
            );
        } else {
            let url = frame["url"].as_str().unwrap_or_default();
            tracing::debug!(
                url = without_query(url),
                "the sign-in tab opened an address"
            );
        }
    }
}

/// `url` without its query and fragment, which can carry sign-in tokens.
fn without_query(url: &str) -> &str {
    url.split(['?', '#']).next().unwrap_or(url)
}

/// Attaches to the first tab, which can show up a moment after the debugging pipe, and
/// starts logging where it goes.
async fn attach(conn: &Connection) -> Result<Page, SignInError> {
    let mut target = None;
    for _ in 0..50 {
        let targets = conn.call(None, "Target.getTargets", json!({})).await?;
        target = targets["targetInfos"]
            .as_array()
            .and_then(|t| t.iter().find(|t| t["type"] == "page"))
            .cloned();
        if target.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let target = target.ok_or(SignInError::NoPage)?;
    let attached = conn
        .call(
            None,
            "Target.attachToTarget",
            json!({ "targetId": target["targetId"], "flatten": true }),
        )
        .await?;
    let page = Page {
        conn: conn.clone(),
        session: attached["sessionId"]
            .as_str()
            .unwrap_or_default()
            .to_owned(),
        done: Arc::new(watch::channel(false).0),
    };
    page.call("Page.enable", json!({})).await?;
    // Keyboard input reaches only a focused page, and the user types in another window.
    page.call(
        "Emulation.setFocusEmulationEnabled",
        json!({ "enabled": true }),
    )
    .await?;
    tokio::spawn(log_navigations(page.events()));
    Ok(page)
}

/// Running Chromium that waits for the user to sign in.
#[derive(Debug)]
pub struct SignIn {
    config: SignInConfig,
    child: Child,
    conn: Connection,
    page: Page,
    user_agent: String,
    xvfb: Option<Xvfb>,
    // Dropped last: Chromium has to exit before its profile goes away.
    _profile: tempfile::TempDir,
}

impl SignIn {
    /// Starts Chromium with a fresh profile on [`SignInConfig::url`].
    pub async fn start(config: SignInConfig) -> Result<Self, SignInError> {
        let profile = tempfile::Builder::new()
            .prefix("profile-")
            .tempdir_in(&config.work_dir)?;
        // The pipes reach only this process; a debugging port is open to every local user.
        let (browser_reads, to_browser) = std::io::pipe()?;
        let (from_browser, browser_writes) = std::io::pipe()?;
        let mut cmd = chromium_command(&config, profile.path());
        cmd.fd_mappings(vec![
            FdMapping {
                parent_fd: OwnedFd::from(browser_reads),
                child_fd: 3,
            },
            FdMapping {
                parent_fd: OwnedFd::from(browser_writes),
                child_fd: 4,
            },
        ])
        .map_err(|e| SignInError::Io(std::io::Error::other(e)))?;
        let xvfb = if let Some(display) = std::env::var_os("DISPLAY") {
            cmd.env("DISPLAY", display);
            if let Some(auth) = std::env::var_os("XAUTHORITY") {
                cmd.env("XAUTHORITY", auth);
            }
            None
        } else {
            let xvfb = tokio::time::timeout(
                config.start_timeout,
                Xvfb::start(&config.xvfb, &config.work_dir, config.window),
            )
            .await
            .map_err(|_| SignInError::StartTimeout)??;
            cmd.env("DISPLAY", &xvfb.display)
                .env("XAUTHORITY", xvfb.auth.path());
            Some(xvfb)
        };
        let mut child = cmd.spawn()?;
        // The child holds its own copies of fd 3 and 4 now; these would keep the pipes
        // open after Chromium exits.
        drop(cmd);
        let conn = Connection::new(
            pipe::Sender::from_owned_fd(OwnedFd::from(to_browser))?,
            pipe::Receiver::from_owned_fd(OwnedFd::from(from_browser))?,
        );
        let version = match tokio::time::timeout(
            config.start_timeout,
            conn.call(None, "Browser.getVersion", json!({})),
        )
        .await
        {
            Ok(Ok(version)) => version,
            Ok(Err(e)) => {
                let _ = child.kill().await;
                return Err(match e {
                    CdpError::Closed => SignInError::Exited,
                    e => e.into(),
                });
            }
            Err(_) => {
                let _ = child.kill().await;
                return Err(SignInError::StartTimeout);
            }
        };
        let user_agent = version["userAgent"].as_str().unwrap_or_default().to_owned();

        let page = attach(&conn).await?;
        Ok(Self {
            config,
            child,
            page,
            conn,
            user_agent,
            xvfb,
            _profile: profile,
        })
    }

    /// Sign-in tab, for a screencast and for input.
    #[must_use]
    pub fn page(&self) -> &Page {
        &self.page
    }

    /// Waits until the profile holds a `YouTube` session, then exports it and closes Chromium.
    pub async fn finish(mut self) -> Result<SignedIn, SignInError> {
        let result = self.wait_for_session().await;
        self.close().await;
        result
    }

    /// Same as [`Self::finish`], but closes Chromium and returns `None` once `cancel` completes.
    pub async fn finish_until(
        mut self,
        cancel: impl Future<Output = ()>,
    ) -> Result<Option<SignedIn>, SignInError> {
        let result = tokio::select! {
            r = self.wait_for_session() => r.map(Some),
            () = cancel => Ok(None),
        };
        self.close().await;
        result
    }

    /// Closes Chromium and deletes the profile without a sign-in.
    pub async fn cancel(mut self) {
        self.close().await;
    }

    async fn cookies(&self) -> Result<Jar, SignInError> {
        let answer = self
            .conn
            .call(None, "Storage.getCookies", json!({}))
            .await?;
        let cookies: Vec<CdpCookie> =
            serde_json::from_value(answer["cookies"].clone()).unwrap_or_default();
        Ok(to_jar(cookies))
    }

    async fn wait_for_session(&mut self) -> Result<SignedIn, SignInError> {
        loop {
            tokio::select! {
                () = tokio::time::sleep(self.config.poll) => {}
                _ = self.child.wait() => return Err(SignInError::Exited),
            }
            if self.cookies().await?.has_session() {
                break;
            }
        }
        tokio::time::sleep(self.config.settle).await;
        let signed_in = SignedIn {
            jar: self.cookies().await?,
            user_agent: self.user_agent.clone(),
        };
        self.page.done.send_replace(true);
        Ok(signed_in)
    }

    /// Asks Chromium to close, then kills it; every step has a time limit.
    async fn close(&mut self) {
        if !matches!(self.child.try_wait(), Ok(Some(_))) {
            let _ = tokio::time::timeout(
                CLOSE_TIMEOUT,
                self.conn.call(None, "Browser.close", json!({})),
            )
            .await;
            if tokio::time::timeout(CLOSE_TIMEOUT, self.child.wait())
                .await
                .is_err()
            {
                let _ = self.child.kill().await;
            }
        }
        if let Some(xvfb) = self.xvfb.as_mut() {
            let _ = xvfb.child.kill().await;
        }
    }
}

/// Command line of the sign-in browser, with the profile, the debugging pipe and the first page.
fn chromium_command(config: &SignInConfig, profile: &std::path::Path) -> Command {
    let (width, height) = config.window;
    let mut cmd = Command::new(&config.chromium);
    cmd.env_clear()
        .envs(inherited(std::env::vars_os()))
        // Chromium writes under HOME, which is read-only or missing for a service user.
        .env("HOME", profile)
        .arg(format!("--user-data-dir={}", profile.display()))
        .arg("--remote-debugging-pipe")
        // The pipe marks the browser as automated (navigator.webdriver), and Google
        // refuses to sign in such a browser.
        .arg("--disable-blink-features=AutomationControlled")
        .args([
            "--no-first-run",
            "--no-default-browser-check",
            "--password-store=basic",
            "--disable-dev-shm-usage",
            // The window sits behind other windows or on a virtual screen, and Chromium
            // stops painting such windows, which stalls the screencast.
            "--disable-backgrounding-occluded-windows",
            "--disable-renderer-backgrounding",
            "--disable-background-timer-throttling",
        ])
        .arg(format!("--window-size={width},{height}"));
    if !config.sandbox {
        cmd.arg("--no-sandbox");
    }
    cmd.arg(&config.url)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    cmd
}

/// Variables of `vars` that Chromium and Xvfb inherit.
fn inherited(
    vars: impl Iterator<Item = (OsString, OsString)>,
) -> impl Iterator<Item = (OsString, OsString)> {
    vars.filter(|(name, _)| {
        INHERITED.iter().any(|inherited| name == inherited)
            || name.as_encoded_bytes().starts_with(b"LC_")
    })
}

/// Private X server: only clients with its random cookie may connect, so other local
/// users cannot watch or type into the sign-in.
#[derive(Debug)]
struct Xvfb {
    child: Child,
    /// Display name, such as `:2`.
    display: String,
    /// Xauthority file with the cookie, mode 0600.
    auth: tempfile::NamedTempFile,
}

impl Xvfb {
    async fn start(
        binary: &std::path::Path,
        dir: &std::path::Path,
        (width, height): (u32, u32),
    ) -> Result<Self, SignInError> {
        let mut cookie = [0u8; 16];
        getrandom::fill(&mut cookie).map_err(|e| SignInError::Io(std::io::Error::other(e)))?;
        let mut auth = tempfile::Builder::new().prefix("xauth-").tempfile_in(dir)?;
        std::io::Write::write_all(auth.as_file_mut(), &xauthority(&cookie))?;
        let mut child = Command::new(binary)
            .env_clear()
            .envs(inherited(std::env::vars_os()))
            .args(["-displayfd", "1", "-nolisten", "tcp", "-auth"])
            .arg(auth.path())
            .args(["-screen", "0"])
            .arg(format!("{width}x{height}x24"))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()?;
        let stdout = child.stdout.take().ok_or(SignInError::Exited)?;
        // -displayfd writes the display number once the server accepts clients.
        let Some(number) = BufReader::new(stdout).lines().next_line().await? else {
            return Err(SignInError::Exited);
        };
        Ok(Self {
            child,
            display: format!(":{}", number.trim()),
            auth,
        })
    }
}

/// One Xauthority entry for `MIT-MAGIC-COOKIE-1` that matches any host and display.
fn xauthority(cookie: &[u8; 16]) -> Vec<u8> {
    const FAMILY_WILD: u16 = 0xffff;
    let mut out = FAMILY_WILD.to_be_bytes().to_vec();
    for field in [&b""[..], b"", b"MIT-MAGIC-COOKIE-1", cookie] {
        #[allow(clippy::cast_possible_truncation)]
        out.extend_from_slice(&(field.len() as u16).to_be_bytes());
        out.extend_from_slice(field);
    }
    out
}

/// Fields of a CDP `Network.Cookie` that the jar needs.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CdpCookie {
    name: String,
    value: String,
    domain: String,
    path: String,
    expires: f64,
    http_only: bool,
    secure: bool,
    session: bool,
}

/// Keeps the `YouTube` and Google cookies; other sites have no say in the session.
fn to_jar(cookies: Vec<CdpCookie>) -> Jar {
    let mut jar = Jar::new();
    for c in cookies {
        if !(in_site(&c.domain, "youtube.com") || in_site(&c.domain, "google.com")) {
            continue;
        }
        #[allow(clippy::cast_possible_truncation)]
        let expires = if c.session || c.expires <= 0.0 {
            0
        } else {
            c.expires as i64
        };
        jar.insert(Cookie {
            domain: c.domain,
            path: c.path,
            name: c.name,
            value: c.value,
            secure: c.secure,
            http_only: c.http_only,
            expires,
        });
    }
    jar
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn logged_addresses_drop_query_and_fragment() {
        assert_eq!(
            without_query("https://accounts.google.com/CheckCookie?continue=x#y"),
            "https://accounts.google.com/CheckCookie"
        );
        assert_eq!(without_query("about:blank"), "about:blank");
    }

    #[test]
    fn programs_inherit_only_listed_variables() {
        let inherited_of = |names: &[&str]| -> Vec<String> {
            inherited(names.iter().map(|name| (name.into(), "x".into())))
                .filter_map(|(name, _)| name.into_string().ok())
                .collect()
        };
        let listed = [
            "PATH",
            "TMPDIR",
            "TZ",
            "LANG",
            "LANGUAGE",
            "LC_ALL",
            "LC_CTYPE",
            "FONTCONFIG_FILE",
            "FONTCONFIG_PATH",
            "http_proxy",
            "https_proxy",
            "all_proxy",
            "no_proxy",
            "HTTP_PROXY",
            "HTTPS_PROXY",
            "ALL_PROXY",
            "NO_PROXY",
        ];
        assert_eq!(inherited_of(&listed), listed);
        let others = [
            "CANARY_PASSWORD",
            "HOME",
            "DISPLAY",
            "WAYLAND_DISPLAY",
            "XAUTHORITY",
            "PATH_TOKEN",
            "MANPATH",
            "TZDIR",
            "LANG_KEY",
            "MY_LC_ALL",
            "LC",
            "path",
            "http_proxy_password",
            "MY_HTTP_PROXY",
        ];
        assert_eq!(inherited_of(&others), [""; 0]);
    }

    /// First byte of the X server's answer to a connection setup: 1 accepts, 0 refuses.
    async fn x_setup(display: &str, auth: Option<&[u8; 16]>) -> std::io::Result<u8> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let socket = format!("/tmp/.X11-unix/X{}", display.trim_start_matches(':'));
        let mut s = tokio::net::UnixStream::connect(socket).await?;
        let (name, data): (&[u8], &[u8]) = match auth {
            Some(c) => (b"MIT-MAGIC-COOKIE-1", c),
            None => (b"", b""),
        };
        let pad = |n: usize| vec![0u8; (4 - n % 4) % 4];
        let mut req = vec![b'l', 0, 11, 0, 0, 0];
        #[allow(clippy::cast_possible_truncation)]
        for n in [name.len() as u16, data.len() as u16] {
            req.extend_from_slice(&n.to_le_bytes());
        }
        req.extend_from_slice(&[0, 0]);
        for field in [name, data] {
            req.extend_from_slice(field);
            req.extend_from_slice(&pad(field.len()));
        }
        s.write_all(&req).await?;
        let mut first = [0u8; 1];
        s.read_exact(&mut first).await?;
        Ok(first[0])
    }

    /// Needs `Xvfb` in `PATH`, as the browser tests do.
    #[tokio::test]
    async fn xvfb_refuses_clients_without_the_cookie() -> Result<(), Box<dyn std::error::Error>> {
        if std::env::var_os("TESSERULA_CHROMIUM").is_none() {
            return Ok(());
        }
        let dir = tempfile::tempdir()?;
        let mut x = Xvfb::start("Xvfb".as_ref(), dir.path(), (640, 480)).await?;
        let file = std::fs::read(x.auth.path())?;
        let cookie: [u8; 16] = file[file.len() - 16..].try_into()?;
        assert_eq!(x_setup(&x.display, None).await?, 0);
        assert_eq!(x_setup(&x.display, Some(&[7; 16])).await?, 0);
        assert_eq!(x_setup(&x.display, Some(&cookie)).await?, 1);
        x.child.kill().await?;
        Ok(())
    }

    fn cdp(domain: &str, name: &str, expires: f64, session: bool) -> CdpCookie {
        let json = serde_json::json!({
            "name": name, "value": "v", "domain": domain, "path": "/", "expires": expires,
            "size": 1, "httpOnly": true, "secure": true, "session": session, "priority": "Medium",
            "sameParty": false, "sourceScheme": "Secure", "sourcePort": 443,
        });
        serde_json::from_value(json).unwrap_or_else(|e| panic!("{e}"))
    }

    #[test]
    fn keeps_google_cookies_only() {
        let jar = to_jar(vec![
            cdp(".youtube.com", "__Secure-3PSID", 1.9e9, false),
            cdp(".google.com", "SID", -1.0, true),
            cdp("example.com", "x", 1.9e9, false),
        ]);
        assert_eq!(jar.len(), 2);
        assert!(jar.has_session());
        let sid = jar.iter().find(|c| c.name == "SID").map(|c| c.expires);
        assert_eq!(sid, Some(0));
        let psid = jar
            .iter()
            .find(|c| c.name == "__Secure-3PSID")
            .map(|c| (c.expires, c.http_only));
        assert_eq!(psid, Some((1_900_000_000, true)));
    }
}
