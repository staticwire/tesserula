//! Sign-in from another device: a web page shows the browser window and sends input back.
//!
//! The page receives JPEG frames from the CDP screencast and forwards mouse,
//! key and text events as `Input.*` commands, so no VNC is needed.

use std::fmt::Write as _;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use axum::Router;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{Html, IntoResponse, Response};
use axum::routing::get;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::net::TcpListener;

use crate::browser::{Page, SignIn, SignInError, SignedIn};
use crate::cdp::CdpError;

const PAGE: &str = include_str!("remote.html");

/// Input that the page sends; `params` go to the matching `Input.*` command as they are.
#[derive(Debug, Deserialize)]
#[serde(tag = "input", content = "params", rename_all = "lowercase")]
enum Input {
    Mouse(Value),
    Key(Value),
    Text(Value),
}

impl Input {
    fn is_move(&self) -> bool {
        matches!(self, Self::Mouse(p) if p["type"] == "mouseMoved")
    }

    fn command(self) -> (&'static str, Value) {
        match self {
            Self::Mouse(p) => ("Input.dispatchMouseEvent", p),
            Self::Key(p) => ("Input.dispatchKeyEvent", p),
            Self::Text(p) => ("Input.insertText", p),
        }
    }
}

#[derive(Debug, Clone)]
struct Shared {
    page: Page,
    token: String,
    // One viewer at a time: two would fight over the same mouse and keyboard.
    busy: Arc<AtomicBool>,
}

