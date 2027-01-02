//! The backend as a whole: every interface its host stands behind, on one bus name.

use crate::access;
use crate::app_chooser;
use crate::asks::Asks;
use crate::dbus_properties::cover;
use crate::error::{Error, Result};
use crate::file_chooser::{self, Chooser};
use crate::host::{Answer, Feature, Host};
use crate::registration::Registration;
use crate::settings::{self, Appearance};
use crate::{print, screencast, wallpaper, xdg};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

pub const BUS_NAME: &str = "org.freedesktop.impl.portal.desktop.droidc";
pub const OBJECT_PATH: &str = "/org/freedesktop/portal/desktop";

/// The portal backend for one host.
pub struct Backend {
    host: Arc<dyn Host>,
    features: Vec<Feature>,
    files: PathBuf,
    chooser: Arc<Chooser>,
    access: Arc<Asks<access::Answer>>,
    choose_app: Arc<Asks<app_chooser::Answer>>,
    appearance: Arc<Mutex<Appearance>>,
    /// The connection it is served on, for its signals.
    served: OnceLock<zbus::blocking::Connection>,
}

impl Backend {
    /// A backend that exchanges files with `host` in the directory `files`, which both reach. What earlier
    /// runs left there goes after a week.
    pub fn new(host: Arc<dyn Host>, files: PathBuf) -> Backend {
        let chooser = Chooser::new(Arc::clone(&host), files.clone());
        chooser.prune();
        Backend {
            features: host.features(),
            host,
            files,
            chooser,
            access: Asks::new(),
            choose_app: Asks::new(),
            appearance: Arc::default(),
            served: OnceLock::new(),
        }
    }

    /// Serves it on the session bus, once, for as long as the backend is kept.
    pub fn serve(&self) -> Result<()> {
        let builder = zbus::blocking::connection::Builder::session()
            .map_err(|e| Error::internal(format!("session bus: {e}")))?;
        self.serve_on(builder)
    }

    /// [`Self::serve`] on the bus that `builder` is for.
    pub fn serve_on(&self, mut builder: zbus::blocking::connection::Builder<'_>) -> Result<()> {
        let ctx = |e: zbus::Error| Error::internal(format!("session bus: {e}"));
        let host = || Arc::clone(&self.host);
        for feature in &self.features {
            builder = match feature {
                Feature::FileChooser => {
                    let portal = file_chooser::Portal::new(Arc::clone(&self.chooser));
                    builder.serve_at(OBJECT_PATH, portal)
                }
                Feature::Wallpaper => {
                    let portal = wallpaper::Portal::new(host(), self.files.clone());
                    builder.serve_at(OBJECT_PATH, portal)
                }
                Feature::Print => {
                    let portal = print::Portal::new(host(), self.files.clone());
                    builder.serve_at(OBJECT_PATH, portal)
                }
                Feature::ScreenCast => {
                    builder.serve_at(OBJECT_PATH, screencast::Portal::new(host()))
                }
                Feature::Settings => {
                    let portal = settings::Portal::new(Arc::clone(&self.appearance));
                    builder.serve_at(OBJECT_PATH, portal)
                }
                Feature::Access => {
                    let portal = access::Portal::new(host(), Arc::clone(&self.access));
                    builder.serve_at(OBJECT_PATH, portal)
                }
                Feature::AppChooser => {
                    let asks = Arc::clone(&self.choose_app);
                    let portal = app_chooser::Portal::new(host(), asks, xdg::data_dirs());
                    builder.serve_at(OBJECT_PATH, portal)
                }
            }
            .map_err(ctx)?;
        }
        let conn = builder.build().map_err(ctx)?;
        // All of them: one left out would answer no one who reads its properties.
        let server = conn.clone();
        let server = server.object_server();
        for feature in &self.features {
            match feature {
                Feature::FileChooser => cover::<file_chooser::Portal, _>(&server, OBJECT_PATH),
                Feature::Wallpaper => cover::<wallpaper::Portal, _>(&server, OBJECT_PATH),
                Feature::Print => cover::<print::Portal, _>(&server, OBJECT_PATH),
                Feature::ScreenCast => cover::<screencast::Portal, _>(&server, OBJECT_PATH),
                Feature::Settings => cover::<settings::Portal, _>(&server, OBJECT_PATH),
                Feature::Access => cover::<access::Portal, _>(&server, OBJECT_PATH),
                Feature::AppChooser => cover::<app_chooser::Portal, _>(&server, OBJECT_PATH),
            }
            .map_err(ctx)?;
        }
        conn.request_name(BUS_NAME).map_err(ctx)?;
        self.served
            .set(conn)
            .map_err(|_| Error::internal("the backend is served already"))
    }

