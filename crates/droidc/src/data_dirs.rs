//! Flatpak's exports on `XDG_DATA_DIRS` (#294).
//!
//! On a booted host, `/etc/profile.d/flatpak.sh` (login shells) and systemd's `60-flatpak` user
//! environment generator (the user manager, and so the session it starts) put each Flatpak
//! installation's `exports/share` on `XDG_DATA_DIRS`. Neither reaches a droidc desktop: the shell is
//! started by `droidc supervise`, not by a login shell or the user manager, so it saw only the XDG
//! default (`/usr/local/share:/usr/share`). An app installed from Bazaar or with `flatpak install`
//! then had its desktop entry in `/var/lib/flatpak/exports/share/applications`, where GLib never
//! looked: it was missing from the app grid and `gtk-launch` could not find it.
//!
//! [`with_flatpak_exports`] does what `flatpak.sh` does, for the two installations `droidc apps`
//! reads (the user's and the system's): their exports go first, unless already listed, then the
//! value the process had. A directory that does not exist yet is listed anyway, as Flatpak does: the
//! first install creates it while the session runs, and GLib watches the listed directories.

use std::path::Path;

/// The system installation's exports (`flatpak --installations` on the images droidc runs).
pub const SYSTEM_EXPORTS: &str = "/var/lib/flatpak/exports/share";
/// What XDG means by an unset or empty `XDG_DATA_DIRS`.
pub const DEFAULT: &str = "/usr/local/share:/usr/share";

/// The user installation's exports for `data_home` (`$XDG_DATA_HOME`, else `$HOME/.local/share`).
pub fn user_exports(data_home: &Path) -> String {
    data_home
        .join("flatpak/exports/share")
        .display()
        .to_string()
}

/// `current` (`XDG_DATA_DIRS`) with the user's and the system's Flatpak exports in front, as
/// `flatpak.sh` builds it: each is added once, an entry with a trailing slash counting as the same
/// directory, and an unset or empty `current` stands for [`DEFAULT`].
pub fn with_flatpak_exports(current: Option<&str>, data_home: &Path) -> String {
    let base = current.filter(|c| !c.is_empty()).unwrap_or(DEFAULT);
    let listed = |dir: &str| {
        base.split(':')
            .any(|d| d == dir || d.strip_suffix('/') == Some(dir))
    };
    let mut dirs: Vec<String> = Vec::new();
    for dir in [user_exports(data_home), SYSTEM_EXPORTS.to_string()] {
        if !listed(&dir) && !dirs.contains(&dir) {
            dirs.push(dir);
        }
    }
    dirs.push(base.to_string());
    dirs.join(":")
}

/// The user's data directory as XDG defines it: `$XDG_DATA_HOME` when absolute, else
/// `$HOME/.local/share`. `None` without either.
pub fn data_home(var: &impl Fn(&str) -> Option<std::ffi::OsString>) -> Option<std::path::PathBuf> {
    let absolute = |v: std::ffi::OsString| {
        let p = std::path::PathBuf::from(v);
        p.is_absolute().then_some(p)
    };
    var("XDG_DATA_HOME").and_then(absolute).or_else(|| {
        var("HOME")
            .and_then(absolute)
            .map(|h| h.join(".local/share"))
    })
}

/// The `XDG_DATA_DIRS` a process with environment `var` should have, or `None` to leave it alone:
/// when the image has no Flatpak (`flatpak.sh` checks for it too) or there is no data home.
pub fn for_env(
    has_flatpak: bool,
    var: impl Fn(&str) -> Option<std::ffi::OsString>,
) -> Option<String> {
    if !has_flatpak {
        return None;
    }
    let home = data_home(&var)?;
    let current = var("XDG_DATA_DIRS").map(|v| v.to_string_lossy().into_owned());
    Some(with_flatpak_exports(current.as_deref(), &home))
}

/// Sets `XDG_DATA_DIRS` (see [`for_env`]) for this process and everything it starts. Call before
/// starting any thread.
pub fn export_flatpak_exports() {
    let has_flatpak = Path::new(crate::boot::FLATPAK).is_file();
    if let Some(dirs) = for_env(has_flatpak, |k| std::env::var_os(k)) {
        std::env::set_var("XDG_DATA_DIRS", dirs);
    }
}

