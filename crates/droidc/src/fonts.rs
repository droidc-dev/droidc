//! Android font bindings and their generated fontconfig configuration.

use crate::record::Deployment;
use crate::status::{Bind, Launcher};
use sha2::{Digest, Sha256};
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

const SYSTEM_GUEST: &str = "/run/droidc/android-fonts";
const CONFIG_GUEST: &str = "/run/droidc/fontconfig-";

/// Whether `value` is a `FONTCONFIG_FILE` droidc generated: a path under `/run/droidc`, which only
/// the session has.
pub(crate) fn is_session_config(value: &str) -> bool {
    value.starts_with(CONFIG_GUEST)
}

fn config(guest: &str) -> String {
    format!(
        r#"<?xml version="1.0"?>
<!DOCTYPE fontconfig SYSTEM "fonts.dtd">
<fontconfig>
  <include ignore_missing="yes">/etc/fonts/fonts.conf</include>
  <include>{guest}/conf.d</include>
</fontconfig>
"#
    )
}

fn snippet(guest: &str) -> String {
    format!(
        r#"<?xml version="1.0"?>
<!DOCTYPE fontconfig SYSTEM "fonts.dtd">
<fontconfig>
  <dir>{guest}/fonts</dir>
  <dir>/run/droidc/android-fonts</dir>
  <alias>
    <family>emoji</family>
    <default><family>Noto Color Emoji</family></default>
  </alias>
</fontconfig>
"#
    )
}

static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);

