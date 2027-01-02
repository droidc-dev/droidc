//! "Which app opens this?", asked by the host.
//!
//! xdg-desktop-portal offers OpenURI, which is how a Flatpak opens a link or a file, only when some
//! backend has `org.freedesktop.impl.portal.AppChooser`. Like [`crate::access`], `droidc host-link`
//! serves it in an image with no desktop's backend (#407).
//!
//! Most links never get here: http, mailto and the like go to their default handler, which is Android
//! unless the person chose otherwise (see [`crate::open`]), and so does anything only one app opens.
//! The rest is one `choose-app` line with the apps that fit, by id and name, answered by one
//! `choose-app-result` with the `app` picked, or `cancelled`, or an `error` when the host won't ask. Then
//! the one picked last time, or the default, opens it.

use crate::asks::{one_line, Asks};
use crate::error::Result;
use crate::host::{self, Host};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use zbus::zvariant::{OwnedObjectPath, OwnedValue};

pub const INTERFACE: &str = "org.freedesktop.impl.portal.AppChooser";
const MAX_TEXT: usize = 300;

const RESPONSE_OK: u32 = 0;
const RESPONSE_CANCELLED: u32 = 1;
const RESPONSE_OTHER: u32 = 2;

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct App {
    /// The desktop file's name, without `.desktop`.
    pub id: String,
    pub name: String,
}

/// A question, as the host is asked to put it.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Request {
    pub id: String,
    /// The app that opens something, empty for one the frontend can't tell.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub app_id: String,
    pub apps: Vec<App>,
    /// The one picked last time, or the default.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last: Option<String>,
    /// The file's name, or the link.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub opens: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content_type: Option<String>,
}

/// The host's answer.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
pub struct Answer {
    pub id: String,
    #[serde(default)]
    pub app: Option<String>,
    #[serde(default)]
    pub cancelled: bool,
    #[serde(default)]
    pub error: Option<String>,
}

pub(crate) struct Portal {
    host: Arc<dyn Host>,
    asks: Arc<Asks<Answer>>,
    /// Where desktop files are, in the order they count.
    data_dirs: Vec<PathBuf>,
}

impl Portal {
    pub(crate) fn new(
        host: Arc<dyn Host>,
        asks: Arc<Asks<Answer>>,
        data_dirs: Vec<PathBuf>,
    ) -> Portal {
        Portal {
            host,
            asks,
            data_dirs,
        }
    }
}

/// What the app's desktop file says, if it has one.
fn desktop_file(data_dirs: &[PathBuf], id: &str) -> Option<String> {
    data_dirs
        .iter()
        .find_map(|d| std::fs::read_to_string(d.join(format!("applications/{id}.desktop"))).ok())
}

/// The app with its name from its desktop file, or its id.
fn app(data_dirs: &[PathBuf], id: String) -> App {
    let name = desktop_file(data_dirs, &id)
        .and_then(|t| {
            let groups = crate::xdg::parse_groups(&t);
            groups.get("Desktop Entry")?.get("Name").cloned()
        })
        .map(|n| one_line(&n, MAX_TEXT))
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| id.clone());
    App { id, name }
}

/// The apps to choose from. The default can be missing from the frontend's own list, which an image
/// without an up to date `mimeinfo.cache` leaves empty, so it is added while it is installed.
fn offered(data_dirs: &[PathBuf], mut choices: Vec<String>, last: Option<&str>) -> Vec<App> {
    if let Some(last) = last.filter(|l| !choices.iter().any(|c| c == l)) {
        if desktop_file(data_dirs, last).is_some() {
            choices.insert(0, last.to_string());
        }
    }
    choices.into_iter().map(|id| app(data_dirs, id)).collect()
}

/// The portal's response and the app to open it with.
fn outcome(answer: Result<Answer>, apps: &[App], last: Option<String>) -> (u32, Option<String>) {
    let offered = |id: &String| apps.iter().any(|a| &a.id == id);
    match answer {
        Err(_) => (RESPONSE_OTHER, None),
        Ok(a) if a.cancelled => (RESPONSE_CANCELLED, None),
        Ok(a) => {
            if let Some(e) = &a.error {
                eprintln!("portal: app chooser: the host says: {e}");
            }
            match a.app.or(last.filter(|_| a.error.is_some())) {
                Some(app) if offered(&app) => (RESPONSE_OK, Some(app)),
                _ => (RESPONSE_OTHER, None),
            }
        }
    }
}

