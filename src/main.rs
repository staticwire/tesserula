//! Command line: sign in from a web page, or check a cookie file.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::ExitCode;

use tesserula::{Jar, RemoteSignIn, SessionState, SignIn, SignInConfig, check};

const USAGE: &str = "\
usage:
  tesserula login --chromium PATH --out FILE [--listen ADDR] [--no-sandbox]
  tesserula check --cookies FILE [--user-agent UA]";

const DEFAULT_LISTEN: &str = "127.0.0.1:27431";
const DEFAULT_UA: &str = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/159.0.0.0 Safari/537.36";

#[tokio::main]
async fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let result = match args.first().map(String::as_str) {
        Some("login") => login(&args[1..]).await,
        Some("check") => check_file(&args[1..]).await,
        _ => Err(USAGE.into()),
    };
    match result {
        Ok(code) => code,
        Err(e) => {
            eprintln!("{e}");
            ExitCode::from(2)
        }
    }
}

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

fn value<'a>(args: &'a [String], flag: &str) -> Option<&'a str> {
    let i = args.iter().position(|a| a == flag)?;
    args.get(i + 1).map(String::as_str)
}

fn required<'a>(args: &'a [String], flag: &str) -> Result<&'a str> {
    value(args, flag).ok_or_else(|| format!("{flag} is required\n{USAGE}").into())
}

async fn login(args: &[String]) -> Result<ExitCode> {
    let out = PathBuf::from(required(args, "--out")?);
    let listen: SocketAddr = value(args, "--listen").unwrap_or(DEFAULT_LISTEN).parse()?;
    // The page carries the Google password in plain HTTP; other hosts reach it
    // through an SSH tunnel or a TLS proxy.
    if !listen.ip().is_loopback() {
        return Err(format!("--listen {listen} is not a loopback address").into());
    }
    let work = out
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(".".as_ref());
    let mut config = SignInConfig::new(required(args, "--chromium")?, work);
    config.sandbox = !args.iter().any(|a| a == "--no-sandbox");

    let sign_in = SignIn::start(config).await?;
    let remote = RemoteSignIn::bind(listen).await?;
    eprintln!(
        "sign in at http://{}{}",
        remote.local_addr()?,
        remote.path()
    );
    let Some(signed_in) = remote.run_until(sign_in, stop_signal()).await? else {
        eprintln!("stopped without a sign-in");
        return Ok(ExitCode::from(130));
    };
    signed_in.jar.save(&out)?;
    eprintln!("saved {} cookies to {}", signed_in.jar.len(), out.display());
    eprintln!("user agent: {}", signed_in.user_agent);
    Ok(ExitCode::SUCCESS)
}

/// Ctrl-C or SIGTERM; a signal handler that cannot be installed waits forever.
async fn stop_signal() {
    let term = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut s) => {
                s.recv().await;
            }
            Err(_) => std::future::pending().await,
        }
    };
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        () = term => {}
    }
}

async fn check_file(args: &[String]) -> Result<ExitCode> {
    let path = required(args, "--cookies")?;
    let jar = Jar::load(path.as_ref()).map_err(|e| format!("cannot read {path}: {e}"))?;
    let ua = value(args, "--user-agent").unwrap_or(DEFAULT_UA);
    let state = check(&tesserula::check::client()?, &jar, ua).await?;
    eprintln!("{state:?}");
    Ok(match state {
        SessionState::Alive => ExitCode::SUCCESS,
        SessionState::SignedOut => ExitCode::from(1),
        SessionState::Unknown { .. } => ExitCode::from(3),
    })
}
