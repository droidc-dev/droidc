//! A stand-in for the Secret Service (`org.freedesktop.secrets`) on the container's session bus:
//! the passwords Linux apps save are kept by the host, and handed over once the phone's owner
//! confirms with Android's own fingerprint, face or screen lock.
//!
//! libsecret (browsers, mail and chat apps, `git credential-libsecret`, `secret-tool`) asks this
//! service to store and look up passwords. A desktop's own keyring wants a login password to
//! encrypt with, which a container has none of. So `droidc host-link` serves one collection,
//! `login`, also the `default` alias, and the host keeps what is in it:
//!
//! - At the start the host sends `secrets-index`: every item's label and attributes, without the
//!   secrets. Searches work from that, and find the items locked.
//! - `Unlock` gives a prompt, as the specification has it. Running the prompt sends the host
//!   `secrets-unlock`; the host shows Android's confirmation and answers `secrets-unlocked` with
//!   the secrets, or without. No answer within [`TIMEOUT`] dismisses the prompt.
//! - Every change is sent whole as `secrets-save`: the index and the full store, which the host
//!   encrypts and keeps. `Lock` forgets the secrets here again.
//!
//! Once unlocked, every program on the session bus can read every item, as with any desktop
//! keyring. Secrets cross the bus in the `plain` session algorithm or, for the clients that speak
//! nothing else, the encrypted one (`dh-ietf1024-sha256-aes128-cbc-pkcs7`, [`crate::secret_dh`]);
//! the bus is the person's own either way. There is the one collection:
//! creating another gives it back, and it can't be deleted. A keyring that already owns the name
//! is left in charge.

use crate::error::{Error, Result};
use base64::Engine as _;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use zbus::object_server::SignalEmitter;
use zbus::zvariant::{ObjectPath, OwnedObjectPath, OwnedValue, Value};

pub const NAME: &str = "org.freedesktop.secrets";
pub const PATH: &str = "/org/freedesktop/secrets";
pub const COLLECTION: &str = "/org/freedesktop/secrets/collection/login";
pub const ALIAS: &str = "/org/freedesktop/secrets/aliases/default";
/// The one `plain` session: it keeps nothing per client.
pub const SESSION: &str = "/org/freedesktop/secrets/session/plain";
const SESSIONS: &str = "/org/freedesktop/secrets/session";
/// Encrypted sessions kept at once: opening another forgets the oldest.
const MAX_SESSIONS: usize = 64;
const PROMPT: &str = "/org/freedesktop/secrets/prompt";
/// How long the host has to answer an unlock.
pub const TIMEOUT: Duration = Duration::from_secs(120);

const MAX_ITEMS: usize = 2000;
const MAX_SECRET: usize = 64 * 1024;
const MAX_TEXT: usize = 4096;
const MAX_ATTRIBUTES: usize = 64;
const MAX_STORE: usize = 8 * 1024 * 1024;
const MAX_PROMPTS: usize = 64;

const ITEM_LABEL: &str = "org.freedesktop.Secret.Item.Label";
const ITEM_ATTRIBUTES: &str = "org.freedesktop.Secret.Item.Attributes";
const ITEM_TYPE: &str = "org.freedesktop.Secret.Item.Type";

/// One saved secret. In the index `secret` is absent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Item {
    pub id: u64,
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub attributes: BTreeMap<String, String>,
    /// The item's type (`org.freedesktop.Secret.Generic` for most).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub kind: String,
    #[serde(default)]
    pub created: u64,
    #[serde(default)]
    pub modified: u64,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub content_type: String,
    /// The secret's bytes in base64.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secret: Option<String>,
}

/// What the host keeps: as the index without the secrets, as the data with them.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Store {
    #[serde(default)]
    pub items: Vec<Item>,
}

impl Store {
    /// The store in the host's text, if it is one: not too large, and every id once.
    #[must_use]
    pub fn parse(text: &str) -> Option<Store> {
        if text.len() > MAX_STORE {
            return None;
        }
        let store: Store = serde_json::from_str(text).ok()?;
        let mut ids: Vec<u64> = store.items.iter().map(|i| i.id).collect();
        ids.sort_unstable();
        ids.dedup();
        (store.items.len() <= MAX_ITEMS && ids.len() == store.items.len()).then_some(store)
    }

    /// Labels and attributes, without the secrets.
    #[must_use]
    pub fn index(&self) -> String {
        let bare = Store {
            items: self
                .items
                .iter()
                .map(|i| Item {
                    secret: None,
                    content_type: String::new(),
                    ..i.clone()
                })
                .collect(),
        };
        serde_json::to_string(&bare).unwrap_or_default()
    }

    /// Everything.
    #[must_use]
    pub fn data(&self) -> String {
        serde_json::to_string(self).unwrap_or_default()
    }
}

/// What the stand-in asks of the host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ask {
    /// Have the person confirm, then answer with the data (see [`Server::unlocked`]).
    Unlock { id: String },
    /// Keep these in place of what was kept.
    Save { index: String, data: String },
}

pub type Host = Arc<dyn Fn(Ask) -> Result<()> + Send + Sync>;

struct State {
    items: Vec<Item>,
    locked: bool,
    next_item: u64,
    next_object: u64,
    /// Prompts handed out, by path: what each was asked to unlock.
    prompts: Vec<(String, Vec<OwnedObjectPath>)>,
    /// The unlock the host was asked for, and the prompts that wait on it.
    asked: Option<String>,
    waiting: Vec<String>,
    /// Encrypted sessions, by path: the key each agreed on. Oldest first.
    sessions: Vec<(String, [u8; 16])>,
}

/// What a secret on the wire holds, by the session it names.
fn opened(s: &State, secret: &Secret) -> std::result::Result<Vec<u8>, SecretError> {
    if secret.0.as_str() == SESSION {
        return Ok(secret.2.clone());
    }
    let key = s
        .sessions
        .iter()
        .find(|(p, _)| p == secret.0.as_str())
        .map(|(_, k)| k)
        .ok_or_else(|| SecretError::NoSession("no such session".into()))?;
    crate::secret_dh::open(key, &secret.1, &secret.2).ok_or_else(|| {
        SecretError::ZBus(zbus::Error::from(zbus::fdo::Error::InvalidArgs(
            "the secret isn't encrypted for this session".into(),
        )))
    })
}