#[zbus::interface(name = "org.freedesktop.impl.portal.AppChooser")]
impl Portal {
    async fn choose_application(
        &self,
        #[zbus(object_server)] server: &zbus::ObjectServer,
        handle: OwnedObjectPath,
        app_id: String,
        _parent_window: String,
        choices: Vec<String>,
        options: HashMap<String, OwnedValue>,
    ) -> (u32, HashMap<String, OwnedValue>) {
        let text = |key: &str| options.get(key).and_then(|v| <&str>::try_from(v).ok());
        let line = |key: &str| text(key).map(|t| one_line(t, MAX_TEXT));
        let last = text("last_choice").map(str::to_string);
        let apps = offered(&self.data_dirs, choices, last.as_deref());
        if apps.is_empty() {
            eprintln!("portal: app chooser: no app opens this");
            return (RESPONSE_OTHER, HashMap::new());
        }
        let id = self.asks.id();
        let request = Request {
            id: id.clone(),
            app_id: one_line(&app_id, MAX_TEXT),
            apps: apps.clone(),
            last: last.clone(),
            opens: line("filename").or_else(|| line("uri")),
            content_type: line("content_type"),
        };
        let send = || self.host.request(host::Request::ChooseApp(request));
        let answer = self.asks.ask(server, &handle, &id, send).await;
        let (response, app) = outcome(answer, &apps, last);
        let results = [
            ("choice", app.as_deref()),
            (
                "activation_token",
                text("activation_token").filter(|_| app.is_some()),
            ),
        ]
        .into_iter()
        .filter_map(|(k, v)| {
            Some((
                k.to_string(),
                zbus::zvariant::Str::from(v?.to_string()).into(),
            ))
        })
        .collect();
        (response, results)
    }

    /// The apps that fit changed while the question is up. The host goes on with the ones it has: an app
    /// that was removed since just doesn't open.
    fn update_choices(&self, _handle: OwnedObjectPath, _choices: Vec<String>) {}

    #[zbus(property, name = "version")]
    fn version(&self) -> u32 {
        2
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn apps() -> Vec<App> {
        ["a", "b"]
            .map(|id| App {
                id: id.into(),
                name: id.into(),
            })
            .to_vec()
    }

    #[test]
    fn only_an_app_that_was_offered_opens_it() {
        let answer = |json: &str, last: Option<&str>| {
            let a = serde_json::from_str(json).unwrap();
            outcome(Ok(a), &apps(), last.map(str::to_string))
        };
        let app = |id: &str| Some(id.to_string());
        assert_eq!(answer(r#"{"id":"1","app":"b"}"#, Some("a")), (0, app("b")));
        assert_eq!(answer(r#"{"id":"1","app":"c"}"#, Some("a")), (2, None));
        assert_eq!(
            answer(r#"{"id":"1","cancelled":true}"#, Some("a")),
            (1, None)
        );
        // A host that won't ask: what the person picked before, if it still fits.
        assert_eq!(
            answer(r#"{"id":"1","error":"no"}"#, Some("a")),
            (0, app("a"))
        );
        assert_eq!(answer(r#"{"id":"1","error":"no"}"#, Some("z")), (2, None));
        assert_eq!(answer(r#"{"id":"1","error":"no"}"#, None), (2, None));
        assert_eq!(answer(r#"{"id":"1"}"#, Some("a")), (2, None));
    }

    #[test]
    fn an_app_goes_by_its_desktop_files_name() {
        let tmp = tempfile::tempdir().unwrap();
        let (user, system) = (tmp.path().join("user"), tmp.path().join("system"));
        for (dir, name) in [(&user, "Mine"), (&system, "Theirs")] {
            std::fs::create_dir_all(dir.join("applications")).unwrap();
            std::fs::write(
                dir.join("applications/org.example.App.desktop"),
                format!("[Desktop Entry]\nType=Application\nName={name}\nExec=x\n"),
            )
            .unwrap();
        }
        let dirs = [user, system];
        let names = |choices: &[&str], last: Option<&str>| -> Vec<String> {
            let choices = choices.iter().map(ToString::to_string).collect();
            let apps = offered(&dirs, choices, last);
            apps.into_iter().map(|a| a.name).collect()
        };
        assert_eq!(
            names(&["org.example.App", "org.example.Gone"], None),
            ["Mine", "org.example.Gone"]
        );
        // The default is one of them, unless it is gone.
        assert_eq!(names(&[], Some("org.example.App")), ["Mine"]);
        assert_eq!(
            names(&["org.example.App"], Some("org.example.App")),
            ["Mine"]
        );
        assert!(names(&[], Some("org.example.Gone")).is_empty());
    }
}
