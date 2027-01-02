//! The Settings portal: how Android looks, for apps that follow it.
//!
//! GTK, Qt, Electron and others read dark mode, the accent colour and more from
//! `org.freedesktop.portal.Settings`, and follow its `SettingChanged`. Where no desktop's backend serves
//! it, this does with what the host last said ([`crate::Backend::set_appearance`]). A setting the host
//! hasn't given isn't there, so the app keeps its own default.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};
use zbus::zvariant::{OwnedValue, Value};

pub const INTERFACE: &str = "org.freedesktop.impl.portal.Settings";

/// What every toolkit reads.
const APPEARANCE: &str = "org.freedesktop.appearance";
/// What only GTK reads, by the names of GNOME's settings.
const GNOME: &str = "org.gnome.desktop.interface";

/// How the host looks. Each is `None` until it is known.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Appearance {
    pub dark: Option<bool>,
    /// The accent colour, as red, green and blue.
    pub accent: Option<[u8; 3]>,
    pub high_contrast: Option<bool>,
    /// Animations are on.
    pub animations: Option<bool>,
    /// 1.0 is the usual text size.
    pub text_scale: Option<f64>,
}

type Setting = (&'static str, &'static str, Value<'static>);

impl Appearance {
    /// The settings that are known: namespace, key and value.
    fn settings(&self) -> Vec<Setting> {
        let rgb = |c: [u8; 3]| {
            let [r, g, b] = c.map(|v| f64::from(v) / 255.0);
            Value::from((r, g, b))
        };
        [
            // No preference rather than "light": an app that is dark by itself stays so, as on GNOME.
            self.dark
                .map(|on| (APPEARANCE, "color-scheme", u32::from(on).into())),
            self.accent.map(|c| (APPEARANCE, "accent-color", rgb(c))),
            self.high_contrast
                .map(|on| (APPEARANCE, "contrast", u32::from(on).into())),
            self.animations
                .map(|on| (APPEARANCE, "reduced-motion", u32::from(!on).into())),
            self.animations
                .map(|on| (GNOME, "enable-animations", on.into())),
            self.text_scale
                .filter(|s| s.is_finite())
                .map(|s| (GNOME, "text-scaling-factor", s.clamp(0.5, 3.0).into())),
        ]
        .into_iter()
        .flatten()
        .collect()
    }

    /// The settings that are new or other than in `before`.
    pub(crate) fn changed_since(&self, before: &Appearance) -> Vec<Setting> {
        let before = before.settings();
        let mut now = self.settings();
        now.retain(|s| !before.contains(s));
        now
    }
}

/// Whether `namespace` is one of those asked for: all without any, and `org.example.*` is a prefix.
fn wanted(namespaces: &[String], namespace: &str) -> bool {
    namespaces.is_empty()
        || namespaces.iter().any(|n| match n.strip_suffix('*') {
            Some(prefix) => namespace.starts_with(prefix),
            None => n.is_empty() || n == namespace,
        })
}

pub(crate) struct Portal {
    appearance: Arc<Mutex<Appearance>>,
}

impl Portal {
    pub(crate) fn new(appearance: Arc<Mutex<Appearance>>) -> Portal {
        Portal { appearance }
    }

    fn settings(&self) -> Vec<Setting> {
        let appearance = self.appearance.lock();
        appearance
            .unwrap_or_else(PoisonError::into_inner)
            .settings()
    }
}

fn owned(value: Value<'_>) -> zbus::fdo::Result<OwnedValue> {
    OwnedValue::try_from(value).map_err(|e| zbus::fdo::Error::Failed(e.to_string()))
}

#[zbus::interface(name = "org.freedesktop.impl.portal.Settings")]
impl Portal {
    fn read_all(
        &self,
        namespaces: Vec<String>,
    ) -> zbus::fdo::Result<HashMap<String, HashMap<String, OwnedValue>>> {
        let mut all: HashMap<String, HashMap<String, OwnedValue>> = HashMap::new();
        for (namespace, key, value) in self.settings() {
            if wanted(&namespaces, namespace) {
                let keys = all.entry(namespace.to_string()).or_default();
                keys.insert(key.to_string(), owned(value)?);
            }
        }
        Ok(all)
    }

    fn read(&self, namespace: String, key: String) -> zbus::fdo::Result<OwnedValue> {
        let mut settings = self.settings().into_iter();
        match settings.find(|(n, k, _)| *n == namespace && *k == key) {
            Some((_, _, value)) => owned(value),
            None => Err(zbus::fdo::Error::Failed("no such setting".into())),
        }
    }

    #[zbus(signal)]
    pub(crate) async fn setting_changed(
        emitter: &zbus::object_server::SignalEmitter<'_>,
        namespace: &str,
        key: &str,
        value: Value<'_>,
    ) -> zbus::Result<()>;

    #[zbus(property, name = "version")]
    fn version(&self) -> u32 {
        1
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_what_is_known_is_a_setting() {
        assert!(Appearance::default().settings().is_empty());
        let a = Appearance {
            dark: Some(true),
            accent: Some([255, 0, 51]),
            high_contrast: Some(false),
            animations: Some(false),
            text_scale: Some(1.3),
        };
        assert_eq!(
            a.settings(),
            [
                (APPEARANCE, "color-scheme", Value::from(1_u32)),
                (APPEARANCE, "accent-color", Value::from((1.0, 0.0, 0.2))),
                (APPEARANCE, "contrast", Value::from(0_u32)),
                (APPEARANCE, "reduced-motion", Value::from(1_u32)),
                (GNOME, "enable-animations", Value::from(false)),
                (GNOME, "text-scaling-factor", Value::from(1.3)),
            ]
        );
        let odd = Appearance {
            text_scale: Some(f64::NAN),
            ..Appearance::default()
        };
        assert!(odd.settings().is_empty());
    }

    #[test]
    fn a_change_is_only_what_changed() {
        let light = Appearance {
            dark: Some(false),
            high_contrast: Some(false),
            ..Appearance::default()
        };
        let dark = Appearance {
            dark: Some(true),
            ..light
        };
        assert_eq!(
            dark.changed_since(&light),
            [(APPEARANCE, "color-scheme", Value::from(1_u32))]
        );
        assert!(dark.changed_since(&dark).is_empty());
        assert_eq!(light.changed_since(&Appearance::default()).len(), 2);
    }

    #[test]
    fn namespaces_match_whole_or_by_prefix() {
        let ask = |ns: &[&str]| {
            let ns: Vec<String> = ns.iter().map(ToString::to_string).collect();
            [APPEARANCE, GNOME].map(|n| wanted(&ns, n))
        };
        assert_eq!(ask(&[]), [true, true]);
        assert_eq!(ask(&[""]), [true, true]);
        assert_eq!(ask(&["org.freedesktop.appearance"]), [true, false]);
        assert_eq!(ask(&["org.gnome.*", "x"]), [false, true]);
        assert_eq!(ask(&["org.freedesktop"]), [false, false]);
    }
}