#[derive(Debug, thiserror::Error)]
pub enum RemoteError {
    #[error("cannot serve the sign-in page: {0}")]
    Io(#[from] std::io::Error),
    #[error("cannot make a random token: {0}")]
    Random(#[from] getrandom::Error),
    #[error(transparent)]
    SignIn(#[from] SignInError),
}

/// Sign-in page as an axum [`Router`], for a server that the caller already runs.
///
/// The router answers `/{token}/` and `/{token}/ws`; nest it under a prefix to share a server.
#[derive(Debug, Clone)]
pub struct SignInPage {
    token: String,
}

impl SignInPage {
    /// Draws the random token that the page path holds.
    pub fn new() -> Result<Self, RemoteError> {
        let mut bytes = [0u8; 16];
        getrandom::fill(&mut bytes)?;
        let token = bytes.iter().fold(String::new(), |mut s, b| {
            let _ = write!(s, "{b:02x}");
            s
        });
        Ok(Self { token })
    }

    /// Path of the page, such as `/3f9c.../`. Whoever has it controls the browser.
    #[must_use]
    pub fn path(&self) -> String {
        format!("/{}/", self.token)
    }

    /// Routes that show the browser of `sign_in` and send input back to it.
    ///
    /// The page carries what the user types, so the server belongs on loopback.
    pub fn router(&self, sign_in: &SignIn) -> Router {
        let shared = Shared {
            page: sign_in.page().clone(),
            token: self.token.clone(),
            busy: Arc::default(),
        };
        Router::new()
            .route("/{token}/", get(index))
            .route("/{token}/ws", get(socket))
            .with_state(shared)
    }
}

/// Sign-in page that waits on a listening socket.
#[derive(Debug)]
pub struct RemoteSignIn {
    listener: TcpListener,
    page: SignInPage,
}

impl RemoteSignIn {
    /// Binds the page to `addr`; the path holds a random token that [`Self::path`] returns.
    ///
    /// `addr` belongs on loopback; other hosts reach the page through an SSH tunnel.
    pub async fn bind(addr: SocketAddr) -> Result<Self, RemoteError> {
        Ok(Self {
            page: SignInPage::new()?,
            listener: TcpListener::bind(addr).await?,
        })
    }

    pub fn local_addr(&self) -> std::io::Result<SocketAddr> {
        self.listener.local_addr()
    }

    /// Path of the page, such as `/3f9c.../`. Whoever has it controls the browser.
    #[must_use]
    pub fn path(&self) -> String {
        self.page.path()
    }

    /// Serves the page until the user signs in, then stops serving and returns the session.
    pub async fn run(self, sign_in: SignIn) -> Result<SignedIn, RemoteError> {
        let server = self.serve(&sign_in);
        let result = sign_in.finish().await;
        server.abort();
        Ok(result?)
    }

    /// Same as [`Self::run`], but closes the browser and returns `None` once `cancel` completes.
    pub async fn run_until(
        self,
        sign_in: SignIn,
        cancel: impl Future<Output = ()>,
    ) -> Result<Option<SignedIn>, RemoteError> {
        let server = self.serve(&sign_in);
        let result = sign_in.finish_until(cancel).await;
        server.abort();
        Ok(result?)
    }

    fn serve(self, sign_in: &SignIn) -> tokio::task::JoinHandle<std::io::Result<()>> {
        let app = self.page.router(sign_in);
        tokio::spawn(axum::serve(self.listener, app).into_future())
    }
}

async fn index(State(s): State<Shared>, Path(token): Path<String>) -> Response {
    if token == s.token {
        Html(PAGE).into_response()
    } else {
        StatusCode::NOT_FOUND.into_response()
    }
}

async fn socket(
    State(s): State<Shared>,
    Path(token): Path<String>,
    ws: WebSocketUpgrade,
) -> Response {
    if token != s.token {
        return StatusCode::NOT_FOUND.into_response();
    }
    if s.busy.swap(true, Ordering::AcqRel) {
        return StatusCode::CONFLICT.into_response();
    }
    ws.on_upgrade(move |socket| async move {
        let _ = stream(socket, &s.page).await;
        s.busy.store(false, Ordering::Release);
    })
}

/// Plays input back in order, away from the frame loop. Pointer moves that queued up
/// behind each other collapse into the latest one: only where the pointer is matters.
async fn forward(page: Page, mut queue: tokio::sync::mpsc::Receiver<Input>) {
    while let Some(mut input) = queue.recv().await {
        while input.is_move()
            && let Ok(next) = queue.try_recv()
        {
            input = next;
        }
        let (method, params) = input.command();
        // Malformed events from the viewer leave the sign-in running.
        let _ = page.call(method, params).await;
    }
}

/// Sends frames to one page and plays its input back, until either side closes.
async fn stream(mut socket: WebSocket, page: &Page) -> Result<(), CdpError> {
    let mut events = page.events();
    page.call(
        "Page.startScreencast",
        json!({ "format": "jpeg", "quality": 70 }),
    )
    .await?;
    let (inputs, queue) = tokio::sync::mpsc::channel(1024);
    let forwarder = tokio::spawn(forward(page.clone(), queue));
    let mut done = page.done();
    // Checked once at the start too, for a viewer who connects after the sign-in ended.
    done.mark_changed();
    let mut told = false;
    let result = loop {
        tokio::select! {
            changed = done.changed(), if !told => {
                // Without its sender the sign-in is gone, and the frames stop on their own.
                if changed.is_err() {
                    told = true;
                } else if *done.borrow_and_update() {
                    told = true;
                    let msg = json!({ "done": true }).to_string();
                    if socket.send(Message::Text(msg.into())).await.is_err() {
                        break Ok(());
                    }
                }
            }
            event = events.next() => {
                let Some((method, params)) = event else { break Ok(()) };
                if method != "Page.screencastFrame" {
                    continue;
                }
                page.call("Page.screencastFrameAck", json!({ "sessionId": params["sessionId"] }))
                    .await?;
                let m = &params["metadata"];
                let msg = json!({
                    "jpeg": params["data"], "w": m["deviceWidth"], "h": m["deviceHeight"],
                });
                if socket.send(Message::Text(msg.to_string().into())).await.is_err() {
                    break Ok(());
                }
            }
            msg = socket.recv() => {
                let Some(Ok(Message::Text(text))) = msg else { break Ok(()) };
                if let Ok(input) = serde_json::from_str::<Input>(&text) {
                    let _ = inputs.send(input).await;
                }
            }
        }
    };
    forwarder.abort();
    let _ = page.call("Page.stopScreencast", json!({})).await;
    result
}
