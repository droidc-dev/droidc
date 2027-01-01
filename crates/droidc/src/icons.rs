//! Icons for [`crate::apps`]: names looked up in the image's icon theme, as the freedesktop icon theme
//! specification has it, and given as host paths the app can read.
//!
//! The image's own theme comes first, then the themes it inherits from (`Inherits=`), then hicolor,
//! then Adwaita, and `pixmaps` last. A theme's folders come from its `index.theme`, since themes lay
//! them out differently (Breeze has `apps/48`, hicolor `48x48/apps`).
//!
//! Themes hold thousands of files, so [`Icons`] works out once which folders exist. A lookup then
//! costs one `lstat` a folder and file type.

use crate::apps::{homes, parse_groups, program_exists, GuestFs, Icon};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Component, Path, PathBuf};

/// The size droidc looks for, in pixels: the largest a launcher asks for.
const WANTED: u32 = 256;

/// The order hicolor's and Adwaita's sizes are tried in: a PNG that is large enough, and the
/// scalable ones last.
const SIZES: [&str; 9] = [
    "256x256", "192x192", "128x128", "96x96", "512x512", "64x64", "48x48", "32x32", "scalable",
];

/// Where Plasma reads the image's `kdeglobals`, most important first. The second is Fedora's, which
/// its Plasma adds to `XDG_CONFIG_DIRS` as it starts.
const KDE_CONFIG_DIRS: [&str; 2] = [
    "/etc/xdg",
    "/usr/share/kde-settings/kde-profile/default/xdg",
];

type Groups = BTreeMap<String, BTreeMap<String, String>>;

/// Every folder to look in, resolved and in order.
pub(crate) struct Icons<'a> {
    g: &'a GuestFs,
    dirs: Vec<PathBuf>,
}

impl<'a> Icons<'a> {
    pub(crate) fn new(g: &'a GuestFs) -> Icons<'a> {
        let bases = bases(g);
        let mut dirs: Vec<PathBuf> = Vec::new();
        for theme in themes(g, &bases) {
            let found = if theme == "hicolor" || theme == "Adwaita" {
                sized_dirs(g, &bases, &theme)
            } else {
                indexed_dirs(g, &bases, &theme)
            };
            for d in found {
                if !dirs.contains(&d) {
                    dirs.push(d);
                }
            }
        }
        Icons { g, dirs }
    }

    /// The icon file for `name`, a theme name or an absolute guest path.
    pub(crate) fn find(&self, name: &str) -> Icon {
        let hit = if name.starts_with('/') {
            self.file(Path::new(name))
        } else if name.contains('/') {
            None
        } else {
            self.dirs
                .iter()
                .flat_map(|d| ["png", "svg"].map(|e| d.join(format!("{name}.{e}"))))
                // The folders are resolved already, so a name that isn't there costs one call.
                .filter(|p| fs::symlink_metadata(self.g.host_of(p)).is_ok())
                .chain(
                    ["png", "svg", "xpm"]
                        .map(|e| PathBuf::from(format!("/usr/share/pixmaps/{name}.{e}"))),
                )
                .find_map(|p| self.file(&p))
        };
        Icon {
            name: name.to_string(),
            host_path: hit.as_ref().map(|(p, _)| p.display().to_string()),
            format: hit.map(|(_, e)| e),
        }
    }

    /// The host path and file type of `guest`, if it is a file.
    fn file(&self, guest: &Path) -> Option<(PathBuf, String)> {
        let ext = guest.extension()?.to_str()?.to_ascii_lowercase();
        let host = self.g.host(guest)?;
        host.is_file().then_some((host, ext))
    }
}

/// Where themes are, most specific first.
fn bases(g: &GuestFs) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = Vec::new();
    for h in homes(g) {
        out.push(h.join(".local/share/icons"));
        out.push(h.join(".local/share/flatpak/exports/share/icons"));
    }
    out.extend(
        [
            "/usr/local/share/icons",
            "/usr/share/icons",
            "/var/lib/flatpak/exports/share/icons",
        ]
        .map(PathBuf::from),
    );
    out.retain(|b| g.is_dir(b));
    out
}

/// A theme's `index.theme`, from the first base that has one.
fn index(g: &GuestFs, bases: &[PathBuf], theme: &str) -> Option<Groups> {
    bases
        .iter()
        .find_map(|b| g.read_to_string(&b.join(theme).join("index.theme")))
        .map(|text| parse_groups(&text))
}

