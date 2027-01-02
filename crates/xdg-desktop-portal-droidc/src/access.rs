//! The portals' "may this app ...?" question, asked by the host.
//!
//! xdg-desktop-portal offers the camera, the location and the wallpaper only when some backend has
//! `org.freedesktop.impl.portal.Access`, and asks through it the first time an app wants one. A desktop's
//! own backend draws that question in the guest and keeps doing so. In an image with none, as one made
//! for a single app will usually be, `droidc host-link` serves it beside the FileChooser
//! (see [`crate::file_chooser`]), so the question is Android's (#407).
//!
//! Each is one `access` line to the host. The interface has no field that says what is asked, only the
//! name of the dialog's icon, which [`What`] reads; the texts go along as the frontend wrote them. The
//! host answers with one `access-result`: `allowed` true or false, or `cancelled` or an `error` when
//! nobody decided. The frontend keeps a yes or a no for good and asks no more, so a question that was
//! only dismissed, or a no that the host keeps itself, comes back as a D-Bus error, which it doesn't
//! keep.

use crate::asks::{one_line, Asks};
use crate::error::Result;
use crate::host::{self, Host};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::Arc;
use zbus::zvariant::{OwnedObjectPath, OwnedValue};

pub const INTERFACE: &str = "org.freedesktop.impl.portal.Access";
const MAX_TITLE: usize = 200;
const MAX_TEXT: usize = 500;
const MAX_LABEL: usize = 40;

const RESPONSE_ALLOWED: u32 = 0;
const RESPONSE_DENIED: u32 = 1;

/// What an app asks for, as far as the question says.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum What {
    Camera,
    Location,
    Wallpaper,
    /// Only the texts say.
    Other,
}

impl What {
    /// By the icon xdg-desktop-portal gives the dialog (`camera.c`, `location.c`, `wallpaper.c`).
    pub fn from_icon(icon: &str) -> What {
        match icon {
            "camera-web-symbolic" => What::Camera,
            "find-location-symbolic" => What::Location,
            "preferences-desktop-wallpaper-symbolic" => What::Wallpaper,
            _ => What::Other,
        }
    }
}

/// A question, as the host is asked to put it.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Request {
    pub id: String,
    pub what: What,
    /// The app's id, empty for one the frontend can't tell. A hint: outside a sandbox an app can claim
    /// any.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub app_id: String,
    pub title: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub subtitle: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub body: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub grant_label: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deny_label: Option<String>,
}

/// The host's answer. Without `allowed` nobody decided.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
pub struct Answer {
    pub id: String,
    #[serde(default)]
    pub allowed: Option<bool>,
    #[serde(default)]
    pub cancelled: bool,
    #[serde(default)]
    pub error: Option<String>,
}

pub(crate) struct Portal {
    host: Arc<dyn Host>,
    asks: Arc<Asks<Answer>>,
}

impl Portal {
    pub(crate) fn new(host: Arc<dyn Host>, asks: Arc<Asks<Answer>>) -> Portal {
        Portal { host, asks }
    }
}

fn failed(why: impl std::fmt::Display) -> zbus::fdo::Error {
    zbus::fdo::Error::Failed(why.to_string())
}

type Reply = (u32, HashMap<String, OwnedValue>);

/// What the frontend is told: a yes or a no, which it keeps, or an error, which it doesn't.
fn reply(answer: Result<Answer>) -> zbus::fdo::Result<Reply> {
    let a = answer.map_err(failed)?;
    if let Some(e) = a.error {
        eprintln!("portal: access: the host says: {e}");
        return Err(failed(e));
    }
    match a.allowed {
        _ if a.cancelled => Err(failed("nobody answered")),
        None => Err(failed("nobody answered")),
        Some(true) => Ok((RESPONSE_ALLOWED, HashMap::new())),
        Some(false) => Ok((RESPONSE_DENIED, HashMap::new())),
    }
}

#[zbus::interface(name = "org.freedesktop.impl.portal.Access")]
impl Portal {
    #[allow(clippy::too_many_arguments)] // the portal's own
    async fn access_dialog(
        &self,
        #[zbus(object_server)] server: &zbus::ObjectServer,
        handle: OwnedObjectPath,
        app_id: String,
        _parent_window: String,
        title: String,
        subtitle: String,
        body: String,
        options: HashMap<String, OwnedValue>,
    ) -> zbus::fdo::Result<Reply> {
        let text = |key: &str| options.get(key).and_then(|v| <&str>::try_from(v).ok());
        let label = |key: &str| {
            text(key)
                .map(|l| one_line(l, MAX_LABEL))
                .filter(|l| !l.is_empty())
        };
        let id = self.asks.id();
        let request = Request {
            id: id.clone(),
            what: What::from_icon(text("icon").unwrap_or_default()),
            app_id: one_line(&app_id, MAX_TITLE),
            title: one_line(&title, MAX_TITLE),
            subtitle: one_line(&subtitle, MAX_TEXT),
            body: one_line(&body, MAX_TEXT),
            grant_label: label("grant_label"),
            deny_label: label("deny_label"),
        };
        let send = || self.host.request(host::Request::Access(request));
        reply(self.asks.ask(server, &handle, &id, send).await)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_icon_says_what_is_asked() {
        assert_eq!(What::from_icon("camera-web-symbolic"), What::Camera);
        assert_eq!(What::from_icon("find-location-symbolic"), What::Location);
        assert_eq!(
            What::from_icon("preferences-desktop-wallpaper-symbolic"),
            What::Wallpaper
        );
        assert_eq!(What::from_icon(""), What::Other);
    }

    #[test]
    fn only_a_decision_is_one() {
        let answer = |json: &str| reply(Ok(serde_json::from_str(json).unwrap())).map(|(r, _)| r);
        assert_eq!(answer(r#"{"id":"1","allowed":true}"#).unwrap(), 0);
        assert_eq!(answer(r#"{"id":"1","allowed":false}"#).unwrap(), 1);
        for nobody in [
            r#"{"id":"1","cancelled":true}"#,
            r#"{"id":"1","allowed":true,"cancelled":true}"#,
            r#"{"id":"1","allowed":true,"error":"no camera"}"#,
            r#"{"id":"1"}"#,
        ] {
            assert!(answer(nobody).is_err(), "{nobody}");
        }
        assert!(reply(Err(crate::error::Error::internal("closed"))).is_err());
    }
}