    /// What tells xdg-desktop-portal about this backend, beside those whose `.portal` files are in
    /// `portal_dirs` (see [`crate::registration::portal_dirs`]).
    #[must_use]
    pub fn registration(&self, portal_dirs: &[PathBuf]) -> Registration {
        Registration::new(&self.features, portal_dirs)
    }

    /// Hands the host's answer to the app that waits on it. False when none does.
    pub fn answer(&self, answer: Answer) -> bool {
        match answer {
            Answer::ChooseFiles(a) => self.chooser.answer(a),
            Answer::Access(a) => self.access.answer(&a.id.clone(), a),
            Answer::ChooseApp(a) => self.choose_app.answer(&a.id.clone(), a),
        }
    }

    /// How the host looks now. Apps that follow it hear of what changed.
    pub fn set_appearance(&self, appearance: Appearance) {
        let changed = {
            let mut now = self
                .appearance
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let before = std::mem::replace(&mut *now, appearance);
            appearance.changed_since(&before)
        };
        let served = self.served.get();
        let Some(conn) = served.filter(|_| self.features.contains(&Feature::Settings)) else {
            return;
        };
        for (namespace, key, value) in changed {
            let interface = settings::INTERFACE;
            let body = (namespace, key, value);
            let to = None::<zbus::names::BusName<'_>>;
            if let Err(e) = conn.emit_signal(to, OBJECT_PATH, interface, "SettingChanged", &body) {
                eprintln!("portal: warn: settings: {e}");
            }
        }
    }

