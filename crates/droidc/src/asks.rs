//! Questions a portal backend puts to the host, each waiting for its answer.
//!
//! The portal frontend hands a backend one object path per request and waits on the method call. An
//! [`Asks`] gives the question an id for the host, serves `org.freedesktop.impl.portal.Request` at that
//! path, so the frontend can close it when the app gives up, and waits for whichever comes first.

use crate::error::{Error, Result};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use zbus::zvariant::OwnedObjectPath;

type Waiting<A> = HashMap<String, async_channel::Sender<Option<A>>>;

/// The questions of one kind that wait on the host; `A` is its answer.
pub struct Asks<A> {
    /// Run-unique prefix for ids, so a restarted link never uses one again.
    epoch: u64,
    next: AtomicU64,
    waiting: Mutex<Waiting<A>>,
}

impl<A: Send + Sync + 'static> Asks<A> {
    pub fn new() -> Arc<Asks<A>> {
        Arc::new(Asks {
            epoch: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or_default(),
            next: AtomicU64::new(1),
            waiting: Mutex::new(HashMap::new()),
        })
    }

    /// A new question's id.
    pub fn id(&self) -> String {
        format!(
            "{}-{}",
            self.epoch,
            self.next.fetch_add(1, Ordering::Relaxed)
        )
    }

    fn take(&self, id: &str) -> Option<async_channel::Sender<Option<A>>> {
        let mut w = self.waiting.lock().unwrap_or_else(|e| e.into_inner());
        w.remove(id)
    }

    /// Hands the host's answer to the question waiting on it. False when none is.
    pub fn answer(&self, id: &str, a: A) -> bool {
        self.take(id).is_some_and(|tx| tx.try_send(Some(a)).is_ok())
    }

    /// Puts question `id` to the host with `send` and waits for its answer. An error says why there is
    /// none: it couldn't be sent, or the app gave up on it.
    pub async fn ask(
        self: &Arc<Self>,
        server: &zbus::ObjectServer,
        handle: &OwnedObjectPath,
        id: &str,
        send: impl FnOnce() -> Result<()>,
    ) -> Result<A> {
        let (tx, rx) = async_channel::bounded(1);
        self.waiting
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id.to_string(), tx);
        let request = Request {
            asks: Arc::clone(self),
            id: id.to_string(),
        };
        let exported = server.at(handle.as_ref(), request).await.unwrap_or(false);
        let answer = match send() {
            Ok(()) => match rx.recv().await {
                Ok(Some(a)) => Ok(a),
                _ => Err(Error::internal("the app closed the request")),
            },
            Err(e) => Err(e),
        };
        self.take(id);
        if exported {
            let _ = server.remove::<Request<A>, _>(handle.as_ref()).await;
        }
        answer
    }
}

/// The object the portal frontend closes when the app gives up.
struct Request<A> {
    asks: Arc<Asks<A>>,
    id: String,
}

#[zbus::interface(name = "org.freedesktop.impl.portal.Request")]
impl<A: Send + Sync + 'static> Request<A> {
    fn close(&self) {
        if let Some(tx) = self.asks.take(&self.id) {
            let _ = tx.try_send(None);
        }
    }
}

/// A guest's words as the host shows them: one line, and not too long.
pub fn one_line(raw: &str, max: usize) -> String {
    let t: String = raw
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(max)
        .collect();
    t.trim().to_string()
}