/// `item`'s secret for `session`, encrypted if the session is.
fn sealed(s: &State, session: &str, item: &Item) -> std::result::Result<Secret, SecretError> {
    let (_, _, value, content_type) =
        wire(item).ok_or_else(|| SecretError::NoSuchObject("the item is gone".into()))?;
    if session == SESSION {
        return Ok((path(SESSION), Vec::new(), value, content_type));
    }
    let key = s
        .sessions
        .iter()
        .find(|(p, _)| p == session)
        .map(|(_, k)| k)
        .ok_or_else(|| SecretError::NoSession("no such session".into()))?;
    let (iv, data) = crate::secret_dh::seal(key, &value)
        .map_err(|e| SecretError::ZBus(zbus::Error::Failure(e.to_string())))?;
    Ok((path(session), iv, data, content_type))
}

type Shared = Arc<Mutex<State>>;

fn lock(s: &Shared) -> std::sync::MutexGuard<'_, State> {
    s.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[derive(Debug, zbus::DBusError)]
#[zbus(prefix = "org.freedesktop.Secret.Error")]
enum SecretError {
    #[zbus(error)]
    ZBus(zbus::Error),
    IsLocked(String),
    NoSession(String),
    NoSuchObject(String),
}

fn is_locked<T>() -> std::result::Result<T, SecretError> {
    Err(SecretError::IsLocked("the collection is locked".into()))
}

fn too_much<T>(what: &str) -> std::result::Result<T, SecretError> {
    Err(SecretError::ZBus(zbus::Error::from(
        zbus::fdo::Error::LimitsExceeded(what.into()),
    )))
}

/// A secret on the wire: the session, the algorithm's parameters, the value and its content type.
type Secret = (OwnedObjectPath, Vec<u8>, Vec<u8>, String);

fn path(p: &str) -> OwnedObjectPath {
    OwnedObjectPath::try_from(p).expect("a path made here")
}

fn no_prompt() -> OwnedObjectPath {
    path("/")
}

fn item_path(id: u64) -> OwnedObjectPath {
    path(&format!("{COLLECTION}/{id}"))
}

/// The item a path names, under the collection or its alias.
fn item_id(p: &str) -> Option<u64> {
    p.strip_prefix(COLLECTION)
        .or_else(|| p.strip_prefix(ALIAS))?
        .strip_prefix('/')?
        .parse()
        .ok()
}

fn is_ours(p: &str) -> bool {
    p == COLLECTION || p == ALIAS || item_id(p).is_some()
}

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn matches(item: &Item, attributes: &HashMap<String, String>) -> bool {
    attributes
        .iter()
        .all(|(k, v)| item.attributes.get(k) == Some(v))
}

fn fits(attributes: &HashMap<String, String>) -> bool {
    attributes.len() <= MAX_ATTRIBUTES
        && attributes
            .iter()
            .all(|(k, v)| k.len() <= MAX_TEXT && v.len() <= MAX_TEXT)
}

fn wire(item: &Item) -> Option<Secret> {
    let value = base64::engine::general_purpose::STANDARD
        .decode(item.secret.as_deref()?)
        .ok()?;
    let content_type = if item.content_type.is_empty() {
        "text/plain".to_string()
    } else {
        item.content_type.clone()
    };
    Some((path(SESSION), Vec::new(), value, content_type))
}

fn encode(value: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(value)
}

/// Sends the host everything, after a change. Nothing while locked: the secrets aren't here.
fn save(state: &Shared, host: &Host) {
    let store = {
        let s = lock(state);
        if s.locked {
            return;
        }
        Store {
            items: s.items.clone(),
        }
    };
    if let Err(e) = host(Ask::Save {
        index: store.index(),
        data: store.data(),
    }) {
        eprintln!("host-link: warn: saved passwords: {e}");
    }
}

async fn collection_emitter(conn: &zbus::Connection) -> Option<SignalEmitter<'static>> {
    let r = conn
        .object_server()
        .interface::<_, Collection>(COLLECTION)
        .await
        .ok()?;
    Some(r.signal_emitter().to_owned())
}

/// Says that the collection's items, or what is locked, changed.
async fn announce(conn: &zbus::Connection, items: &[u64], locked: bool) {
    let server = conn.object_server();
    for p in [COLLECTION, ALIAS] {
        if let Ok(r) = server.interface::<_, Collection>(p).await {
            let c = r.get().await;
            let _ = c.items_changed(r.signal_emitter()).await;
            if locked {
                let _ = c.locked_changed(r.signal_emitter()).await;
            }
        }
    }
    if locked {
        for id in items {
            if let Ok(r) = server.interface::<_, ItemObject>(item_path(*id)).await {
                let _ = r.get().await.locked_changed(r.signal_emitter()).await;
            }
        }
    }
}

/// Ends a prompt: `Completed` with what it unlocked, or dismissed, and the prompt goes.
async fn complete(conn: &zbus::Connection, state: &Shared, prompt: &str, ok: bool) {
    let objects = {
        let mut s = lock(state);
        s.waiting.retain(|p| p != prompt);
        let Some(i) = s.prompts.iter().position(|(p, _)| p == prompt) else {
            return;
        };
        s.prompts.remove(i).1
    };
    let server = conn.object_server();
    if let Ok(r) = server.interface::<_, Prompt>(prompt).await {
        let result = if ok { objects } else { Vec::new() };
        let _ = Prompt::completed(r.signal_emitter(), !ok, Value::from(result)).await;
    }
    let _ = server.remove::<Prompt, _>(prompt).await;
}

