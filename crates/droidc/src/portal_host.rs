//! Selkie as the host of the portals' backend (`crates/xdg-desktop-portal-droidc`): its requests are
//! lines of `droidc host-link`, and so are the answers.

use crate::awake::{Held, Source};
use crate::host_link::{GuestMsg, SendLine};
use crate::notifications;
use std::path::PathBuf;
use std::sync::Arc;
use xdg_desktop_portal_droidc::{Error, Feature, Host, Request, Result};

/// Where picked files land in the guest: the container's own `/run`, which the host binds.
pub const FILES_DIR: &str = "/run/droidc-files";
/// Overrides [`FILES_DIR`] (tests).
pub const FILES_DIR_ENV: &str = "DROIDC_FILES_DIR";
/// The questions this host puts to the person and answers, comma separated: `access` ("may this app
/// ...?") and `choose-app` ("which app opens this?"). The host sets it. Unset, the backend leaves those
/// out, as an app would wait for good on a host that doesn't know them.
pub const ANSWERS_ENV: &str = "DROIDC_HOST_ANSWERS";

/// The directory this guest's picks land in.
pub fn files_dir() -> PathBuf {
    std::env::var_os(FILES_DIR_ENV)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| FILES_DIR.into())
}

/// The app at the other end of a link.
pub struct LinkHost {
    send: SendLine,
    features: Vec<Feature>,
    awake: Arc<Held>,
}

impl LinkHost {
    /// `answers` is the host's list (see [`ANSWERS_ENV`]), and `awake` what else keeps the screen on.
    pub fn new(send: SendLine, answers: &str, awake: Arc<Held>) -> LinkHost {
        let answered = |kind: &str| answers.split(',').any(|a| a.trim() == kind);
        let features = Feature::ALL
            .into_iter()
            .filter(|f| match f {
                Feature::Access => answered("access"),
                Feature::AppChooser => answered("choose-app"),
                // Every host there is has these.
                Feature::FileChooser
                | Feature::Wallpaper
                | Feature::Print
                | Feature::Notification
                | Feature::ScreenCast
                | Feature::Settings
                | Feature::Inhibit => true,
            })
            .collect();
        LinkHost {
            send,
            features,
            awake,
        }
    }
}

impl From<Request> for GuestMsg {
    fn from(r: Request) -> GuestMsg {
        match r {
            Request::ChooseFiles(r) => GuestMsg::FileChooser(r),
            Request::FileSaved { id, path } => GuestMsg::FileSaved { id, path },
            Request::SetWallpaper { name, on } => GuestMsg::SetWallpaper { name, on },
            Request::Print { name, title } => GuestMsg::Print { name, title },
            Request::Notify(n) => GuestMsg::Notify(Box::new(notifications::from_portal(&n))),
            Request::Withdraw { app_id, id } => GuestMsg::CloseNotification {
                key: notifications::portal_key(&app_id, &id),
            },
            Request::ShareScreen { on } => GuestMsg::ScreenShare { on },
            Request::KeepAwake { on } => GuestMsg::KeepAwake { on },
            Request::Access(r) => GuestMsg::Access(r),
            Request::ChooseApp(r) => GuestMsg::ChooseApp(r),
        }
    }
}

impl Host for LinkHost {
    fn features(&self) -> Vec<Feature> {
        self.features.clone()
    }

    fn request(&self, request: Request) -> Result<()> {
        let sent = match request {
            Request::KeepAwake { on } => self.awake.set(Source::Portal, on, |on| {
                (self.send)(&GuestMsg::KeepAwake { on })
            }),
            request => (self.send)(&request.into()),
        };
        sent.map_err(|e| Error::internal(e.to_string()))
    }

    /// The node of `droidc camera-in --screen`, which the host runs, looked up with `pw-dump`.
    fn screen_node(&self) -> Option<u32> {
        crate::audio::node_id(&crate::audio::dump().ok()?, crate::camera_in::SCREEN_NODE)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use xdg_desktop_portal_droidc::file_chooser;

    #[test]
    fn the_host_says_which_questions_it_answers() {
        let features =
            |answers: &str| LinkHost::new(Arc::new(|_| Ok(())), answers, Arc::default()).features();
        assert_eq!(features(""), Feature::ALL[..7]);
        assert_eq!(features("access, choose-app"), Feature::ALL);
        assert_eq!(
            features("choose-app,other").last(),
            Some(&Feature::AppChooser)
        );
        assert_eq!(features("access-control"), Feature::ALL[..7]);
    }

    #[test]
    fn requests_on_the_wire() {
        let line = |r: Request| serde_json::to_string(&GuestMsg::from(r)).unwrap();
        let save = file_chooser::Request {
            id: "5-1".into(),
            mode: file_chooser::Mode::Save,
            title: "Save As".into(),
            multiple: false,
            filters: vec![],
            current_name: Some("a.txt".into()),
            dir: "/run/droidc-files/5-1".into(),
        };
        assert_eq!(
            line(Request::ChooseFiles(save)),
            r#"{"kind":"file-chooser","id":"5-1","mode":"save","title":"Save As","multiple":false,"current_name":"a.txt","dir":"/run/droidc-files/5-1"}"#
        );
        assert_eq!(
            line(Request::SetWallpaper {
                name: "image".into(),
                on: "both"
            }),
            r#"{"kind":"set-wallpaper","name":"image","on":"both"}"#
        );
        assert_eq!(
            line(Request::Print {
                name: "1.pdf".into(),
                title: "Letter".into()
            }),
            r#"{"kind":"print","name":"1.pdf","title":"Letter"}"#
        );
        assert_eq!(
            line(Request::ShareScreen { on: true }),
            r#"{"kind":"screen-share","on":true}"#
        );
        assert_eq!(
            line(Request::FileSaved {
                id: "5-1".into(),
                path: "/a".into()
            }),
            r#"{"kind":"file-saved","id":"5-1","path":"/a"}"#
        );
    }
}
