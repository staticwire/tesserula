//! Minimal Chrome `DevTools` Protocol client over the pipes of `--remote-debugging-pipe`.
//!
//! It sends only the commands it is asked to send. Automation libraries enable
//! domains and override settings on every page, and pages can see some of that.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::unix::pipe;
use tokio::sync::{broadcast, mpsc, oneshot};

#[derive(Debug, thiserror::Error)]
pub enum CdpError {
    #[error("pipe failed: {0}")]
    Pipe(#[from] std::io::Error),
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
    /// Taken when Chromium closes its pipe, which ends every event stream.
    events: Mutex<Option<broadcast::Sender<Value>>>,
}

/// Connection to the browser endpoint; clones share it.
#[derive(Debug, Clone)]
pub struct Connection {
    inner: Arc<Inner>,
}

impl Connection {
    /// Talks to Chromium over the pipes it reads on fd 3 and writes on fd 4; every
    /// message is one JSON object followed by a NUL byte.
    #[must_use]
    pub fn new(mut to_browser: pipe::Sender, from_browser: pipe::Receiver) -> Self {
        let (out, mut outgoing) = mpsc::unbounded_channel::<String>();
        let (events, _) = broadcast::channel(256);
        let inner = Arc::new(Inner {
            out,
            pending: Mutex::default(),
            next: AtomicU64::new(1),
            events: Mutex::new(Some(events)),
        });
        tokio::spawn(async move {
            while let Some(text) = outgoing.recv().await {
                let mut msg = text.into_bytes();
                msg.push(0);
                if to_browser.write_all(&msg).await.is_err() {
                    break;
                }
            }
        });
        let reader = Arc::clone(&inner);
        tokio::spawn(async move {
            let mut from_browser = BufReader::new(from_browser);
            let mut msg = Vec::new();
            while matches!(from_browser.read_until(0, &mut msg).await, Ok(n) if n > 0) {
                if msg.last() == Some(&0) {
                    msg.pop();
                }
                if let Ok(value) = serde_json::from_slice::<Value>(&msg) {
                    reader.dispatch(value);
                }
                msg.clear();
            }
            // Dropping the senders fails every call still waiting and ends every event stream.
            reader.lock_pending().clear();
            reader.lock_events().take();
        });
        Self { inner }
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
        match self.inner.lock_events().as_ref() {
            Some(events) => events.subscribe(),
            // The sender drops at once, so the stream is over from the start.
            None => broadcast::channel(1).1,
        }
    }
}

impl Inner {
    fn lock_events(&self) -> std::sync::MutexGuard<'_, Option<broadcast::Sender<Value>>> {
        self.events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn lock_pending(
        &self,
    ) -> std::sync::MutexGuard<'_, HashMap<u64, oneshot::Sender<Result<Value, String>>>> {
        self.pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn dispatch(&self, mut value: Value) {
        let Some(id) = value.get("id").and_then(Value::as_u64) else {
            if let Some(events) = self.lock_events().as_ref() {
                let _ = events.send(value);
            }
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

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::broadcast::error::RecvError;

    #[tokio::test]
    async fn events_end_when_the_browser_closes_its_pipe() -> std::io::Result<()> {
        let (to_browser, _browser_reads) = pipe::pipe()?;
        let (browser_writes, from_browser) = pipe::pipe()?;
        let conn = Connection::new(to_browser, from_browser);
        let mut before = conn.events();
        drop(browser_writes);
        assert!(matches!(before.recv().await, Err(RecvError::Closed)));
        let mut after = conn.events();
        assert!(matches!(after.recv().await, Err(RecvError::Closed)));
        Ok(())
    }
}