/// The host's answer to unlock `id`. With `ok` the collection opens with `data` (nothing kept yet
/// without); data that can't be read is no answer, so a later save can't replace what the host has.
async fn finish(
    conn: &zbus::Connection,
    state: &Shared,
    host: &Host,
    id: &str,
    ok: bool,
    data: Option<&str>,
) -> bool {
    let store = match (ok, data) {
        (true, Some(text)) => {
            Store::parse(text).filter(|s| s.items.iter().all(|i| i.secret.is_some()))
        }
        (true, None) => Some(Store::default()),
        (false, _) => None,
    };
    let (waiting, old, new) = {
        let mut s = lock(state);
        if s.asked.as_deref() != Some(id) {
            return false;
        }
        s.asked = None;
        let waiting = std::mem::take(&mut s.waiting);
        let old: Vec<u64> = s.items.iter().map(|i| i.id).collect();
        if let Some(store) = &store {
            s.items = store.items.clone();
            s.next_item = s
                .next_item
                .max(s.items.iter().map(|i| i.id + 1).max().unwrap_or(1));
            s.locked = false;
        }
        let new: Vec<u64> = s.items.iter().map(|i| i.id).collect();
        (waiting, old, new)
    };
    let ok = store.is_some();
    if ok {
        let server = conn.object_server();
        for id in old.iter().filter(|i| !new.contains(i)) {
            let _ = server.remove::<ItemObject, _>(item_path(*id)).await;
        }
        for id in new.iter().filter(|i| !old.contains(i)) {
            let _ = server
                .at(item_path(*id), ItemObject::new(*id, state, host))
                .await;
        }
        announce(conn, &new, true).await;
    }
    for prompt in waiting {
        complete(conn, state, &prompt, ok).await;
    }
    true
}

struct Service {
    state: Shared,
    host: Host,
}

#[zbus::interface(name = "org.freedesktop.Secret.Service")]
impl Service {
    async fn open_session(
        &self,
        algorithm: &str,
        input: Value<'_>,
        #[zbus(object_server)] server: &zbus::ObjectServer,
    ) -> zbus::fdo::Result<(OwnedValue, OwnedObjectPath)> {
        let failed = |e: zbus::zvariant::Error| zbus::fdo::Error::Failed(e.to_string());
        if algorithm == "plain" {
            let output = Value::from("").try_to_owned().map_err(failed)?;
            return Ok((output, path(SESSION)));
        }
        if algorithm != crate::secret_dh::ALGORITHM {
            return Err(zbus::fdo::Error::NotSupported(format!(
                "plain and {} only",
                crate::secret_dh::ALGORITHM
            )));
        }
        let theirs = Vec::<u8>::try_from(input)
            .map_err(|_| zbus::fdo::Error::InvalidArgs("a public key, as bytes".into()))?;
        let (ours, key) = crate::secret_dh::exchange(&theirs)
            .map_err(|e| zbus::fdo::Error::InvalidArgs(e.to_string()))?;
        let (session, dropped) = {
            let mut s = lock(&self.state);
            s.next_object += 1;
            let session = format!("{SESSIONS}/s{}", s.next_object);
            s.sessions.push((session.clone(), key));
            let dropped = (s.sessions.len() > MAX_SESSIONS).then(|| s.sessions.remove(0).0);
            (session, dropped)
        };
        if let Some(old) = dropped {
            let _ = server.remove::<Session, _>(old.as_str()).await;
        }
        let object = Session {
            state: Some(self.state.clone()),
            path: session.clone(),
        };
        let _ = server.at(session.as_str(), object).await;
        let output = Value::from(ours.to_vec()).try_to_owned().map_err(failed)?;
        Ok((output, path(&session)))
    }

    /// There is the one collection, which every request for one gets.
    fn create_collection(
        &self,
        _properties: HashMap<String, OwnedValue>,
        _alias: &str,
    ) -> (OwnedObjectPath, OwnedObjectPath) {
        (path(COLLECTION), no_prompt())
    }

    fn search_items(
        &self,
        attributes: HashMap<String, String>,
    ) -> (Vec<OwnedObjectPath>, Vec<OwnedObjectPath>) {
        let s = lock(&self.state);
        let found: Vec<OwnedObjectPath> = s
            .items
            .iter()
            .filter(|i| matches(i, &attributes))
            .map(|i| item_path(i.id))
            .collect();
        if s.locked {
            (Vec::new(), found)
        } else {
            (found, Vec::new())
        }
    }

    async fn unlock(
        &self,
        objects: Vec<OwnedObjectPath>,
        #[zbus(object_server)] server: &zbus::ObjectServer,
    ) -> zbus::fdo::Result<(Vec<OwnedObjectPath>, OwnedObjectPath)> {
        let ours: Vec<OwnedObjectPath> = objects
            .into_iter()
            .filter(|o| is_ours(o.as_str()))
            .collect();
        let (prompt, dropped) = {
            let mut s = lock(&self.state);
            if !s.locked || ours.is_empty() {
                return Ok((ours, no_prompt()));
            }
            s.next_object += 1;
            let prompt = format!("{PROMPT}/p{}", s.next_object);
            s.prompts.push((prompt.clone(), ours));
            // A prompt nobody ran is forgotten once there are many.
            let dropped = (s.prompts.len() > MAX_PROMPTS)
                .then(|| s.prompts.remove(0).0)
                .filter(|p| !s.waiting.contains(p));
            (prompt, dropped)
        };
        if let Some(old) = dropped {
            let _ = server.remove::<Prompt, _>(old.as_str()).await;
        }
        server
            .at(
                prompt.as_str(),
                Prompt {
                    state: self.state.clone(),
                    host: self.host.clone(),
                    path: prompt.clone(),
                },
            )
            .await?;
        Ok((Vec::new(), path(&prompt)))
    }

    /// Forgets the secrets here; the host still has them.
    async fn lock(
        &self,
        objects: Vec<OwnedObjectPath>,
        #[zbus(connection)] conn: &zbus::Connection,
    ) -> (Vec<OwnedObjectPath>, OwnedObjectPath) {
        let ours: Vec<OwnedObjectPath> = objects
            .into_iter()
            .filter(|o| is_ours(o.as_str()))
            .collect();
        let ids = {
            let mut s = lock(&self.state);
            if ours.is_empty() || s.locked {
                return (ours, no_prompt());
            }
            s.locked = true;
            for i in &mut s.items {
                i.secret = None;
            }
            s.items.iter().map(|i| i.id).collect::<Vec<u64>>()
        };
        announce(conn, &ids, true).await;
        (ours, no_prompt())
    }

    fn get_secrets(
        &self,
        items: Vec<OwnedObjectPath>,
        session: OwnedObjectPath,
    ) -> std::result::Result<HashMap<OwnedObjectPath, Secret>, SecretError> {
        let s = lock(&self.state);
        if session.as_str() != SESSION && !s.sessions.iter().any(|(p, _)| p == session.as_str()) {
            return Err(SecretError::NoSession("no such session".into()));
        }
        if s.locked {
            return is_locked();
        }
        Ok(items
            .into_iter()
            .filter_map(|p| {
                let id = item_id(p.as_str())?;
                let item = s.items.iter().find(|i| i.id == id)?;
                Some((p, sealed(&s, session.as_str(), item).ok()?))
            })
            .collect())
    }

