//! Android's calendar in the guest's own Evolution Data Server, as a read-only calendar.
//!
//! GNOME Calendar and the shell's clock read events from Evolution Data Server, which keeps each
//! calendar as a `.source` file under `$XDG_CONFIG_HOME/evolution/sources`. Its `local` backend can
//! serve an iCalendar file kept elsewhere (`CustomFile`), and watches that file for changes. The host
//! writes the next weeks of Android's calendar to `/run/android/calendar/upcoming` once the person
//! allowed it, so `droidc host-link` only has to write one source file that points there, read-only.
//! With the calendar not allowed (the file holds no calendar) the source is taken away again.
//!
//! Only droidc's own source file ([`SOURCE`]) is ever written or removed. An image without
//! Evolution Data Server simply ignores it. Events can't be added or changed from Linux.

use crate::error::{Error, Result};
use std::path::{Path, PathBuf};

/// The host's file in the guest: one iCalendar object, or `unknown`.
pub const FILE: &str = "/run/android/calendar/upcoming";
/// The source's file name; its stem is the source's UID.
pub const SOURCE: &str = "droidc-android-calendar.source";

/// The key file Evolution Data Server reads for a calendar kept in `file`.
#[must_use]
pub fn source(file: &Path) -> String {
    format!(
        "[Data Source]\nDisplayName=Android\nEnabled=true\nParent=local-stub\n\n\
         [Calendar]\nBackendName=local\nColor=#3ddc84\nSelected=true\n\n\
         [Local Backend]\nCustomFile=file://{}\nWritable=false\n\n\
         [Offline]\nStaySynchronized=true\n\n\
         [Alarms]\nIncludeMe=true\n",
        file.display()
    )
}

/// Whether `file` holds a calendar now (and not the host's `unknown`).
#[must_use]
pub fn has_calendar(file: &Path) -> bool {
    use std::io::Read;
    let mut head = [0u8; 64];
    let n = std::fs::File::open(file)
        .and_then(|mut f| f.read(&mut head))
        .unwrap_or(0);
    String::from_utf8_lossy(&head[..n])
        .trim_start()
        .starts_with("BEGIN:VCALENDAR")
}

/// Where the source file goes under the user's config directory.
#[must_use]
pub fn source_path(config_home: &Path) -> PathBuf {
    config_home.join("evolution/sources").join(SOURCE)
}

/// Writes the source when `file` holds a calendar, removes it when it doesn't. Returns whether
/// anything changed.
///
/// # Errors
/// The source file can't be written or removed.
pub fn sync(config_home: &Path, file: &Path) -> Result<bool> {
    let path = source_path(config_home);
    if !has_calendar(file) {
        return match std::fs::remove_file(&path) {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(Error::storage(format!("{}: {e}", path.display()))),
        };
    }
    let text = source(file);
    if std::fs::read_to_string(&path).ok().as_deref() == Some(text.as_str()) {
        return Ok(false);
    }
    let ctx = |e: std::io::Error| Error::storage(format!("{}: {e}", path.display()));
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(ctx)?;
    }
    let tmp = path.with_extension("droidc-tmp");
    std::fs::write(&tmp, text)
        .and_then(|()| std::fs::rename(&tmp, &path))
        .map_err(ctx)?;
    Ok(true)
}

/// The user's config directory: `$XDG_CONFIG_HOME`, else `~/.config`.
#[must_use]
pub fn config_home() -> Option<PathBuf> {
    std::env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_source_points_at_the_hosts_file_read_only() {
        let s = source(Path::new(FILE));
        assert!(s.contains("CustomFile=file:///run/android/calendar/upcoming\n"));
        assert!(s.contains("Writable=false\n"));
        assert!(s.contains("BackendName=local\n"));
        assert!(s.contains("Parent=local-stub\n"));
    }

    #[test]
    fn the_source_follows_whether_the_host_gives_a_calendar() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("upcoming");
        let config = tmp.path().join("config");
        let path = source_path(&config);
        assert!(!sync(&config, &file).unwrap(), "no file: nothing to do");
        std::fs::write(&file, "unknown\n").unwrap();
        assert!(!sync(&config, &file).unwrap(), "not allowed: nothing to do");
        assert!(!path.exists());

        std::fs::write(&file, "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nEND:VCALENDAR\r\n").unwrap();
        assert!(sync(&config, &file).unwrap());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), source(&file));
        assert!(!sync(&config, &file).unwrap(), "already there");

        // Another calendar of the person's is never touched.
        let theirs = path.with_file_name("personal.source");
        std::fs::write(&theirs, "[Data Source]\n").unwrap();
        std::fs::write(&file, "unknown\n").unwrap();
        assert!(sync(&config, &file).unwrap(), "taken back: the source goes");
        assert!(!path.exists());
        assert!(theirs.exists());
    }
}