fn list<'a>(groups: &'a Groups, key: &str) -> Vec<&'a str> {
    groups
        .get("Icon Theme")
        .and_then(|t| t.get(key))
        .map(|v| {
            v.split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default()
}

/// The themes to look in, in order: the image's own and what they inherit from, then hicolor, then
/// Adwaita and what it inherits from.
fn themes(g: &GuestFs, bases: &[PathBuf]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for theme in image_theme(g) {
        inherit(g, bases, theme, &mut out);
    }
    out.push("hicolor".into());
    inherit(g, bases, "Adwaita".into(), &mut out);
    if !out.iter().any(|t| t == "Adwaita") {
        out.push("Adwaita".into());
    }
    out
}

/// Adds `theme` and the themes it inherits from, depth first, but not hicolor, which comes last
/// whatever a theme says.
fn inherit(g: &GuestFs, bases: &[PathBuf], theme: String, out: &mut Vec<String>) {
    let mut todo = vec![theme];
    while let Some(theme) = todo.pop() {
        let one_folder = matches!(
            Path::new(&theme).components().collect::<Vec<_>>()[..],
            [Component::Normal(_)]
        );
        if !one_folder || theme == "hicolor" || out.contains(&theme) {
            continue;
        }
        if let Some(groups) = index(g, bases, &theme) {
            todo.extend(
                list(&groups, "Inherits")
                    .iter()
                    .rev()
                    .map(|t| t.to_string()),
            );
            out.push(theme);
        }
    }
}

/// hicolor's and Adwaita's folders, `SIZE/CONTEXT`, as they are on disk: by [`SIZES`], `apps` first.
fn sized_dirs(g: &GuestFs, bases: &[PathBuf], theme: &str) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for size in SIZES {
        for base in bases {
            let dir = base.join(theme).join(size);
            let mut contexts = g.read_dir(&dir);
            contexts.sort_by_key(|p| p.file_name().is_none_or(|n| n != "apps"));
            out.extend(contexts.iter().filter_map(|p| dir_at(g, p)));
        }
    }
    out
}

/// The folders a theme's `index.theme` lists, the closest to [`WANTED`] first and those for
/// applications before others that are as close.
fn indexed_dirs(g: &GuestFs, bases: &[PathBuf], theme: &str) -> Vec<PathBuf> {
    let Some(groups) = index(g, bases, theme) else {
        return Vec::new();
    };
    let mut dirs: Vec<(u32, bool, &str)> = list(&groups, "Directories")
        .into_iter()
        .chain(list(&groups, "ScaledDirectories"))
        .filter_map(|d| {
            let keys = groups.get(d)?;
            let apps = keys.get("Context").is_some_and(|c| c == "Applications");
            Some((distance(keys)?, !apps, d))
        })
        .collect();
    dirs.sort_by_key(|(distance, other, _)| (*distance, *other));
    dirs.iter()
        .flat_map(|(_, _, d)| bases.iter().map(move |b| b.join(theme).join(d)))
        .filter_map(|p| dir_at(g, &p))
        .collect()
}

/// How far the icons in a folder are from [`WANTED`], by the specification's `DirectorySizeDistance`.
fn distance(keys: &BTreeMap<String, String>) -> Option<u32> {
    let number = |k: &str| keys.get(k).and_then(|v| v.trim().parse::<u32>().ok());
    let size = number("Size")?;
    let scale = number("Scale").unwrap_or(1);
    let (min, max) = match keys.get("Type").map(String::as_str) {
        Some("Fixed") => (size, size),
        Some("Scalable") => (
            number("MinSize").unwrap_or(size),
            number("MaxSize").unwrap_or(size),
        ),
        _ => {
            let threshold = number("Threshold").unwrap_or(2);
            (
                size.saturating_sub(threshold),
                size.saturating_add(threshold),
            )
        }
    };
    let (min, max) = (min.saturating_mul(scale), max.saturating_mul(scale));
    Some(min.saturating_sub(WANTED).max(WANTED.saturating_sub(max)))
}

/// `guest` with its symlinks followed, if it is a folder.
fn dir_at(g: &GuestFs, guest: &Path) -> Option<PathBuf> {
    let at = g.resolve(guest)?;
    g.host_of(&at).is_dir().then_some(at)
}

/// The icon theme the image's desktop uses, and its default in case that one isn't installed:
/// Plasma's if it has Plasma, and otherwise GTK's. A theme the user picks in GNOME is in their dconf
/// database, which isn't read here.
fn image_theme(g: &GuestFs) -> Vec<String> {
    let (theme, default) = if program_exists(g, "plasmashell") {
        (kde_theme(g), "breeze")
    } else {
        (gtk_theme(g), "Adwaita")
    };
    theme.into_iter().chain([default.to_string()]).collect()
}

