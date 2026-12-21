//! Tells a live `YouTube` session from a signed-out one.

use std::time::{SystemTime, UNIX_EPOCH};

use reqwest::header::{COOKIE, LOCATION, USER_AGENT};
use reqwest::redirect::Policy;
use url::Url;

use crate::jar::Jar;

/// Page that shows `"LOGGED_IN":true` to a signed-in session.
pub const ACCOUNT_URL: &str = "https://www.youtube.com/account";

/// What one check found out about the session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionState {
    Alive,
    SignedOut,
    /// The answer fits neither case, such as a 5xx or a bot check.
    Unknown {
        status: u16,
    },
}

#[derive(Debug, thiserror::Error)]
pub enum CheckError {
    #[error("request to YouTube failed: {0}")]
    Http(#[from] reqwest::Error),
}

/// Builds the client that checks use: no redirects, so a sign-out shows as a 3xx.
pub fn client() -> reqwest::Result<reqwest::Client> {
    reqwest::Client::builder().redirect(Policy::none()).build()
}

/// Asks [`ACCOUNT_URL`] whether the cookies in `jar` are still signed in.
///
/// `client` must not follow redirects; [`client`] builds one.
pub async fn check(
    client: &reqwest::Client,
    jar: &Jar,
    user_agent: &str,
) -> Result<SessionState, CheckError> {
    check_at(client, jar, user_agent, ACCOUNT_URL).await
}

async fn check_at(
    client: &reqwest::Client,
    jar: &Jar,
    user_agent: &str,
    url: &str,
) -> Result<SessionState, CheckError> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX));
    let header =
        Url::parse(ACCOUNT_URL).map_or_else(|_| String::new(), |u| jar.header_for(&u, now));
    let resp = client
        .get(url)
        .header(USER_AGENT, user_agent)
        .header(COOKIE, header)
        .send()
        .await?;
    let status = resp.status().as_u16();
    let location = resp
        .headers()
        .get(LOCATION)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    let body = if status == 200 {
        resp.text().await?
    } else {
        String::new()
    };
    Ok(classify(status, location.as_deref(), &body))
}

fn classify(status: u16, location: Option<&str>, body: &str) -> SessionState {
    let to_sign_in = location
        .and_then(|l| Url::parse(l).ok())
        .is_some_and(|u| u.host_str() == Some("accounts.google.com"));
    match status {
        200 if body.contains(r#""LOGGED_IN":true"#) => SessionState::Alive,
        200 if body.contains(r#""LOGGED_IN":false"#) => SessionState::SignedOut,
        300..400 if to_sign_in => SessionState::SignedOut,
        _ => SessionState::Unknown { status },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[test]
    fn classify_answers() {
        let page = |v: &str| format!(r#"ytcfg.set({{"LOGGED_IN":{v},"x":1}})"#);
        assert_eq!(classify(200, None, &page("true")), SessionState::Alive);
        assert_eq!(classify(200, None, &page("false")), SessionState::SignedOut);
        let sign_in = Some("https://accounts.google.com/ServiceLogin?continue=x");
        assert_eq!(classify(303, sign_in, ""), SessionState::SignedOut);
        assert_eq!(
            classify(302, Some("https://www.youtube.com/"), ""),
            SessionState::Unknown { status: 302 }
        );
        assert_eq!(
            classify(429, None, ""),
            SessionState::Unknown { status: 429 }
        );
    }

    #[tokio::test]
    async fn sends_cookies_and_reads_answer() -> Result<(), Box<dyn std::error::Error>> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await?;
            let mut buf = vec![0; 4096];
            let n = sock.read(&mut buf).await?;
            let request = String::from_utf8_lossy(&buf[..n]).into_owned();
            let body = r#"{"LOGGED_IN":true}"#;
            let reply = format!(
                "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            sock.write_all(reply.as_bytes()).await?;
            Ok::<_, std::io::Error>(request)
        });
        let jar = Jar::parse(".youtube.com\tTRUE\t/\tTRUE\t0\t__Secure-3PSID\tpsid\n");
        let state = check_at(
            &client()?,
            &jar,
            "test-agent",
            &format!("http://{addr}/account"),
        )
        .await?;
        assert_eq!(state, SessionState::Alive);
        let request = server.await??.to_lowercase();
        assert!(request.contains("cookie: __secure-3psid=psid"));
        assert!(request.contains("user-agent: test-agent"));
        Ok(())
    }
}