fn write_atomic(path: &Path, contents: &[u8]) -> io::Result<()> {
    let temp = path.with_extension(format!(
        "tmp-{}-{}",
        std::process::id(),
        NEXT_TEMP.fetch_add(1, Ordering::Relaxed)
    ));
    let result = (|| {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)?;
        file.write_all(contents)?;
        fs::rename(&temp, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(temp);
    }
    result
}

fn protected_font(path: &Path) -> Option<PathBuf> {
    use rustix::fs::{accessat, Access, AtFlags, CWD};
    use rustix::io::Errno;
    if !path.is_absolute()
        || rustix::process::getuid() != rustix::process::geteuid()
        || rustix::process::getgid() != rustix::process::getegid()
    {
        return None;
    }
    let path = fs::canonicalize(path).ok()?;
    let m = fs::metadata(&path).ok()?;
    if path.to_str()?.contains(':')
        || !m.is_file()
        || m.uid() == rustix::process::geteuid().as_raw()
        || m.mode() & 0o022 != 0
        || fs::File::open(&path).is_err()
        || OpenOptions::new().write(true).open(&path).is_ok()
        || path.parent()?.ancestors().any(|dir| {
            !matches!(
                accessat(CWD, dir, Access::WRITE_OK, AtFlags::empty()),
                Err(Errno::ACCESS | Errno::ROFS)
            )
        })
    {
        return None;
    }
    Some(path)
}

fn selection_key(extra: Option<&Path>) -> io::Result<String> {
    let mut hash = Sha256::new();
    if let Some(path) = extra {
        let m = fs::metadata(path)?;
        hash.update(path.as_os_str().as_encoded_bytes());
        hash.update(m.dev().to_le_bytes());
        hash.update(m.ino().to_le_bytes());
        hash.update(m.len().to_le_bytes());
        hash.update(m.mtime().to_le_bytes());
        hash.update(m.mtime_nsec().to_le_bytes());
    }
    Ok(hex::encode(hash.finalize()))
}

/// Returns the binds and fontconfig environment when the host can expose Android fonts.
pub(crate) fn prepare(
    record: &Deployment,
    launcher: Launcher,
    system_fonts: &Path,
    extra_font: Option<&Path>,
    config_dir: &Path,
    real_root: bool,
) -> io::Result<Option<(Vec<Bind>, String)>> {
    if launcher != Launcher::Proot
        || real_root
        || record.insecure
        || !record.signature.verified
        || !system_fonts.is_absolute()
        || system_fonts.to_string_lossy().contains(':')
        || fs::read_dir(system_fonts).is_err()
    {
        return Ok(None);
    }

    let extra = extra_font.and_then(protected_font);
    let key = selection_key(extra.as_deref())?;
    let config_dir = config_dir.join(&key);
    let guest = format!("{CONFIG_GUEST}{key}");
    fs::create_dir_all(config_dir.join("conf.d"))?;
    fs::create_dir_all(config_dir.join("fonts"))?;
    write_atomic(&config_dir.join("fonts.conf"), config(&guest).as_bytes())?;
    write_atomic(
        &config_dir.join("conf.d/99-droidc-android.conf"),
        snippet(&guest).as_bytes(),
    )?;
    // A real destination is needed for proot's file bind, even when the optional font is absent.
    write_atomic(&config_dir.join("fonts/updated.ttf"), b"")?;

    let mut binds = vec![
        Bind {
            host: system_fonts.display().to_string(),
            guest: SYSTEM_GUEST.into(),
        },
        Bind {
            host: config_dir.display().to_string(),
            guest: guest.clone(),
        },
    ];
    if let Some(extra) = &extra {
        binds.push(Bind {
            host: extra.display().to_string(),
            guest: format!("{guest}/fonts/updated.ttf"),
        });
    }
    Ok(Some((binds, format!("{guest}/fonts.conf"))))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::record::{SignatureInfo, Stats};

    fn record() -> Deployment {
        Deployment {
            id: "test".into(),
            image_ref: "test".into(),
            manifest_digest: "test".into(),
            index_digest: None,
            config_digest: "test".into(),
            platform: "linux/amd64".into(),
            created: None,
            deployed_at: "test".into(),
            session_label: None,
            labels: Default::default(),
            signature: SignatureInfo {
                verified: true,
                mode: "key".into(),
                subject: None,
                issuer: None,
                policy_match: None,
            },
            insecure: false,
            stats: Stats::default(),
            ownership: None,
        }
    }

    #[test]
    fn only_verified_non_root_proot_gets_fonts() {
        let d = tempfile::tempdir().unwrap();
        let system = d.path().join("system");
        let config = d.path().join("config");
        fs::create_dir(&system).unwrap();
        let mut rec = record();
        let get = |rec: &Deployment, launcher, system: &Path, root| {
            prepare(rec, launcher, system, None, &config, root).unwrap()
        };
        assert!(get(&rec, Launcher::Proot, &system, false).is_some());
        assert!(get(&rec, Launcher::Chroot, &system, false).is_none());
        assert!(get(&rec, Launcher::Proot, &system, true).is_none());
        assert!(get(&rec, Launcher::Proot, &d.path().join("missing"), false).is_none());
        rec.signature.verified = false;
        assert!(get(&rec, Launcher::Proot, &system, false).is_none());
        rec.signature.verified = true;
        rec.insecure = true;
        assert!(get(&rec, Launcher::Proot, &system, false).is_none());
    }

    #[test]
    fn only_the_generated_config_is_the_sessions() {
        let d = tempfile::tempdir().unwrap();
        let system = d.path().join("system");
        fs::create_dir(&system).unwrap();
        let (_, env) = prepare(
            &record(),
            Launcher::Proot,
            &system,
            None,
            &d.path().join("config"),
            false,
        )
        .unwrap()
        .unwrap();
        assert!(is_session_config(&env));
        assert!(!is_session_config("/etc/fonts/fonts.conf"));
        assert!(!is_session_config("/run/droidc/android-fonts/fonts.conf"));
        assert!(!is_session_config(""));
    }

    #[test]
    fn config_and_optional_file_bind() {
        let d = tempfile::tempdir().unwrap();
        let system = d.path().join("system");
        let config = d.path().join("config");
        fs::create_dir(&system).unwrap();
        let (binds, env) = prepare(&record(), Launcher::Proot, &system, None, &config, false)
            .unwrap()
            .unwrap();
        assert_eq!(binds.len(), 2);
        assert_eq!(binds[0].host, system.to_str().unwrap());
        assert_eq!(binds[0].guest, SYSTEM_GUEST);
        let key = selection_key(None).unwrap();
        let guest = format!("{CONFIG_GUEST}{key}");
        let selection_dir = config.join(key);
        assert_eq!(binds[1].guest, guest);
        assert_eq!(env, format!("{guest}/fonts.conf"));
        assert_eq!(
            fs::read_to_string(selection_dir.join("fonts.conf")).unwrap(),
            super::config(&guest)
        );
        assert_eq!(
            fs::read_to_string(selection_dir.join("conf.d/99-droidc-android.conf")).unwrap(),
            snippet(&guest)
        );
        assert!(
            super::config(&guest).find("/etc/fonts/fonts.conf").unwrap()
                < super::config(&guest).find("conf.d").unwrap()
        );
        assert_eq!(
            fs::read(selection_dir.join("fonts/updated.ttf")).unwrap(),
            b""
        );

        let missing = d.path().join("missing.ttf");
        let (binds, _) = prepare(
            &record(),
            Launcher::Proot,
            &system,
            Some(&missing),
            &config,
            false,
        )
        .unwrap()
        .unwrap();
        assert_eq!(binds.len(), 2);
        let writable = d.path().join("writable.ttf");
        fs::write(&writable, b"font").unwrap();
        let (binds, _) = prepare(
            &record(),
            Launcher::Proot,
            &system,
            Some(&writable),
            &config,
            false,
        )
        .unwrap()
        .unwrap();
        assert_eq!(binds.len(), 2);
        let protected = Path::new("/proc/version");
        let (binds, _) = prepare(
            &record(),
            Launcher::Proot,
            &system,
            Some(protected),
            &config,
            false,
        )
        .unwrap()
        .unwrap();
        if protected_font(protected).is_some() {
            assert_eq!(binds.len(), 3);
            assert_eq!(binds[2].host, "/proc/version");
            assert_ne!(binds[1].guest, guest);
            assert_eq!(
                binds[2].guest,
                format!("{}/fonts/updated.ttf", binds[1].guest)
            );
        } else {
            assert_eq!(binds.len(), 2);
        }
    }

    #[test]
    fn selections_have_distinct_cache_paths() {
        let d = tempfile::tempdir().unwrap();
        let a = d.path().join("a.ttf");
        let b = d.path().join("b.ttf");
        fs::write(&a, b"a").unwrap();
        fs::write(&b, b"a").unwrap();
        let a_key = selection_key(Some(&a)).unwrap();
        assert_ne!(a_key, selection_key(None).unwrap());
        assert_ne!(a_key, selection_key(Some(&b)).unwrap());
        fs::write(&a, b"different").unwrap();
        assert_ne!(a_key, selection_key(Some(&a)).unwrap());
    }
}
