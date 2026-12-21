//! Helpers for tests that run a real Chromium named by `TESSERULA_CHROMIUM`;
//! `TESSERULA_NO_SANDBOX` turns its sandbox off where user namespaces are blocked.

#![allow(dead_code)]

use std::time::Duration;

use serde_json::{Value, json};
use tesserula::SignInConfig;
use tesserula::browser::Page;

pub type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

/// Config for a test browser, or `None` when no browser is named.
pub fn config(work: &std::path::Path, url: &str) -> Option<SignInConfig> {
    let chromium = std::env::var("TESSERULA_CHROMIUM").ok()?;
    let mut config = SignInConfig::new(chromium, work);
    config.url = url.to_owned();
    config.sandbox = std::env::var_os("TESSERULA_NO_SANDBOX").is_none();
    config.poll = Duration::from_millis(200);
    config.settle = Duration::ZERO;
    Some(config)
}

/// Value of a JavaScript expression in the page.
pub async fn eval(page: &Page, expression: &str) -> Result<Value> {
    let r = page
        .call(
            "Runtime.evaluate",
            json!({ "expression": expression, "returnByValue": true, "awaitPromise": true }),
        )
        .await?;
    Ok(r["result"]["value"].clone())
}

/// Polls `expression` until it returns `want`, for up to five seconds.
pub async fn wait_for(page: &Page, expression: &str, want: &Value) -> Result<Value> {
    let mut last = Value::Null;
    for _ in 0..50 {
        last = eval(page, expression).await?;
        if &last == want {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    Ok(last)
}

/// Sets the cookie that a real sign-in leaves, so `finish` can return.
pub async fn fake_session(page: &Page) -> Result<()> {
    page.call(
        "Network.setCookie",
        json!({
            "name": "__Secure-3PSID", "value": "psid", "url": "https://www.youtube.com/",
            "domain": ".youtube.com", "path": "/", "secure": true,
        }),
    )
    .await?;
    Ok(())
}