    /// For [`crate::documents::Store`]: a picked file moved into it, and a save goes on being watched.
    pub fn on_move(&self) -> crate::documents::OnMove {
        let chooser = Arc::clone(&self.chooser);
        Box::new(move |old: &Path, new: &Path| chooser.moved(old, new))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fake::Fake;
    use crate::host::Request;
    use crate::test_support::BusGuard;
    use std::collections::HashMap;
    use zbus::blocking::{connection, Connection};
    use zbus::zvariant::{ObjectPath, OwnedValue, Value};

    type Reply = (u32, HashMap<String, OwnedValue>);

    fn connect(bus: &BusGuard) -> Connection {
        let builder = connection::Builder::address(bus.address.as_str());
        builder.unwrap().build().unwrap()
    }

    /// The portal frontend's side of a call, while the host answers in the test.
    fn call<B>(
        app: &Connection,
        feature: Feature,
        method: &'static str,
        body: B,
    ) -> std::thread::JoinHandle<zbus::Result<Reply>>
    where
        B: serde::Serialize + zbus::zvariant::DynamicType + Send + 'static,
    {
        let app = app.clone();
        std::thread::spawn(move || {
            let interface = Some(feature.interface());
            app.call_method(Some(BUS_NAME), OBJECT_PATH, interface, method, &body)?
                .body()
                .deserialize()
        })
    }

    fn handle(path: &'static str) -> ObjectPath<'static> {
        ObjectPath::from_static_str(path).unwrap()
    }

    #[test]
    fn a_hosts_answers_reach_the_apps_that_wait() {
        let Some(bus) = BusGuard::session() else {
            eprintln!("skipped: no dbus-daemon");
            return;
        };
        let tmp = tempfile::tempdir().unwrap();
        let host = Fake::new();
        let backend = Backend::new(host.clone(), tmp.path().to_path_buf());
        let builder = connection::Builder::address(bus.address.as_str()).unwrap();
        backend.serve_on(builder).unwrap();
        let app = connect(&bus);
        let none = HashMap::<&str, Value<'_>>::new;

        let open = call(
            &app,
            Feature::FileChooser,
            "OpenFile",
            (handle("/r/1"), "org.example.App", "", "Open", none()),
        );
        let Request::ChooseFiles(asked) = host.request(0) else {
            panic!("{:?}", host.requests());
        };
        let may = call(
            &app,
            Feature::Access,
            "AccessDialog",
            (
                handle("/r/2"),
                "org.example.App",
                "",
                "Use the camera?",
                "",
                "",
                none(),
            ),
        );
        let Request::Access(question) = host.request(1) else {
            panic!("{:?}", host.requests());
        };

        // Answered the other way round: each goes to its own app.
        let yes = access::Answer {
            id: question.id.clone(),
            allowed: Some(true),
            ..access::Answer::default()
        };
        assert!(backend.answer(Answer::Access(yes.clone())));
        assert_eq!(may.join().unwrap().unwrap().0, 0);
        assert!(!backend.answer(Answer::Access(yes)), "answered once");
        let picked = Path::new(&asked.dir).join("a.txt");
        std::fs::write(&picked, "a").unwrap();
        assert!(backend.answer(Answer::ChooseFiles(file_chooser::Answer {
            id: asked.id,
            files: vec![picked.to_str().unwrap().into()],
            ..file_chooser::Answer::default()
        })));
        let (response, results) = open.join().unwrap().unwrap();
        assert_eq!(response, 0);
        let uris = Vec::<String>::try_from(results["uris"].try_clone().unwrap()).unwrap();
        assert_eq!(uris, [file_chooser::file_uri(&picked)]);
    }

    #[test]
    fn apps_follow_how_the_host_looks() {
        let Some(bus) = BusGuard::session() else {
            eprintln!("skipped: no dbus-daemon");
            return;
        };
        let tmp = tempfile::tempdir().unwrap();
        let backend = Backend::new(Fake::new(), tmp.path().to_path_buf());
        let dark = Appearance {
            dark: Some(true),
            ..Appearance::default()
        };
        // Said before it is served, and nobody to hear of it.
        backend.set_appearance(dark);
        let builder = connection::Builder::address(bus.address.as_str()).unwrap();
        backend.serve_on(builder).unwrap();

        let app = connect(&bus);
        let proxy =
            zbus::blocking::Proxy::new(&app, BUS_NAME, OBJECT_PATH, settings::INTERFACE).unwrap();
        let scheme = || -> zbus::Result<OwnedValue> {
            proxy.call("Read", &("org.freedesktop.appearance", "color-scheme"))
        };
        assert_eq!(u32::try_from(scheme().unwrap()).unwrap(), 1);
        let missing: zbus::Result<OwnedValue> =
            proxy.call("Read", &("org.freedesktop.appearance", "contrast"));
        assert!(missing.is_err());
        let all: HashMap<String, HashMap<String, OwnedValue>> = proxy
            .call("ReadAll", &(vec!["org.freedesktop.*"],))
            .unwrap();
        assert_eq!(all["org.freedesktop.appearance"].len(), 1);

        let mut changes = proxy.receive_signal("SettingChanged").unwrap();
        backend.set_appearance(dark);
        backend.set_appearance(Appearance {
            dark: Some(false),
            ..dark
        });
        let change = changes.next().unwrap();
        let (namespace, key, value): (String, String, OwnedValue) =
            change.body().deserialize().unwrap();
        assert_eq!(namespace, "org.freedesktop.appearance");
        assert_eq!(key, "color-scheme");
        assert_eq!(u32::try_from(value).unwrap(), 0);
        assert_eq!(u32::try_from(scheme().unwrap()).unwrap(), 0);
    }

    #[test]
    fn the_frontend_reads_what_each_portal_can_do() {
        let Some(bus) = BusGuard::session() else {
            eprintln!("skipped: no dbus-daemon");
            return;
        };
        let tmp = tempfile::tempdir().unwrap();
        let backend = Backend::new(Fake::new(), tmp.path().to_path_buf());
        let builder = connection::Builder::address(bus.address.as_str()).unwrap();
        backend.serve_on(builder).unwrap();
        let app = connect(&bus);
        for feature in Feature::ALL {
            let properties = Some("org.freedesktop.DBus.Properties");
            let interface = feature.interface();
            let all: HashMap<String, OwnedValue> = app
                .call_method(
                    Some(BUS_NAME),
                    OBJECT_PATH,
                    properties,
                    "GetAll",
                    &interface,
                )
                .unwrap_or_else(|e| panic!("{interface}: {e}"))
                .body()
                .deserialize()
                .unwrap();
            if feature == Feature::ScreenCast {
                assert!(u32::try_from(&all["AvailableSourceTypes"]).unwrap() != 0);
            }
        }
    }

    #[test]
    fn only_what_the_host_can_do_is_served() {
        let Some(bus) = BusGuard::session() else {
            eprintln!("skipped: no dbus-daemon");
            return;
        };
        let tmp = tempfile::tempdir().unwrap();
        let host = Fake::with(&[Feature::Print]);
        let backend = Backend::new(host, tmp.path().to_path_buf());
        let builder = connection::Builder::address(bus.address.as_str()).unwrap();
        backend.serve_on(builder).unwrap();
        let xml: String = connect(&bus)
            .call_method(
                Some(BUS_NAME),
                OBJECT_PATH,
                Some("org.freedesktop.DBus.Introspectable"),
                "Introspect",
                &(),
            )
            .unwrap()
            .body()
            .deserialize()
            .unwrap();
        for feature in Feature::ALL {
            let served = xml.contains(&format!("\"{}\"", feature.interface()));
            assert_eq!(served, feature == Feature::Print, "{feature:?}");
        }
        assert_eq!(
            backend.registration(&[]),
            Registration::new(&[Feature::Print], &[])
        );
    }
}