/// Plasma's theme, as KConfig and Plasma settle it: the user's choice, then the image's global
/// theme (its `LookAndFeelPackage`), then `kdeglobals`.
fn kde_theme(g: &GuestFs) -> Option<String> {
    let read = |p: PathBuf| g.read_to_string(&p).map(|t| parse_groups(&t));
    let get = |files: &[Groups], group: &str, key: &str| -> Option<String> {
        files
            .iter()
            .find_map(|f| f.get(group)?.get(key).filter(|v| !v.is_empty()).cloned())
    };
    let user: Vec<Groups> = homes(g)
        .iter()
        // Plasma keeps what the global theme set in `kdedefaults`.
        .flat_map(|h| ["kdeglobals", "kdedefaults/kdeglobals"].map(|f| h.join(".config").join(f)))
        .filter_map(read)
        .collect();
    let image: Vec<Groups> = KDE_CONFIG_DIRS
        .iter()
        .filter_map(|d| read(Path::new(d).join("kdeglobals")))
        .collect();
    let global = || {
        let package = get(&user, "KDE", "LookAndFeelPackage")
            .or_else(|| get(&image, "KDE", "LookAndFeelPackage"))?;
        let defaults = read(
            Path::new("/usr/share/plasma/look-and-feel")
                .join(package)
                .join("contents/defaults"),
        )?;
        get(&[defaults], "kdeglobals][Icons", "Theme")
    };
    get(&user, "Icons", "Theme")
        .or_else(global)
        .or_else(|| get(&image, "Icons", "Theme"))
}

