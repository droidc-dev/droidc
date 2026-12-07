//! Loads every unit the machine running the tests has, if it has systemd units at all. A real distro's
//! units are the best check that the parser and loader accept what images ship.

use std::collections::BTreeSet;
use std::path::Path;
use std::process::Command;

use rookery::loader::LoadState;
use rookery::paths::UserDirs;
use rookery::{options, Loader, Scope, SearchPath};

#[test]
fn loads_every_host_system_unit() {
    if !Path::new("/usr/lib/systemd/system").is_dir() {
        eprintln!("no /usr/lib/systemd/system here, skipping");
        return;
    }
    let loader = Loader::new(SearchPath::new(Scope::System, &UserDirs::default(), None));
    let mut loaded = 0;
    for name in loader.unit_file_names() {
        let unit = loader
            .load_str(&name)
            .unwrap_or_else(|e| panic!("{name}: {e}"));
        assert!(
            matches!(
                unit.state,
                LoadState::Loaded | LoadState::Masked | LoadState::NotFound
            ),
            "{name}: {:?}",
            unit.state
        );
        if unit.state == LoadState::Loaded {
            loaded += 1;
            // Notices must be producible for anything a distro ships.
            let _ = options::notices(&unit);
        }
    }
    eprintln!("loaded {loaded} host units");
}

/// A differential check against the machine's running systemd, where there is one (CI runners have
/// it; containers usually don't): every name Rookery gives a unit, systemd gives it too. Asking with
/// `systemctl show` is read-only; systemd loads an unloaded unit for the answer and drops it again.
///
/// Only plain units are compared: instances need an instance to be asked about.
#[test]
fn unit_names_match_the_running_systemd() {
    if !Path::new("/usr/lib/systemd/system").is_dir() || !manager_reachable() {
        eprintln!("no running systemd to compare with, skipping");
        return;
    }
    let loader = Loader::new(SearchPath::new(Scope::System, &UserDirs::default(), None));
    let mut ours: Vec<(String, BTreeSet<String>)> = Vec::new();
    for name in loader.unit_file_names() {
        let unit = loader.load_str(&name).unwrap();
        if unit.state != LoadState::Loaded || unit.id.is_template() || unit.id.is_instance() {
            continue;
        }
        let names = unit.names.iter().map(ToString::to_string).collect();
        ours.push((unit.id.to_string(), names));
    }
    ours.sort();
    ours.dedup();
    let mut mismatches = Vec::new();
    let mut fewer = Vec::new();
    for chunk in ours.chunks(64) {
        let theirs = systemd_names(chunk.iter().map(|(id, _)| id.as_str()));
        for ((id, names), systemd) in chunk.iter().zip(theirs) {
            let missing: Vec<&String> = names.difference(&systemd).collect();
            if !missing.is_empty() {
                mismatches.push(format!("{id}: systemd lacks {missing:?} (has {systemd:?})"));
            }
            // Names systemd has and Rookery doesn't come from what isn't a link on the search path
            // (for example `[Install] Alias=` of a disabled unit, or names systemd adds itself).
            // Reported, not failed.
            if systemd.len() > names.len() {
                fewer.push(format!(
                    "{id}: {:?}",
                    systemd.difference(names).collect::<Vec<_>>()
                ));
            }
        }
    }
    eprintln!("compared the names of {} units with systemd", ours.len());
    eprintln!("names only systemd has, for {} units:", fewer.len());
    for line in &fewer {
        eprintln!("  {line}");
    }
    assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
}

fn manager_reachable() -> bool {
    Command::new("systemctl")
        .args(["show", "-p", "Version", "--value"])
        .output()
        .is_ok_and(|o| o.status.success() && !o.stdout.trim_ascii().is_empty())
}

/// `Names` of each unit, in order, from one `systemctl show`.
fn systemd_names<'a>(ids: impl Iterator<Item = &'a str>) -> Vec<BTreeSet<String>> {
    let out = Command::new("systemctl")
        .args(["show", "-p", "Names", "--"])
        .args(ids)
        .output()
        .expect("systemctl show");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout)
        .split("\n\n")
        .filter(|block| !block.trim().is_empty())
        .map(|block| {
            block
                .lines()
                .filter_map(|l| l.strip_prefix("Names="))
                .flat_map(str::split_whitespace)
                .map(unquote)
                .collect()
        })
        .collect()
}

/// systemctl prints a name with a backslash in it quoted, its backslashes doubled.
fn unquote(word: &str) -> String {
    match word.strip_prefix('"').and_then(|w| w.strip_suffix('"')) {
        Some(inner) => inner.replace("\\\\", "\\"),
        None => word.to_string(),
    }
}
