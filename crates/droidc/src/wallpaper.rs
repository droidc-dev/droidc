//! "Set as wallpaper" from the guest's desktop, handed to the host.
//!
//! `droidc host-link` serves `org.freedesktop.impl.portal.Wallpaper` beside the FileChooser, on the
//! same name and object (see [`crate::file_chooser`]). `SetWallpaperURI` takes a `file://` URI: the
//! image is copied into [`DIR`] under the picks directory, where the host reads it through its side of
//! the container's `/run`, and one `set-wallpaper` line names it. The host decides whether the
//! container may change the wallpaper; droidc answers the app as soon as the line is sent.

use crate::error::{Error, Result};
use crate::host_link::{GuestMsg, SendLine};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use zbus::zvariant::{OwnedObjectPath, OwnedValue};

pub const INTERFACE: &str = "org.freedesktop.impl.portal.Wallpaper";
/// The directory under the picks directory that holds the one image being set.
pub const DIR: &str = "wallpaper";
/// The name the image is copied to.
pub const FILE: &str = "image";
/// Largest image handed over.
pub const MAX_BYTES: u64 = 32 << 20;

const RESPONSE_OK: u32 = 0;
const RESPONSE_OTHER: u32 = 2;

/// The path of a `file://` URI with nothing but a path: no host, query or fragment.
pub fn file_path(uri: &str) -> Option<PathBuf> {
    let rest = uri.strip_prefix("file://")?;
    if !rest.starts_with('/') || rest.contains(['?', '#']) {
        return None;
    }
    let mut out = Vec::with_capacity(rest.len());
    let b = rest.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' {
            let hex = std::str::from_utf8(b.get(i + 1..i + 3)?).ok()?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    if out.contains(&0) {
        return None;
    }
    use std::os::unix::ffi::OsStringExt;
    Some(PathBuf::from(std::ffi::OsString::from_vec(out)))
}

/// Which wallpaper the portal's `set-on` option means; anything else is the home screen's.
pub fn set_on(option: Option<&str>) -> &'static str {
    match option {
        Some("lockscreen") => "lockscreen",
        Some("both") => "both",
        _ => "background",
    }
}

/// Copies the image at `source` to `dir/wallpaper/image`, replacing the last one.
pub fn stage(source: &Path, dir: &Path) -> Result<PathBuf> {
    let err = |what: &str, e: std::io::Error| Error::storage(format!("{what}: {e}"));
    let meta = std::fs::metadata(source).map_err(|e| err("wallpaper image", e))?;
    if !meta.is_file() {
        return Err(Error::invalid("the wallpaper isn't a file"));
    }
    if meta.len() == 0 || meta.len() > MAX_BYTES {
        return Err(Error::invalid(format!(
            "the wallpaper image is {} bytes; up to {MAX_BYTES} are handed to Android",
            meta.len()
        )));
    }
    let dir = dir.join(DIR);
    std::fs::create_dir_all(&dir).map_err(|e| err("wallpaper directory", e))?;
    let tmp = dir.join(format!(".{FILE}.new"));
    let to = dir.join(FILE);
    std::fs::copy(source, &tmp).map_err(|e| err("copying the wallpaper", e))?;
    std::fs::rename(&tmp, &to).map_err(|e| err("placing the wallpaper", e))?;
    Ok(to)
}

pub struct Portal {
    pub send: SendLine,
    /// The picks directory (see [`crate::file_chooser::files_dir`]).
    pub dir: PathBuf,
}

impl Portal {
    fn set(&self, uri: &str, on: &'static str) -> Result<()> {
        let path = file_path(uri)
            .ok_or_else(|| Error::invalid("only a file:// image can be set as the wallpaper"))?;
        stage(&path, &self.dir)?;
        (self.send)(&GuestMsg::SetWallpaper {
            name: FILE.into(),
            on,
        })
    }
}

#[zbus::interface(name = "org.freedesktop.impl.portal.Wallpaper")]
impl Portal {
    #[zbus(name = "SetWallpaperURI")]
    fn set_wallpaper_uri(
        &self,
        _handle: OwnedObjectPath,
        _app_id: String,
        _parent_window: String,
        uri: String,
        options: HashMap<String, OwnedValue>,
    ) -> u32 {
        let on = options.get("set-on").and_then(|v| <&str>::try_from(v).ok());
        match self.set(&uri, set_on(on)) {
            Ok(()) => RESPONSE_OK,
            Err(e) => {
                eprintln!("host-link: wallpaper: {e}");
                RESPONSE_OTHER
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_plain_file_uris_name_a_path() {
        assert_eq!(
            file_path("file:///home/me/My%20Pictures/a.png"),
            Some("/home/me/My Pictures/a.png".into())
        );
        assert_eq!(file_path("file://host/a.png"), None);
        assert_eq!(file_path("file:///a.png?x"), None);
        assert_eq!(file_path("file:///a%0"), None);
        assert_eq!(file_path("file:///a%00b"), None);
        assert_eq!(file_path("https://example.org/a.png"), None);
    }

    #[test]
    fn set_on_defaults_to_the_home_screen() {
        assert_eq!(set_on(None), "background");
        assert_eq!(set_on(Some("lockscreen")), "lockscreen");
        assert_eq!(set_on(Some("both")), "both");
        assert_eq!(set_on(Some("elsewhere")), "background");
    }

    #[test]
    fn the_image_is_staged_as_one_file_and_the_host_is_told() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("pic one.png");
        std::fs::write(&src, b"png").unwrap();
        let picks = tmp.path().join("picks");
        let sent = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let log = std::sync::Arc::clone(&sent);
        let portal = Portal {
            send: std::sync::Arc::new(move |m: &GuestMsg| {
                log.lock().unwrap().push(serde_json::to_string(m).unwrap());
                Ok(())
            }),
            dir: picks.clone(),
        };
        let uri = crate::file_chooser::file_uri(&src);
        portal.set(&uri, "both").unwrap();
        assert_eq!(std::fs::read(picks.join(DIR).join(FILE)).unwrap(), b"png");
        assert_eq!(
            sent.lock().unwrap().as_slice(),
            [r#"{"kind":"set-wallpaper","name":"image","on":"both"}"#]
        );

        // A directory, an empty file and something that isn't a file:// URI are refused, and say nothing.
        std::fs::write(tmp.path().join("empty"), b"").unwrap();
        assert!(portal
            .set(
                &crate::file_chooser::file_uri(&tmp.path().join("empty")),
                "both"
            )
            .is_err());
        assert!(portal
            .set(&crate::file_chooser::file_uri(tmp.path()), "both")
            .is_err());
        assert!(portal.set("https://example.org/a.png", "both").is_err());
        assert_eq!(sent.lock().unwrap().len(), 1);
    }
}
