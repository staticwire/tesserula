//! Drives the remote sign-in page over its websocket. Needs `TESSERULA_CHROMIUM`.

mod common;

use std::time::Duration;

use futures::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tesserula::{RemoteSignIn, SignIn};
use tokio_tungstenite::tungstenite::Message;

const FORM: &str =
    "data:text/html,<input id=i style='position:absolute;left:0;top:0;width:400px;height:100px'>";

const INPUT_VALUE: &str = "document.getElementById('i').value";

#[tokio::test(flavor = "multi_thread")]
async fn frames_out_input_in() -> common::Result<()> {
    let work = tempfile::tempdir()?;
    let Some(config) = common::config(work.path(), FORM) else {
        return Ok(());
    };
    let sign_in = SignIn::start(config).await?;
    let page = sign_in.page().clone();

    let remote = RemoteSignIn::bind("127.0.0.1:0".parse()?).await?;
    let url = format!("ws://{}{}ws", remote.local_addr()?, remote.path());
    let wrong = format!("ws://{}/0000/ws", remote.local_addr()?);
    let run = tokio::spawn(remote.run(sign_in));

    assert!(tokio_tungstenite::connect_async(wrong).await.is_err());
    let (mut ws, _) = tokio_tungstenite::connect_async(&url).await?;
    assert!(
        tokio_tungstenite::connect_async(&url).await.is_err(),
        "second viewer let in"
    );
    let first = tokio::time::timeout(Duration::from_secs(10), ws.next())
        .await?
        .ok_or("no frame")??;
    let frame: Value = serde_json::from_str(first.to_text()?)?;
    assert!(
        frame["jpeg"]
            .as_str()
            .is_some_and(|j| j.starts_with("/9j/"))
    );
    assert!(frame["w"].as_f64().is_some_and(|w| w > 0.0));

    for kind in ["mousePressed", "mouseReleased"] {
        let click = json!({"input": "mouse", "params": {"type": kind, "x": 50, "y": 50, "button": "left", "clickCount": 1}});
        ws.send(Message::text(click.to_string())).await?;
    }
    let text = json!({"input": "text", "params": {"text": "hello"}});
    ws.send(Message::text(text.to_string())).await?;
    let value = common::wait_for(&page, INPUT_VALUE, &json!("hello")).await?;
    assert_eq!(value, "hello");

    common::fake_session(&page).await?;
    let signed_in = tokio::time::timeout(Duration::from_secs(30), run).await???;
    assert!(signed_in.jar.has_session());
    Ok(())
}

/// Pointer moves come by the hundred; text typed after them must still land within
/// the five seconds of `wait_for`.
#[tokio::test(flavor = "multi_thread")]
async fn typing_keeps_up_with_mouse_moves() -> common::Result<()> {
    let work = tempfile::tempdir()?;
    let Some(config) = common::config(work.path(), FORM) else {
        return Ok(());
    };
    let sign_in = SignIn::start(config).await?;
    let page = sign_in.page().clone();
    common::eval(&page, "document.getElementById('i').focus()").await?;
    let remote = RemoteSignIn::bind("127.0.0.1:0".parse()?).await?;
    let url = format!("ws://{}{}ws", remote.local_addr()?, remote.path());
    let run = tokio::spawn(remote.run(sign_in));
    let (mut ws, _) = tokio_tungstenite::connect_async(&url).await?;

    for i in 0..1000 {
        let x = f64::from(i % 400);
        let m = json!({"input": "mouse", "params": {"type": "mouseMoved", "x": x, "y": 50}});
        ws.send(Message::text(m.to_string())).await?;
    }
    let text = json!({"input": "text", "params": {"text": "hello"}});
    ws.send(Message::text(text.to_string())).await?;
    let value = common::wait_for(&page, INPUT_VALUE, &json!("hello")).await?;
    assert_eq!(value, "hello");

    run.abort();
    Ok(())
}

/// Second browser opens the page, clicks the picture and types in the text field.
#[tokio::test(flavor = "multi_thread")]
async fn page_forwards_click_and_typing() -> common::Result<()> {
    let work = tempfile::tempdir()?;
    let form = "data:text/html,<input id=i style='width:100vw;height:100vh;font-size:40px'>";
    let Some(config) = common::config(work.path(), form) else {
        return Ok(());
    };
    let sign_in = SignIn::start(config.clone()).await?;
    let page = sign_in.page().clone();

    let remote = RemoteSignIn::bind("127.0.0.1:0".parse()?).await?;
    let url = format!("http://{}{}", remote.local_addr()?, remote.path());
    let run = tokio::spawn(remote.run(sign_in));

    let mut viewer_config = config;
    viewer_config.url = url;
    let viewer = SignIn::start(viewer_config).await?;
    let view = viewer.page().clone();
    let shown = common::wait_for(
        &view,
        "document.getElementById('screen').src.slice(0, 15)",
        &json!("data:image/jpeg"),
    )
    .await?;
    assert_eq!(shown, "data:image/jpeg");

    // Clicks the middle of the picture, then types into the text field above it.
    let rect = common::eval(
        &view,
        "(() => { const r = document.getElementById('screen').getBoundingClientRect(); \
         return [r.left + r.width / 2, r.top + r.height / 2]; })()",
    )
    .await?;
    for kind in ["mousePressed", "mouseReleased"] {
        view.call(
            "Input.dispatchMouseEvent",
            json!({"type": kind, "x": rect[0], "y": rect[1], "button": "left", "clickCount": 1}),
        )
        .await?;
    }
    common::eval(&view, "document.getElementById('type').focus()").await?;
    view.call("Input.insertText", json!({"text": "hello"}))
        .await?;

    let value = common::wait_for(&page, INPUT_VALUE, &json!("hello")).await?;
    assert_eq!(value, "hello");

    // Keys pressed over the picture: a Cyrillic letter, an emoji, and @ through AltGr,
    // which Windows reports as Ctrl+Alt (modifiers 1 | 2).
    common::eval(&view, "document.getElementById('screen').focus()").await?;
    for (key, modifiers) in [("ж", 0), ("😀", 0), ("@", 3)] {
        view.call(
            "Input.dispatchKeyEvent",
            json!({"type": "keyDown", "key": key, "modifiers": modifiers}),
        )
        .await?;
    }
    let value = common::wait_for(&page, INPUT_VALUE, &json!("helloж😀@")).await?;
    assert_eq!(value, "helloж😀@");

    viewer.cancel().await;
    run.abort();
    Ok(())
}