    fn read_alias(&self, name: &str) -> OwnedObjectPath {
        if name == "default" {
            path(COLLECTION)
        } else {
            no_prompt()
        }
    }

    fn set_alias(&self, _name: &str, _collection: OwnedObjectPath) -> zbus::fdo::Result<()> {
        Err(zbus::fdo::Error::NotSupported(
            "there is the one collection".into(),
        ))
    }

    #[zbus(property)]
    fn collections(&self) -> Vec<OwnedObjectPath> {
        vec![path(COLLECTION)]
    }
}

/// The `plain` session, which is everyone's and has no state, or an encrypted one.
struct Session {
    state: Option<Shared>,
    path: String,
}

#[zbus::interface(name = "org.freedesktop.Secret.Session")]
impl Session {
    /// Forgets an encrypted session's key. Closing the plain one changes nothing.
    async fn close(&self, #[zbus(object_server)] server: &zbus::ObjectServer) {
        let Some(state) = &self.state else { return };
        lock(state).sessions.retain(|(p, _)| p != &self.path);
        let (server, path) = (server.clone(), self.path.clone());
        // Not from inside its own call.
        std::thread::spawn(move || {
            let _ = zbus::block_on(server.remove::<Session, _>(path.as_str()));
        });
    }
}

struct Prompt {
    state: Shared,
    host: Host,
    path: String,
}

#[zbus::interface(name = "org.freedesktop.Secret.Prompt")]
impl Prompt {
    /// Asks the host, unless an unlock is already asked for: then this prompt waits on that one.
    fn prompt(
        &self,
        _window_id: &str,
        #[zbus(connection)] conn: &zbus::Connection,
    ) -> zbus::fdo::Result<()> {
        let (conn, state, host) = (conn.clone(), self.state.clone(), self.host.clone());
        let prompt = self.path.clone();
        let ask = {
            let mut s = lock(&self.state);
            if !s.prompts.iter().any(|(p, _)| p == &prompt) {
                return Err(zbus::fdo::Error::Failed("the prompt is over".into()));
            }
            if !s.locked {
                None
            } else {
                if !s.waiting.contains(&prompt) {
                    s.waiting.push(prompt.clone());
                }
                if s.asked.is_some() {
                    return Ok(());
                }
                s.next_object += 1;
                let id = format!("u{}", s.next_object);
                s.asked = Some(id.clone());
                Some(id)
            }
        };
        // On another thread, so this call answers first.
        std::thread::spawn(move || {
            match ask {
                // Unlocked since the prompt was made.
                None => zbus::block_on(complete(&conn, &state, &prompt, true)),
                Some(id) => {
                    if let Err(e) = host(Ask::Unlock { id: id.clone() }) {
                        eprintln!("host-link: warn: saved passwords: {e}");
                        zbus::block_on(finish(&conn, &state, &host, &id, false, None));
                        return;
                    }
                    std::thread::sleep(TIMEOUT);
                    zbus::block_on(finish(&conn, &state, &host, &id, false, None));
                }
            }
        });
        Ok(())
    }

    fn dismiss(&self, #[zbus(connection)] conn: &zbus::Connection) {
        let (conn, state, prompt) = (conn.clone(), self.state.clone(), self.path.clone());
        std::thread::spawn(move || zbus::block_on(complete(&conn, &state, &prompt, false)));
    }

    #[zbus(signal)]
    async fn completed(
        emitter: &SignalEmitter<'_>,
        dismissed: bool,
        result: Value<'_>,
    ) -> zbus::Result<()>;
}

struct Collection {
    state: Shared,
    host: Host,
}

#[zbus::interface(name = "org.freedesktop.Secret.Collection")]
impl Collection {
    fn delete(&self) -> zbus::fdo::Result<OwnedObjectPath> {
        Err(zbus::fdo::Error::NotSupported(
            "the collection can't be deleted".into(),
        ))
    }

    fn search_items(&self, attributes: HashMap<String, String>) -> Vec<OwnedObjectPath> {
        lock(&self.state)
            .items
            .iter()
            .filter(|i| matches(i, &attributes))
            .map(|i| item_path(i.id))
            .collect()
    }

    async fn create_item(
        &self,
        properties: HashMap<String, OwnedValue>,
        secret: Secret,
        replace: bool,
        #[zbus(connection)] conn: &zbus::Connection,
    ) -> std::result::Result<(OwnedObjectPath, OwnedObjectPath), SecretError> {
        let value = opened(&lock(&self.state), &secret)?;
        let secret: Secret = (secret.0, Vec::new(), value, secret.3);
        let text = |key: &str| -> String {
            properties
                .get(key)
                .and_then(|v| v.downcast_ref::<&str>().ok())
                .unwrap_or_default()
                .to_string()
        };
        let label = text(ITEM_LABEL);
        let kind = text(ITEM_TYPE);
        let attributes: HashMap<String, String> = properties
            .get(ITEM_ATTRIBUTES)
            .and_then(|v| v.try_clone().ok())
            .and_then(|v| HashMap::<String, String>::try_from(v).ok())
            .unwrap_or_default();
        if secret.2.len() > MAX_SECRET
            || label.len() > MAX_TEXT
            || kind.len() > MAX_TEXT
            || secret.3.len() > MAX_TEXT
            || !fits(&attributes)
        {
            return too_much("the item is too large");
        }
        let (id, created) = {
            let mut s = lock(&self.state);
            if s.locked {
                return is_locked();
            }
            let at = now();
            let same = replace
                .then(|| {
                    s.items.iter().position(|i| {
                        i.attributes.len() == attributes.len() && matches(i, &attributes)
                    })
                })
                .flatten();
            if let Some(i) = same {
                let item = &mut s.items[i];
                item.label = label;
                item.kind = kind;
                item.modified = at;
                item.content_type = secret.3;
                item.secret = Some(encode(&secret.2));
                (item.id, false)
            } else {
                if s.items.len() >= MAX_ITEMS {
                    return too_much("the collection is full");
                }
                let id = s.next_item.max(1);
                s.next_item = id + 1;
                s.items.push(Item {
                    id,
                    label,
                    attributes: attributes.into_iter().collect(),
                    kind,
                    created: at,
                    modified: at,
                    content_type: secret.3,
                    secret: Some(encode(&secret.2)),
                });
                (id, true)
            }
        };
        let item = item_path(id);
        if created {
            conn.object_server()
                .at(&item, ItemObject::new(id, &self.state, &self.host))
                .await?;
        }
        save(&self.state, &self.host);
        if let Some(e) = collection_emitter(conn).await {
            let p = ObjectPath::from(&item);
            let _ = if created {
                Collection::item_created(&e, p).await
            } else {
                Collection::item_changed(&e, p).await
            };
        }
        if created {
            announce(conn, &[], false).await;
        }
        Ok((item, no_prompt()))
    }

