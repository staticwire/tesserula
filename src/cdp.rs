//! Minimal Chrome `DevTools` Protocol client over one websocket.
//!
//! It sends only the commands it is asked to send. Automation libraries enable
//! domains and override settings on every page, and pages can see some of that.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use futures::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::sync::{broadcast, mpsc, oneshot};
use tokio_tungstenite::tungstenite::Message;

#[derive(Debug, thiserror::Error)]
pub enum CdpError {
    #[error("websocket failed: {0}")]
    Socket(#[from] tokio_tungstenite::tungstenite::Error),
    #[error("{method} failed: {message}")]
    Command { method: String, message: String },
    #[error("the browser closed the connection")]
    Closed,
}

type Pending = Mutex<HashMap<u64, oneshot::Sender<Result<Value, String>>>>;

#[derive(Debug)]
struct Inner {
    out: mpsc::UnboundedSender<String>,
    pending: Pending,
    next: AtomicU64,
    events: broadcast::Sender<Value>,
}

/// Connection to the browser endpoint; clones share it.
#[derive(Debug, Clone)]
pub struct Connection {
    inner: Arc<Inner>,
}

impl Connection {
    /// Connects to `ws_url`, the `webSocketDebuggerUrl` of `/json/version`.
    pub async fn connect(ws_url: &str) -> Result<Self, CdpError> {
        let (socket, _) = tokio_tungstenite::connect_async(ws_url).await?;
        let (mut sink, mut stream) = socket.split();
        let (out, mut outgoing) = mpsc::unbounded_channel::<String>();
        let (events, _) = broadcast::channel(256);
        let inner = Arc::new(Inner {
            out,
            pending: Mutex::default(),
            next: AtomicU64::new(1),
            events,
        });
        tokio::spawn(async move {
            while let Some(text) = outgoing.recv().await {
                if sink.send(Message::text(text)).await.is_err() {
                    break;
                }
            }
        });
        let reader = Arc::clone(&inner);
        tokio::spawn(async move {
            while let Some(Ok(msg)) = stream.next().await {
                let Ok(text) = msg.to_text() else { continue };
                let Ok(value) = serde_json::from_str::<Value>(text) else {
                    continue;
                };
                reader.dispatch(value);
            }
            // Dropping the senders fails every call still waiting.
            reader.lock_pending().clear();
        });
        Ok(Self { inner })
    }

    /// Sends `method` to the browser, or to the target that `session` is attached to.
    pub async fn call(
        &self,
        session: Option<&str>,
        method: &str,
        params: Value,
    ) -> Result<Value, CdpError> {
        let id = self.inner.next.fetch_add(1, Ordering::Relaxed);
        let mut msg = json!({ "id": id, "method": method, "params": params });
        if let Some(s) = session {
            msg["sessionId"] = json!(s);
        }
        let (tx, rx) = oneshot::channel();
        self.inner.lock_pending().insert(id, tx);
        if self.inner.out.send(msg.to_string()).is_err() {
            self.inner.lock_pending().remove(&id);
            return Err(CdpError::Closed);
        }
        match rx.await {
            Ok(Ok(result)) => Ok(result),
            Ok(Err(message)) => Err(CdpError::Command {
                method: method.to_owned(),
                message,
            }),
            Err(_) => Err(CdpError::Closed),
        }
    }

    /// Every event from now on, as the raw message with `method`, `params` and `sessionId`.
    #[must_use]
    pub fn events(&self) -> broadcast::Receiver<Value> {
        self.inner.events.subscribe()
    }
}

impl Inner {
    fn lock_pending(
        &self,
    ) -> std::sync::MutexGuard<'_, HashMap<u64, oneshot::Sender<Result<Value, String>>>> {
        self.pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn dispatch(&self, mut value: Value) {
        let Some(id) = value.get("id").and_then(Value::as_u64) else {
            let _ = self.events.send(value);
            return;
        };
        let Some(tx) = self.lock_pending().remove(&id) else {
            return;
        };
        let answer = match value.get_mut("error") {
            Some(error) => Err(error
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("unknown error")
                .to_owned()),
            None => Ok(value.get_mut("result").map_or(Value::Null, Value::take)),
        };
        let _ = tx.send(answer);
    }
}
