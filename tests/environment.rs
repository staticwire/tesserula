//! Runs `tesserula login` with stand-ins for Chromium and Xvfb that save the environment they get.

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::Path;
use std::process::Command;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
type Env = BTreeMap<OsString, OsString>;

/// Saves its environment beside itself, then answers `-displayfd` as Xvfb does. The shell adds
/// variables to its exports, so the script reads the ones it was started with.
const STAND_IN: &str = "#!/bin/sh\ncat /proc/$$/environ > \"$0.env\"\necho 99\n";

const PASSED: [&str; 15] = [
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

/// Installs the stand-in at `path`. `sh` writes it, because a file that this process holds
/// open for writing can leak into a fork of another test and fail to start with `ETXTBSY`.
fn install(path: &Path) -> Result<()> {
    let status = Command::new("sh")
        .args(["-c", r#"printf %s "$1" > "$2" && chmod +x "$2""#, "sh"])
        .arg(STAND_IN)
        .arg(path)
        .status()?;
    assert!(status.success());
    Ok(())
}

/// `tesserula login` with both stand-ins in `dir`, Xvfb found through `PATH`, and with variables
/// of which only the listed ones may reach them.
fn login(dir: &Path) -> Result<Command> {
    let chromium = dir.join("chromium");
    install(&chromium)?;
    install(&dir.join("Xvfb"))?;
    let mut path = dir.as_os_str().to_owned();
    path.push(":");
    path.push(std::env::var_os("PATH").ok_or("no PATH")?);
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_tesserula"));
    cmd.arg("login")
        .arg("--chromium")
        .arg(chromium)
        .arg("--out")
        .arg(dir.join("cookies.txt"))
        .env("PATH", path)
        .env("LC_TIME", "C")
        .env("no_proxy", OsStr::from_bytes(b"\xff.test"))
        .env("CANARY_PASSWORD", "secret")
        .env("WAYLAND_DISPLAY", "wayland-7");
    Ok(cmd)
}

/// Environment that the stand-in `name` in `dir` was started with.
fn saved(dir: &Path, name: &str) -> Result<Env> {
    let bytes = std::fs::read(dir.join(format!("{name}.env")))?;
    let mut env = Env::new();
    for entry in bytes.split(|b| *b == 0).filter(|e| !e.is_empty()) {
        let at = entry.iter().position(|b| *b == b'=').ok_or("no value")?;
        env.insert(
            OsString::from_vec(entry[..at].to_vec()),
            OsString::from_vec(entry[at + 1..].to_vec()),
        );
    }
    Ok(env)
}

/// Checks that `env` holds the listed variables of the parent and, beside them, only `own`.
fn assert_clean(env: &Env, dir: &Path, own: &[&str]) {
    let leaked: Vec<_> = env
        .keys()
        .filter(|name| {
            !name.as_bytes().starts_with(b"LC_")
                && !PASSED.iter().chain(own).any(|passed| name == passed)
        })
        .collect();
    assert!(leaked.is_empty(), "leaked {leaked:?}");
    assert!(
        env[OsStr::new("PATH")]
            .as_bytes()
            .starts_with(dir.as_os_str().as_bytes())
    );
    assert_eq!(env[OsStr::new("LC_TIME")], "C");
    assert_eq!(env[OsStr::new("no_proxy")].as_bytes(), b"\xff.test");
}

#[test]
fn private_x_server_and_its_browser_get_a_clean_environment() -> Result<()> {
    let work = tempfile::tempdir()?;
    let dir = work.path();
    let output = login(dir)?.env_remove("DISPLAY").output()?;
    // The stand-in for Chromium exits at once, so the sign-in fails after both have started.
    assert!(!output.status.success());

    assert_clean(&saved(dir, "Xvfb")?, dir, &[]);
    let chromium = saved(dir, "chromium")?;
    assert_clean(&chromium, dir, &["HOME", "DISPLAY", "XAUTHORITY"]);
    let in_work_dir = |name: &str, prefix: &str| {
        chromium.get(OsStr::new(name)).is_some_and(|path| {
            let start = dir.join(prefix);
            path.as_bytes().starts_with(start.as_os_str().as_bytes())
        })
    };
    assert!(in_work_dir("HOME", "profile-"));
    assert!(in_work_dir("XAUTHORITY", "xauth-"));
    assert_eq!(chromium[OsStr::new("DISPLAY")], ":99");
    Ok(())
}

#[test]
fn browser_gets_the_x_server_of_the_parent() -> Result<()> {
    let work = tempfile::tempdir()?;
    let dir = work.path();
    let output = login(dir)?
        .env("DISPLAY", ":98")
        .env("XAUTHORITY", "/parent/xauthority")
        .output()?;
    assert!(!output.status.success());

    let chromium = saved(dir, "chromium")?;
    assert_clean(&chromium, dir, &["HOME", "DISPLAY", "XAUTHORITY"]);
    assert_eq!(chromium[OsStr::new("DISPLAY")], ":98");
    assert_eq!(chromium[OsStr::new("XAUTHORITY")], "/parent/xauthority");
    assert!(!dir.join("Xvfb.env").exists(), "private X server started");
    Ok(())
}