/// Where programs here look for shared data, in their order: `$XDG_DATA_HOME`, `$XDG_DATA_DIRS`, and
/// `/usr/share`, which some look in whatever the variable says.
pub fn search() -> Vec<std::path::PathBuf> {
    let var = |k: &str| std::env::var_os(k);
    let listed = var("XDG_DATA_DIRS")
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| DEFAULT.into());
    data_home(&var)
        .into_iter()
        .chain(std::env::split_paths(&listed))
        .chain([std::path::PathBuf::from("/usr/share")])
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;
    use std::path::PathBuf;

    const USER: &str = "/root/.local/share/flatpak/exports/share";

    fn with(current: Option<&str>) -> String {
        with_flatpak_exports(current, Path::new("/root/.local/share"))
    }

    #[test]
    fn unset_or_empty_means_the_xdg_default() {
        let want = format!("{USER}:{SYSTEM_EXPORTS}:{DEFAULT}");
        assert_eq!(with(None), want);
        assert_eq!(with(Some("")), want);
    }

    #[test]
    fn the_exports_go_in_front_of_what_was_there() {
        assert_eq!(
            with(Some("/opt/share:/usr/share")),
            format!("{USER}:{SYSTEM_EXPORTS}:/opt/share:/usr/share")
        );
    }

    /// Run twice (a terminal inside the desktop, a nested supervisor), the value does not grow, and
    /// `flatpak.sh`'s own trailing-slash spelling counts as listed.
    #[test]
    fn listed_exports_are_not_added_again() {
        let once = with(None);
        assert_eq!(with(Some(&once)), once);
        assert_eq!(
            with(Some("/var/lib/flatpak/exports/share/:/usr/share")),
            format!("{USER}:/var/lib/flatpak/exports/share/:/usr/share")
        );
        assert_eq!(
            with(Some(&format!("/usr/share:{USER}"))),
            format!("{SYSTEM_EXPORTS}:/usr/share:{USER}")
        );
        // Only the whole entry counts, not a prefix of a longer one.
        assert_eq!(
            with(Some("/var/lib/flatpak/exports/shared")),
            format!("{USER}:{SYSTEM_EXPORTS}:/var/lib/flatpak/exports/shared")
        );
    }

    #[test]
    fn the_user_exports_follow_the_data_home() {
        assert_eq!(
            user_exports(Path::new("/home/a/.data")),
            "/home/a/.data/flatpak/exports/share"
        );
    }

    fn env(pairs: &'static [(&'static str, &'static str)]) -> impl Fn(&str) -> Option<OsString> {
        move |k: &str| {
            pairs
                .iter()
                .find(|(n, _)| *n == k)
                .map(|(_, v)| OsString::from(v))
        }
    }

    #[test]
    fn data_home_prefers_an_absolute_xdg_data_home() {
        assert_eq!(
            data_home(&env(&[("XDG_DATA_HOME", "/d"), ("HOME", "/h")])),
            Some(PathBuf::from("/d"))
        );
        assert_eq!(
            data_home(&env(&[("XDG_DATA_HOME", "rel"), ("HOME", "/h")])),
            Some(PathBuf::from("/h/.local/share"))
        );
        assert_eq!(
            data_home(&env(&[("HOME", "/h")])),
            Some(PathBuf::from("/h/.local/share"))
        );
        assert_eq!(data_home(&env(&[("HOME", "h")])), None);
        assert_eq!(data_home(&env(&[])), None);
    }

    #[test]
    fn the_environment_gets_the_exports_only_with_flatpak_and_a_home() {
        assert_eq!(
            for_env(
                true,
                env(&[("HOME", "/root"), ("XDG_DATA_DIRS", "/usr/share")])
            ),
            Some(format!("{USER}:{SYSTEM_EXPORTS}:/usr/share"))
        );
        assert_eq!(
            for_env(true, env(&[("HOME", "/root")])),
            Some(format!("{USER}:{SYSTEM_EXPORTS}:{DEFAULT}"))
        );
        assert_eq!(
            for_env(true, env(&[("XDG_DATA_HOME", "/d")])),
            Some(format!(
                "/d/flatpak/exports/share:{SYSTEM_EXPORTS}:{DEFAULT}"
            ))
        );
        assert_eq!(for_env(false, env(&[("HOME", "/root")])), None);
        assert_eq!(for_env(true, env(&[])), None);
    }
}
