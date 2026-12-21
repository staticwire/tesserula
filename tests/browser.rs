//! Runs a real Chromium. `TESSERULA_CHROMIUM` names the binary; without it the tests are skipped.

mod common;

use std::time::Duration;

use serde_json::json;
use tesserula::SignIn;
use tesserula::browser::{SIGN_IN_URL, SignInError};

#[tokio::test(flavor = "multi_thread")]
async fn exports_session_and_removes_profile() -> common::Result<()> {
    let work = tempfile::tempdir()?;
    let Some(config) = common::config(work.path(), SIGN_IN_URL) else {
        return Ok(());
    };
    let sign_in = SignIn::start(config).await?;
    let host = common::wait_for(
        sign_in.page(),
        "location.host",
        &json!("accounts.google.com"),
    )
    .await?;
    assert_eq!(host, "accounts.google.com");

    common::fake_session(sign_in.page()).await?;
    let signed_in = tokio::time::timeout(Duration::from_secs(30), sign_in.finish()).await??;
    assert!(signed_in.jar.has_session());
    assert!(
        signed_in.user_agent.contains("Chrome/"),
        "{}",
        signed_in.user_agent
    );
    assert_eq!(
        std::fs::read_dir(work.path())?.count(),
        0,
        "profile left behind"
    );
    Ok(())
}

/// Google refuses a browser that reports automation or hides its brands.
#[tokio::test(flavor = "multi_thread")]
async fn page_sees_an_ordinary_browser() -> common::Result<()> {
    let work = tempfile::tempdir()?;
    // `navigator.userAgentData` exists only in secure contexts, and files count as one.
    let html = tempfile::Builder::new().suffix(".html").tempfile()?;
    std::fs::write(html.path(), "<title>x</title>")?;
    let url = format!("file://{}", html.path().display());
    let Some(config) = common::config(work.path(), &url) else {
        return Ok(());
    };
    let sign_in = SignIn::start(config).await?;
    let page = sign_in.page();
    assert_eq!(
        common::eval(page, "navigator.webdriver").await?,
        json!(false)
    );
    let brands = common::eval(
        page,
        "navigator.userAgentData.brands.map(b => b.brand).join('|')",
    )
    .await?;
    assert!(
        brands.as_str().is_some_and(|b| b.contains("Chrom")),
        "{brands}"
    );
    let full = common::eval(
        page,
        "navigator.userAgentData.getHighEntropyValues(['fullVersionList'])\
         .then(h => h.fullVersionList.length)",
    )
    .await?;
    assert!(full.as_u64().is_some_and(|n| n > 0), "{full}");
    sign_in.cancel().await;
    Ok(())
}

/// Stopping must not hang when Chromium is already gone.
#[tokio::test(flavor = "multi_thread")]
async fn cancel_after_browser_exit() -> common::Result<()> {
    let work = tempfile::tempdir()?;
    let Some(config) = common::config(work.path(), "about:blank") else {
        return Ok(());
    };
    let sign_in = SignIn::start(config).await?;
    let killed = std::process::Command::new("pkill")
        .arg("-KILL")
        .arg("-f")
        .arg(work.path())
        .status()?;
    assert!(killed.success());
    tokio::time::sleep(Duration::from_millis(500)).await;
    let result = tokio::time::timeout(
        Duration::from_secs(5),
        sign_in.finish_until(std::future::ready(())),
    )
    .await?;
    assert!(matches!(result, Ok(None) | Err(SignInError::Exited)));
    Ok(())
}