    #[zbus(property)]
    fn items(&self) -> Vec<OwnedObjectPath> {
        lock(&self.state)
            .items
            .iter()
            .map(|i| item_path(i.id))
            .collect()
    }

    #[zbus(property)]
    fn label(&self) -> String {
        "Login".into()
    }

    #[zbus(property)]
    fn locked(&self) -> bool {
        lock(&self.state).locked
    }

    #[zbus(property)]
    fn created(&self) -> u64 {
        0
    }

    #[zbus(property)]
    fn modified(&self) -> u64 {
        lock(&self.state)
            .items
            .iter()
            .map(|i| i.modified)
            .max()
            .unwrap_or(0)
    }

    #[zbus(signal)]
    async fn item_created(emitter: &SignalEmitter<'_>, item: ObjectPath<'_>) -> zbus::Result<()>;
    #[zbus(signal)]
    async fn item_deleted(emitter: &SignalEmitter<'_>, item: ObjectPath<'_>) -> zbus::Result<()>;
    #[zbus(signal)]
    async fn item_changed(emitter: &SignalEmitter<'_>, item: ObjectPath<'_>) -> zbus::Result<()>;
}

struct ItemObject {
    id: u64,
    state: Shared,
    host: Host,
}

impl ItemObject {
    fn new(id: u64, state: &Shared, host: &Host) -> ItemObject {
        ItemObject {
            id,
            state: state.clone(),
            host: host.clone(),
        }
    }

    fn read<T: Default>(&self, f: impl FnOnce(&Item) -> T) -> T {
        lock(&self.state)
            .items
            .iter()
            .find(|i| i.id == self.id)
            .map(f)
            .unwrap_or_default()
    }

    /// Changes the item, which only an unlocked collection allows, and tells the host.
    fn change(&self, f: impl FnOnce(&mut Item)) -> std::result::Result<(), SecretError> {
        {
            let mut s = lock(&self.state);
            if s.locked {
                return is_locked();
            }
            let Some(item) = s.items.iter_mut().find(|i| i.id == self.id) else {
                return Err(SecretError::NoSuchObject("the item is gone".into()));
            };
            f(item);
            item.modified = now();
        }
        save(&self.state, &self.host);
        Ok(())
    }

    async fn changed(&self, conn: &zbus::Connection) {
        if let Some(e) = collection_emitter(conn).await {
            let _ = Collection::item_changed(&e, ObjectPath::from(&item_path(self.id))).await;
        }
    }
}

#[zbus::interface(name = "org.freedesktop.Secret.Item")]
impl ItemObject {
    async fn delete(
        &self,
        #[zbus(connection)] conn: &zbus::Connection,
    ) -> std::result::Result<OwnedObjectPath, SecretError> {
        {
            let mut s = lock(&self.state);
            if s.locked {
                return is_locked();
            }
            s.items.retain(|i| i.id != self.id);
        }
        save(&self.state, &self.host);
        if let Some(e) = collection_emitter(conn).await {
            let _ = Collection::item_deleted(&e, ObjectPath::from(&item_path(self.id))).await;
        }
        announce(conn, &[], false).await;
        // The object goes once this call has answered.
        let (conn, id) = (conn.clone(), self.id);
        std::thread::spawn(move || {
            let _ = zbus::block_on(conn.object_server().remove::<ItemObject, _>(item_path(id)));
        });
        Ok(no_prompt())
    }

    /// One value, the secret's struct: a tuple returned bare would be four.
    fn get_secret(&self, session: OwnedObjectPath) -> std::result::Result<(Secret,), SecretError> {
        let s = lock(&self.state);
        if session.as_str() != SESSION && !s.sessions.iter().any(|(p, _)| p == session.as_str()) {
            return Err(SecretError::NoSession("no such session".into()));
        }
        if s.locked {
            return is_locked();
        }
        let item = s
            .items
            .iter()
            .find(|i| i.id == self.id)
            .ok_or_else(|| SecretError::NoSuchObject("the item is gone".into()))?;
        sealed(&s, session.as_str(), item).map(|secret| (secret,))
    }

    async fn set_secret(
        &self,
        secret: Secret,
        #[zbus(connection)] conn: &zbus::Connection,
    ) -> std::result::Result<(), SecretError> {
        let value = opened(&lock(&self.state), &secret)?;
        let secret: Secret = (secret.0, Vec::new(), value, secret.3);
        if secret.2.len() > MAX_SECRET || secret.3.len() > MAX_TEXT {
            return too_much("the secret is too large");
        }
        self.change(|i| {
            i.secret = Some(encode(&secret.2));
            i.content_type = secret.3;
        })?;
        self.changed(conn).await;
        Ok(())
    }

    #[zbus(property)]
    fn locked(&self) -> bool {
        lock(&self.state).locked
    }

    #[zbus(property)]
    fn attributes(&self) -> HashMap<String, String> {
        self.read(|i| i.attributes.clone().into_iter().collect())
    }

    #[zbus(property)]
    fn set_attributes(&mut self, attributes: HashMap<String, String>) -> zbus::Result<()> {
        if !fits(&attributes) {
            return Err(zbus::fdo::Error::LimitsExceeded("too many attributes".into()).into());
        }
        self.change(|i| i.attributes = attributes.into_iter().collect())
            .map_err(|e| zbus::Error::Failure(e.to_string()))
    }

    #[zbus(property)]
    fn label(&self) -> String {
        self.read(|i| i.label.clone())
    }

    #[zbus(property)]
    fn set_label(&mut self, label: String) -> zbus::Result<()> {
        if label.len() > MAX_TEXT {
            return Err(zbus::fdo::Error::LimitsExceeded("the label is too long".into()).into());
        }
        self.change(|i| i.label = label)
            .map_err(|e| zbus::Error::Failure(e.to_string()))
    }