/// GTK's theme: the `icon-theme` the image sets for GSettings, in dconf's system databases or a
/// schema override.
fn gtk_theme(g: &GuestFs) -> Option<String> {
    let setting = |file: &Path, group: &str| -> Option<String> {
        let groups = parse_groups(&g.read_to_string(file)?);
        let theme = groups.get(group)?.get("icon-theme")?;
        let theme = theme.trim_matches(['\'', '"']);
        (!theme.is_empty()).then(|| theme.to_string())
    };
    // `glib-compile-schemas` and `dconf update` both go by file name, and the last one wins.
    let dconf = || {
        g.read_dir(Path::new("/etc/dconf/db"))
            .into_iter()
            .filter(|d| d.extension().is_some_and(|e| e == "d"))
            .flat_map(|d| g.read_dir(&d))
            .rev()
            .find_map(|f| setting(&f, "org/gnome/desktop/interface"))
    };
    let schema = || {
        g.read_dir(Path::new("/usr/share/glib-2.0/schemas"))
            .into_iter()
            .filter(|f| f.extension().is_some_and(|e| e == "override"))
            .rev()
            .find_map(|f| setting(&f, "org.gnome.desktop.interface"))
    };
    dconf().or_else(schema)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::apps::tests::{guest, write};
    use std::os::unix::fs::{symlink, PermissionsExt};

    /// As in Plasma 6's Breeze.
    const BREEZE: &str = "[Icon Theme]\nName=Breeze\nInherits=hicolor\nDirectories=actions/22,apps/16,apps/22,apps/48,preferences/32,applets/48\nScaledDirectories=apps/22@2x\n\n\
        [actions/22]\nSize=22\nContext=Actions\nType=Fixed\n\n\
        [apps/16]\nSize=16\nContext=Applications\nType=Fixed\n\n\
        [apps/22]\nSize=22\nContext=Applications\nType=Fixed\n\n\
        [apps/22@2x]\nSize=22\nScale=2\nContext=Applications\nType=Fixed\n\n\
        [preferences/32]\nSize=32\nContext=Applications\nType=Scalable\nMinSize=32\nMaxSize=256\n\n\
        [applets/48]\nSize=48\nContext=Status\nType=Scalable\nMinSize=48\nMaxSize=256\n\n\
        [apps/48]\nSize=48\nContext=Applications\nType=Scalable\nMinSize=48\nMaxSize=256\n";

    struct Guest {
        _t: tempfile::TempDir,
        g: GuestFs,
    }

    impl Guest {
        fn new() -> Guest {
            let (_t, g) = guest();
            Guest { _t, g }
        }

        /// With Plasma and its Breeze themes.
        fn plasma() -> Guest {
            let t = Guest::new();
            let shell = t.write("/usr/bin/plasmashell", "");
            fs::set_permissions(shell, fs::Permissions::from_mode(0o755)).unwrap();
            t.write("/usr/share/icons/breeze/index.theme", BREEZE);
            t.write(
                "/usr/share/icons/breeze-dark/index.theme",
                &BREEZE.replace("Inherits=hicolor", "Inherits=breeze,hicolor"),
            );
            t
        }

        fn write(&self, guest: &str, text: &str) -> PathBuf {
            let host = self.g.host(Path::new(guest)).unwrap();
            write(&host, text);
            host
        }

        fn icon(&self, name: &str) -> Option<PathBuf> {
            Icons::new(&self.g).find(name).host_path.map(PathBuf::from)
        }

        fn themes(&self) -> Vec<String> {
            themes(&self.g, &bases(&self.g))
        }
    }

    #[test]
    fn breeze_has_the_icon_hicolor_lacks() {
        let t = Guest::plasma();
        for size in ["16", "22"] {
            t.write(
                &format!("/usr/share/icons/breeze/apps/{size}/utilities-terminal.svg"),
                "<svg/>",
            );
        }
        let large = t.write(
            "/usr/share/icons/breeze/apps/48/utilities-terminal.svg",
            "<svg/>",
        );
        let dolphin = t.write(
            "/usr/share/icons/hicolor/scalable/apps/org.kde.dolphin.svg",
            "<svg/>",
        );
        t.write(
            "/usr/share/applications/org.kde.konsole.desktop",
            "[Desktop Entry]\nType=Application\nName=Konsole\nExec=konsole\nIcon=utilities-terminal\n",
        );
        let icon = crate::apps::list_in(&t.g, "default").apps[0]
            .icon
            .clone()
            .unwrap();
        assert_eq!(icon.host_path, Some(large.display().to_string()));
        assert_eq!(icon.format.as_deref(), Some("svg"));
        assert_eq!(t.icon("org.kde.dolphin"), Some(dolphin));
        assert_eq!(t.icon("missing"), None);
    }

    #[test]
    fn a_themes_folders_go_by_size_then_context() {
        let t = Guest::plasma();
        let order = [
            "apps/48",
            "preferences/32",
            "applets/48",
            "apps/22@2x",
            "apps/22",
            "actions/22",
            "apps/16",
        ]
        .map(|d| {
            t.write(
                &format!("/usr/share/icons/breeze/{d}/example.svg"),
                "<svg/>",
            )
        });
        // A folder that index.theme doesn't list isn't part of the theme.
        t.write("/usr/share/icons/breeze/apps/64/example.svg", "<svg/>");
        for file in order {
            assert_eq!(t.icon("example"), Some(file.clone()));
            fs::remove_file(file).unwrap();
        }
        assert_eq!(t.icon("example"), None);
    }

    #[test]
    fn a_theme_comes_before_what_it_inherits_and_hicolor() {
        let t = Guest::plasma();
        t.write(
            "/etc/xdg/kdeglobals",
            "[KDE]\nAnimationDurationFactor=0\n\n[Icons]\nTheme=breeze-dark\n",
        );
        assert_eq!(t.themes(), ["breeze-dark", "breeze", "hicolor", "Adwaita"]);
        for file in [
            "/usr/share/icons/breeze-dark/apps/16/example.svg",
            "/usr/share/icons/breeze/apps/48/example.svg",
            "/usr/share/icons/hicolor/256x256/apps/example.png",
            "/usr/share/icons/Adwaita/scalable/apps/example.svg",
            "/usr/share/pixmaps/example.png",
        ]
        .map(|f| t.write(f, "icon"))
        {
            assert_eq!(t.icon("example"), Some(file.clone()));
            fs::remove_file(file).unwrap();
        }
    }

    #[test]
    fn plasmas_theme_is_the_users_then_the_global_themes_then_kdeglobals() {
        let t = Guest::plasma();
        for theme in ["a", "b", "c", "d"] {
            t.write(
                &format!("/usr/share/icons/{theme}/index.theme"),
                "[Icon Theme]\nName=x\n",
            );
        }
        let first = || t.themes().remove(0);
        assert_eq!(first(), "breeze");
        t.write(
            "/usr/share/kde-settings/kde-profile/default/xdg/kdeglobals",
            "[Icons]\nTheme=a\n[KDE]\nLookAndFeelPackage=org.example.desktop\n",
        );
        assert_eq!(first(), "a");
        t.write(
            "/usr/share/plasma/look-and-feel/org.example.desktop/contents/defaults",
            "[kdeglobals][KDE]\nwidgetStyle=Breeze\n\n[kdeglobals][Icons]\nTheme=b\n",
        );
        assert_eq!(first(), "b");
        t.write(
            "/home/kepler/.config/kdedefaults/kdeglobals",
            "[Icons]\nTheme=c\n",
        );
        assert_eq!(first(), "c");
        t.write("/home/kepler/.config/kdeglobals", "[Icons]\nTheme=d\n");
        assert_eq!(first(), "d");
        // One that isn't installed.
        t.write("/home/kepler/.config/kdeglobals", "[Icons]\nTheme=gone\n");
        assert_eq!(first(), "breeze");
    }

    #[test]
    fn gtks_theme_is_dconfs_then_the_schema_overrides() {
        let t = Guest::new();
        assert_eq!(t.themes(), ["hicolor", "Adwaita"]);
        for theme in ["Adwaita", "Yaru", "Suru"] {
            t.write(
                &format!("/usr/share/icons/{theme}/index.theme"),
                "[Icon Theme]\nName=x\nInherits=hicolor\n",
            );
        }
        let first = || t.themes().remove(0);
        assert_eq!(first(), "Adwaita");
        for (file, theme) in [
            ("10_distro", "Adwaita"),
            ("zz_image", "Yaru"),
            ("20_other", "Suru"),
        ] {
            t.write(
                &format!("/usr/share/glib-2.0/schemas/{file}.gschema.override"),
                &format!("[org.gnome.desktop.interface]\nicon-theme='{theme}'\n"),
            );
        }
        assert_eq!(first(), "Yaru");
        t.write(
            "/etc/dconf/db/distro.d/01-image",
            "[org/gnome/desktop/interface]\nicon-theme='Suru'\n",
        );
        assert_eq!(first(), "Suru");
    }

    #[test]
    fn adwaita_brings_its_legacy_icons() {
        let index = |inherits: &str| {
            format!("[Icon Theme]\nName=x\nInherits={inherits}\nDirectories=48x48/legacy\n\n[48x48/legacy]\nSize=48\nContext=Legacy\nType=Fixed\n")
        };
        for (t, expected) in [
            (Guest::new(), vec!["Adwaita", "AdwaitaLegacy", "hicolor"]),
            (
                Guest::plasma(),
                vec!["breeze", "hicolor", "Adwaita", "AdwaitaLegacy"],
            ),
        ] {
            t.write(
                "/usr/share/icons/Adwaita/index.theme",
                &index("AdwaitaLegacy,hicolor"),
            );
            t.write(
                "/usr/share/icons/AdwaitaLegacy/index.theme",
                &index("hicolor"),
            );
            assert_eq!(t.themes(), expected);
            let file = t.write(
                "/usr/share/icons/AdwaitaLegacy/48x48/legacy/example.png",
                "png",
            );
            assert_eq!(t.icon("example"), Some(file));
        }
    }

    #[test]
    fn a_theme_that_leads_nowhere_or_back_to_itself_is_harmless() {
        let t = Guest::plasma();
        t.write(
            "/usr/share/icons/breeze/index.theme",
            "[Icon Theme]\nName=Breeze\nInherits=hicolor,../../../etc,breeze-dark,breeze,,gone\nDirectories=../up,apps/1,apps/2,gone\n\n\
             [../up]\nSize=48\n\n[apps/1]\nSize=x\n\n[apps/2]\nSize=4294967295\nScale=2\n",
        );
        assert_eq!(t.themes(), ["breeze", "breeze-dark", "hicolor", "Adwaita"]);
        let file = t.write("/usr/share/icons/breeze/apps/2/example.png", "png");
        assert_eq!(t.icon("example"), Some(file));
        assert_eq!(t.icon("../2/example"), None);
    }

    #[test]
    fn folders_that_are_links_are_followed_and_looked_in_once() {
        let t = Guest::plasma();
        let file = t.write("/usr/share/icons/breeze/apps/22/example.svg", "<svg/>");
        symlink("22", file.parent().unwrap().with_file_name("22@2x")).unwrap();
        let icons = Icons::new(&t.g);
        assert_eq!(
            icons.dirs,
            [PathBuf::from("/usr/share/icons/breeze/apps/22")]
        );
        assert_eq!(
            icons.find("example").host_path,
            Some(file.display().to_string())
        );
    }
}
