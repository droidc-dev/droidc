//! The XDG directories, and the key files (`.desktop`, `.portal`) in them.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::PathBuf;

/// What XDG means by an unset or empty `XDG_DATA_DIRS`.
pub const DEFAULT_DATA_DIRS: &str = "/usr/local/share:/usr/share";

/// `$XDG_DATA_HOME` and `$XDG_CONFIG_HOME`, with their defaults under `$HOME`.
#[must_use]
pub fn home_dirs() -> Option<(PathBuf, PathBuf)> {
    let home = std::env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .map(PathBuf::from);
    let dir = |var: &str, dflt: &str| {
        std::env::var_os(var)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .or_else(|| home.as_ref().map(|h| h.join(dflt)))
    };
    Some((
        dir("XDG_DATA_HOME", ".local/share")?,
        dir("XDG_CONFIG_HOME", ".config")?,
    ))
}

/// The user's data directory as XDG defines it: `$XDG_DATA_HOME` when absolute, else
/// `$HOME/.local/share`. `None` without either.
pub fn data_home(var: &impl Fn(&str) -> Option<OsString>) -> Option<PathBuf> {
    let absolute = |v: OsString| {
        let p = PathBuf::from(v);
        p.is_absolute().then_some(p)
    };
    var("XDG_DATA_HOME").and_then(absolute).or_else(|| {
        var("HOME")
            .and_then(absolute)
            .map(|h| h.join(".local/share"))
    })
}

/// Where programs here look for shared data, in their order: `$XDG_DATA_HOME`, `$XDG_DATA_DIRS`, and
/// `/usr/share`, which some look in whatever the variable says.
#[must_use]
pub fn data_dirs() -> Vec<PathBuf> {
    let var = |k: &str| std::env::var_os(k);
    let listed = var("XDG_DATA_DIRS")
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| DEFAULT_DATA_DIRS.into());
    data_home(&var)
        .into_iter()
        .chain(std::env::split_paths(&listed))
        .chain([PathBuf::from("/usr/share")])
        .collect()
}

/// The groups of a desktop entry file: `[Desktop Entry]`, `[Desktop Action x]`, ... Keys with a
/// locale (`Name[fr]`) are skipped: the unlocalised value is what's shown.
#[must_use]
pub fn parse_groups(text: &str) -> BTreeMap<String, BTreeMap<String, String>> {
    let mut groups = BTreeMap::new();
    let mut current: Option<String> = None;
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            let name = line[1..line.len() - 1].to_string();
            groups.entry(name.clone()).or_insert_with(BTreeMap::new);
            current = Some(name);
            continue;
        }
        let (Some(group), Some((k, v))) = (&current, line.split_once('=')) else {
            continue;
        };
        let k = k.trim();
        if k.contains('[') {
            continue;
        }
        groups
            .get_mut(group)
            .expect("group was inserted")
            .entry(k.to_string())
            .or_insert_with(|| unescape(v.trim()));
    }
    groups
}

/// The spec's escapes for string values: `\s`, `\n`, `\t`, `\r`, `\\`.
fn unescape(v: &str) -> String {
    let mut out = String::with_capacity(v.len());
    let mut chars = v.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('s') => out.push(' '),
            Some('n') => out.push('\n'),
            Some('t') => out.push('\t'),
            Some('r') => out.push('\r'),
            Some('\\') => out.push('\\'),
            // Leave others (`\;` in lists, quoting inside Exec) for later stages.
            Some(o) => {
                out.push('\\');
                out.push(o);
            }
            None => out.push('\\'),
        }
    }
    out
}

/// A `;`-separated list (a `\;` stays in the item).
#[must_use]
pub fn split_list(v: Option<&String>) -> Vec<String> {
    let Some(v) = v else { return Vec::new() };
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut chars = v.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\\' && chars.peek() == Some(&';') {
            cur.push(';');
            chars.next();
        } else if c == ';' {
            if !cur.trim().is_empty() {
                out.push(cur.trim().to_string());
            }
            cur.clear();
        } else {
            cur.push(c);
        }
    }
    if !cur.trim().is_empty() {
        out.push(cur.trim().to_string());
    }
    out
}