    #[zbus(property, name = "Type")]
    fn kind(&self) -> String {
        self.read(|i| i.kind.clone())
    }

    #[zbus(property)]
    fn created(&self) -> u64 {
        self.read(|i| i.created)
    }

    #[zbus(property)]
    fn modified(&self) -> u64 {
        self.read(|i| i.modified)
    }
}

/// The stand-in, once it owns the name.
pub struct Server {
    conn: zbus::blocking::Connection,
    state: Shared,
    host: Host,
}

impl Server {
    /// Serves the Secret Service on `conn` and takes the name, locked and empty until the host's
    /// index comes ([`Server::set_index`]).
    ///
    /// # Errors
    /// Another keyring owns the name.
    pub fn serve(conn: zbus::blocking::Connection, host: Host) -> Result<Server> {
        let ctx = |e: zbus::Error| Error::internal(format!("session bus: {e}"));
        let state: Shared = Arc::new(Mutex::new(State {
            items: Vec::new(),
            locked: true,
            next_item: 1,
            next_object: 0,
            sessions: Vec::new(),
            prompts: Vec::new(),
            asked: None,
            waiting: Vec::new(),
        }));
        {
            let os = conn.object_server();
            os.at(
                PATH,
                Service {
                    state: state.clone(),
                    host: host.clone(),
                },
            )
            .map_err(ctx)?;
            os.at(
                SESSION,
                Session {
                    state: None,
                    path: SESSION.into(),
                },
            )
            .map_err(ctx)?;
            for p in [COLLECTION, ALIAS] {
                os.at(
                    p,
                    Collection {
                        state: state.clone(),
                        host: host.clone(),
                    },
                )
                .map_err(ctx)?;
            }
        }
        use zbus::fdo::RequestNameFlags as F;
        match conn.request_name_with_flags(NAME, F::DoNotQueue.into()) {
            Ok(zbus::fdo::RequestNameReply::PrimaryOwner) => Ok(Server { conn, state, host }),
            Ok(_) => Err(Error::new(
                crate::error::ErrorKind::Locked,
                format!("{NAME} is owned by another service"),
            )),
            Err(e) => Err(ctx(e)),
        }
    }

    /// The host's index: what is saved, without the secrets. Taken while locked; once unlocked the
    /// items here are the truth.
    pub fn set_index(&self, index: Option<&str>) {
        let Some(store) = index.and_then(Store::parse) else {
            return;
        };
        let (old, new) = {
            let mut s = lock(&self.state);
            if !s.locked || s.asked.is_some() {
                return;
            }
            let old: Vec<u64> = s.items.iter().map(|i| i.id).collect();
            s.items = store
                .items
                .into_iter()
                .map(|i| Item { secret: None, ..i })
                .collect();
            s.next_item = s
                .next_item
                .max(s.items.iter().map(|i| i.id + 1).max().unwrap_or(1));
            (old, s.items.iter().map(|i| i.id).collect::<Vec<u64>>())
        };
        let conn = self.conn.inner();
        zbus::block_on(async {
            let server = conn.object_server();
            for id in old.iter().filter(|i| !new.contains(i)) {
                let _ = server.remove::<ItemObject, _>(item_path(*id)).await;
            }
            for id in new.iter().filter(|i| !old.contains(i)) {
                let _ = server
                    .at(
                        item_path(*id),
                        ItemObject::new(*id, &self.state, &self.host),
                    )
                    .await;
            }
            announce(conn, &[], false).await;
        });
    }

    /// The host's answer to unlock `id`. False when nothing waits on it.
    pub fn unlocked(&self, id: &str, ok: bool, data: Option<&str>) -> bool {
        zbus::block_on(finish(
            self.conn.inner(),
            &self.state,
            &self.host,
            id,
            ok,
            data,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(id: u64, user: &str, secret: Option<&str>) -> Item {
        Item {
            id,
            label: format!("{user} at example"),
            attributes: [
                ("user".to_string(), user.to_string()),
                ("server".to_string(), "example.org".to_string()),
            ]
            .into_iter()
            .collect(),
            kind: "org.freedesktop.Secret.Generic".into(),
            created: 1,
            modified: 2,
            content_type: secret.map_or(String::new(), |_| "text/plain".into()),
            secret: secret.map(|s| encode(s.as_bytes())),
        }
    }

    #[test]
    fn the_index_has_no_secrets() {
        let store = Store {
            items: vec![item(1, "ada", Some("hunter2")), item(2, "bo", Some("x"))],
        };
        let index = store.index();
        assert!(!index.contains(&encode(b"hunter2")), "{index}");
        assert!(!index.contains("secret"), "{index}");
        let read = Store::parse(&index).unwrap();
        assert_eq!(read.items[0].attributes["user"], "ada");
        assert_eq!(read.items[0].secret, None);
        assert_eq!(Store::parse(&store.data()).unwrap(), store);
        // The same id twice, or what isn't a store, is refused.
        let twice = Store {
            items: vec![item(1, "a", None), item(1, "b", None)],
        };
        assert_eq!(Store::parse(&twice.data()), None);
        assert_eq!(Store::parse("{"), None);
        assert_eq!(item_id(&format!("{COLLECTION}/7")), Some(7));
        assert_eq!(item_id(&format!("{ALIAS}/7")), Some(7));
        assert_eq!(item_id(COLLECTION), None);
        assert_eq!(item_id("/org/freedesktop/secrets/collection/other/7"), None);
    }

    /// The whole of it on a real bus, as libsecret goes about it: search, unlock through a
    /// prompt, read, store, lock.
    #[test]
    fn passwords_are_found_locked_and_opened_by_the_host() {
        let Some(daemon) = crate::test_support::BusGuard::session() else {
            eprintln!("skipped: no dbus-daemon");
            return;
        };
        let addr = daemon.address.trim().to_string();
        let conn = || {
            zbus::blocking::connection::Builder::address(addr.as_str())
                .unwrap()
                .build()
                .unwrap()
        };
        let asked = Arc::new(Mutex::new(Vec::<Ask>::new()));
        let host: Host = {
            let a = asked.clone();
            Arc::new(move |ask| {
                a.lock().unwrap().push(ask);
                Ok(())
            })
        };
        let kept = Store {
            items: vec![item(3, "ada", Some("hunter2"))],
        };
        let server = Server::serve(conn(), host).unwrap();
        server.set_index(Some(&kept.index()));

        let app = conn();
        const SERVICE: &str = "org.freedesktop.Secret.Service";
        const ITEM: &str = "org.freedesktop.Secret.Item";
        let wanted: HashMap<&str, &str> = [("user", "ada")].into_iter().collect();
        let search = || -> (Vec<OwnedObjectPath>, Vec<OwnedObjectPath>) {
            app.call_method(Some(NAME), PATH, Some(SERVICE), "SearchItems", &(&wanted,))
                .unwrap()
                .body()
                .deserialize()
                .unwrap()
        };
        let (open, locked) = search();
        assert!(open.is_empty());
        assert_eq!(locked, [item_path(3)]);

        // An algorithm nobody has, and a public key that is no key, are refused.
        let open = |algorithm: &str, input: Value<'_>| {
            app.call_method(
                Some(NAME),
                PATH,
                Some(SERVICE),
                "OpenSession",
                &(algorithm, input),
            )
        };
        let other = open("dh-ietf2048", Value::from(vec![2u8]));
        assert!(format!("{other:?}").contains("NotSupported"), "{other:?}");
        let weak = open(crate::secret_dh::ALGORITHM, Value::from(vec![1u8]));
        assert!(format!("{weak:?}").contains("InvalidArgs"), "{weak:?}");
        let (_, session): (OwnedValue, OwnedObjectPath) = app
            .call_method(
                Some(NAME),
                PATH,
                Some(SERVICE),
                "OpenSession",
                &("plain", Value::from("")),
            )
            .unwrap()
            .body()
            .deserialize()
            .unwrap();
        assert_eq!(session.as_str(), SESSION);

        let get = |c: &zbus::blocking::Connection| {
            c.call_method(
                Some(NAME),
                item_path(3),
                Some(ITEM),
                "GetSecret",
                &(&session,),
            )
        };
        let refused = get(&app);
        assert!(format!("{refused:?}").contains("IsLocked"), "{refused:?}");

        // Unlock gives a prompt; running it asks the host.
        let (unlocked, prompt): (Vec<OwnedObjectPath>, OwnedObjectPath) = app
            .call_method(Some(NAME), PATH, Some(SERVICE), "Unlock", &(&locked,))
            .unwrap()
            .body()
            .deserialize()
            .unwrap();
        assert!(unlocked.is_empty());
        assert!(prompt.as_str().starts_with(PROMPT), "{prompt}");
        let done = zbus::blocking::Proxy::new(
            &app,
            NAME,
            prompt.as_str().to_string(),
            "org.freedesktop.Secret.Prompt",
        )
        .unwrap();
        let mut completed = done.receive_signal("Completed").unwrap();
        done.call_method("Prompt", &("",)).unwrap();
        let id = {
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            loop {
                if let Some(Ask::Unlock { id }) = asked.lock().unwrap().first().cloned() {
                    break id;
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "the host was not asked"
                );
                std::thread::sleep(Duration::from_millis(20));
            }
        };
        // Data that can't be read opens nothing, and an unknown id is nobody's.
        assert!(!server.unlocked("nobody", true, Some(&kept.data())));
        assert!(server.unlocked(&id, true, Some(&kept.data())));
        let signal = completed.next().unwrap();
        let (dismissed, result): (bool, OwnedValue) = signal.body().deserialize().unwrap();
        assert!(!dismissed);
        let opened = Vec::<OwnedObjectPath>::try_from(result).unwrap();
        assert_eq!(opened, [item_path(3)]);

        let (_, _, value, content_type): Secret = get(&app).unwrap().body().deserialize().unwrap();
        assert_eq!(value, b"hunter2");
        assert_eq!(content_type, "text/plain");
        let (open, locked) = search();
        assert_eq!(open, [item_path(3)]);
        assert!(locked.is_empty());

        // Storing through the alias, as libsecret does; the host gets everything to keep.
        let mut properties: HashMap<&str, Value<'_>> = HashMap::new();
        properties.insert(ITEM_LABEL, Value::from("bo at example"));
        let attributes: HashMap<&str, &str> = [("user", "bo")].into_iter().collect();
        properties.insert(ITEM_ATTRIBUTES, Value::from(attributes));
        let secret: Secret = (
            session.clone(),
            Vec::new(),
            b"s3cret".to_vec(),
            "text/plain".into(),
        );
        let create = |replace: bool| -> (OwnedObjectPath, OwnedObjectPath) {
            app.call_method(
                Some(NAME),
                ALIAS,
                Some("org.freedesktop.Secret.Collection"),
                "CreateItem",
                &(&properties, &secret, replace),
            )
            .unwrap()
            .body()
            .deserialize()
            .unwrap()
        };
        let (made, no) = create(true);
        assert_eq!(made, item_path(4));
        assert_eq!(no.as_str(), "/");
        // The same attributes again replace it.
        assert_eq!(create(true).0, item_path(4));
        let saved = asked
            .lock()
            .unwrap()
            .iter()
            .rev()
            .find_map(|a| match a {
                Ask::Save { index, data } => Some((index.clone(), data.clone())),
                Ask::Unlock { .. } => None,
            })
            .unwrap();
        let data = Store::parse(&saved.1).unwrap();
        assert_eq!(data.items.len(), 2);
        assert_eq!(
            data.items[1].secret.as_deref(),
            Some(encode(b"s3cret").as_str())
        );
        assert!(!saved.0.contains(&encode(b"s3cret")));
        let items: Vec<OwnedObjectPath> = app
            .call_method(
                Some(NAME),
                COLLECTION,
                Some("org.freedesktop.DBus.Properties"),
                "Get",
                &("org.freedesktop.Secret.Collection", "Items"),
            )
            .unwrap()
            .body()
            .deserialize::<OwnedValue>()
            .unwrap()
            .try_into()
            .unwrap();
        assert_eq!(items, [item_path(3), item_path(4)]);

        // Deleting one, then locking: the secrets are forgotten here.
        app.call_method(Some(NAME), item_path(3), Some(ITEM), "Delete", &())
            .unwrap();
        let (open, _) = search();
        assert!(open.is_empty());
        let all = vec![path(COLLECTION)];
        app.call_method(Some(NAME), PATH, Some(SERVICE), "Lock", &(&all,))
            .unwrap();
        let after = app.call_method(
            Some(NAME),
            item_path(4),
            Some(ITEM),
            "GetSecret",
            &(&session,),
        );
        assert!(format!("{after:?}").contains("IsLocked"), "{after:?}");

        // A second keyring can't take the name.
        let other: Host = Arc::new(|_| Ok(()));
        assert!(Server::serve(conn(), other).is_err());
    }

    #[test]
    fn a_refusal_dismisses_the_prompt_and_keeps_it_locked() {
        let Some(daemon) = crate::test_support::BusGuard::session() else {
            eprintln!("skipped: no dbus-daemon");
            return;
        };
        let addr = daemon.address.trim().to_string();
        let conn = || {
            zbus::blocking::connection::Builder::address(addr.as_str())
                .unwrap()
                .build()
                .unwrap()
        };
        let asked = Arc::new(Mutex::new(Vec::<Ask>::new()));
        let host: Host = {
            let a = asked.clone();
            Arc::new(move |ask| {
                a.lock().unwrap().push(ask);
                Ok(())
            })
        };
        let server = Server::serve(conn(), host).unwrap();
        let app = conn();
        let all = vec![path(ALIAS)];
        let (_, prompt): (Vec<OwnedObjectPath>, OwnedObjectPath) = app
            .call_method(
                Some(NAME),
                PATH,
                Some("org.freedesktop.Secret.Service"),
                "Unlock",
                &(&all,),
            )
            .unwrap()
            .body()
            .deserialize()
            .unwrap();
        let done = zbus::blocking::Proxy::new(
            &app,
            NAME,
            prompt.as_str().to_string(),
            "org.freedesktop.Secret.Prompt",
        )
        .unwrap();
        let mut completed = done.receive_signal("Completed").unwrap();
        done.call_method("Prompt", &("",)).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        let id = loop {
            if let Some(Ask::Unlock { id }) = asked.lock().unwrap().first().cloned() {
                break id;
            }
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(20));
        };
        // What can't be read is a refusal too: nothing here may replace what the host has.
        assert!(server.unlocked(&id, true, Some("not a store")));
        let (dismissed, _): (bool, OwnedValue) =
            completed.next().unwrap().body().deserialize().unwrap();
        assert!(dismissed);
        let locked: bool = app
            .call_method(
                Some(NAME),
                COLLECTION,
                Some("org.freedesktop.DBus.Properties"),
                "Get",
                &("org.freedesktop.Secret.Collection", "Locked"),
            )
            .unwrap()
            .body()
            .deserialize::<OwnedValue>()
            .unwrap()
            .try_into()
            .unwrap();
        assert!(locked);
        assert!(!asked
            .lock()
            .unwrap()
            .iter()
            .any(|a| matches!(a, Ask::Save { .. })));
    }

    /// Python's SecretStorage speaks only the encrypted transport. Runs where it is installed
    /// (`DROIDC_TEST_PYTHONPATH` may say where); skipped elsewhere.
    #[test]
    fn a_client_that_only_encrypts_reads_and_saves() {
        let python = |code: &str, addr: Option<&str>| {
            let mut c = std::process::Command::new("python3");
            c.args(["-c", code]);
            if let Ok(p) = std::env::var("DROIDC_TEST_PYTHONPATH") {
                c.env("PYTHONPATH", p);
            }
            if let Some(a) = addr {
                c.env("DBUS_SESSION_BUS_ADDRESS", a);
            }
            c.output()
        };
        if !python("import secretstorage", None).is_ok_and(|o| o.status.success()) {
            eprintln!("skipped: no python3 with secretstorage");
            return;
        }
        let Some(daemon) = crate::test_support::BusGuard::session() else {
            eprintln!("skipped: no dbus-daemon");
            return;
        };
        let addr = daemon.address.trim().to_string();
        let conn = zbus::blocking::connection::Builder::address(addr.as_str())
            .unwrap()
            .build()
            .unwrap();
        let (asks, asked) = std::sync::mpsc::channel::<Ask>();
        let asks = Mutex::new(asks);
        let host: Host = Arc::new(move |ask| {
            let _ = asks.lock().unwrap().send(ask);
            Ok(())
        });
        let kept = Store {
            items: vec![item(3, "ada", Some("hunter2"))],
        };
        let server = Arc::new(Server::serve(conn, host).unwrap());
        server.set_index(Some(&kept.index()));
        // The host: says yes to the unlock, and keeps what is saved.
        let saved = Arc::new(Mutex::new(None::<String>));
        {
            let (server, saved, data) = (server.clone(), saved.clone(), kept.data());
            std::thread::spawn(move || {
                for ask in asked {
                    match ask {
                        Ask::Unlock { id } => {
                            server.unlocked(&id, true, Some(&data));
                        }
                        Ask::Save { data, .. } => *saved.lock().unwrap() = Some(data),
                    }
                }
            });
        }
        let out = python(
            r#"
import secretstorage
bus = secretstorage.dbus_init()
col = secretstorage.get_default_collection(bus)
assert col.is_locked()
assert not col.unlock()
item = next(col.search_items({"user": "ada"}))
print(item.get_secret().decode())
new = col.create_item("grace at example", {"user": "grace"}, b"s3cret \xc3\xa9 longer than one block")
print(new.get_secret().decode())
item.set_secret(b"changed")
print(item.get_secret().decode())
"#,
            Some(&addr),
        )
        .unwrap();
        assert!(out.status.success(), "{out:?}");
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            "hunter2\ns3cret \u{e9} longer than one block\nchanged\n"
        );
        // What reached the host is the secrets themselves, not their encrypted form.
        let data = saved
            .lock()
            .unwrap()
            .clone()
            .expect("the changes were saved");
        let store = Store::parse(&data).unwrap();
        let secret = |user: &str| {
            let i = store
                .items
                .iter()
                .find(|i| i.attributes.get("user").map(String::as_str) == Some(user))
                .unwrap();
            base64::engine::general_purpose::STANDARD
                .decode(i.secret.as_deref().unwrap())
                .unwrap()
        };
        assert_eq!(secret("ada"), b"changed");
        assert_eq!(
            secret("grace"),
            "s3cret \u{e9} longer than one block".as_bytes()
        );
    }
}
