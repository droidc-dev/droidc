//! Android font bindings and their generated fontconfig configuration.

use crate::record::Deployment;
use crate::status::{Bind, Launcher};
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

const SYSTEM_GUEST: &str = "/run/droidc/android-fonts";
const CONFIG_GUEST: &str = "/run/droidc/fontconfig";
const CONFIG: &str = r#"<?xml version="1.0"?>
<!DOCTYPE fontconfig SYSTEM "fonts.dtd">
<fontconfig>
  <include ignore_missing="yes">/etc/fonts/fonts.conf</include>
  <include>/run/droidc/fontconfig/conf.d</include>
</fontconfig>
"#;
const SNIPPET: &str = r#"<?xml version="1.0"?>
<!DOCTYPE fontconfig SYSTEM "fonts.dtd">
<fontconfig>
  <dir>/run/droidc/fontconfig/fonts</dir>
  <dir>/run/droidc/android-fonts</dir>
  <alias>
    <family>emoji</family>
    <default><family>Noto Color Emoji</family></default>
  </alias>
</fontconfig>
"#;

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

fn readable_unwritable_file(path: &Path) -> bool {
    path.is_absolute()
        && !path.to_string_lossy().contains(':')
        && fs::metadata(path).is_ok_and(|m| {
            m.is_file() && m.uid() != rustix::process::geteuid().as_raw() && m.mode() & 0o022 == 0
        })
        && fs::File::open(path).is_ok()
        && OpenOptions::new().write(true).open(path).is_err()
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

    fs::create_dir_all(config_dir.join("conf.d"))?;
    fs::create_dir_all(config_dir.join("fonts"))?;
    write_atomic(&config_dir.join("fonts.conf"), CONFIG.as_bytes())?;
    write_atomic(
        &config_dir.join("conf.d/99-droidc-android.conf"),
        SNIPPET.as_bytes(),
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
            guest: CONFIG_GUEST.into(),
        },
    ];
    if let Some(extra) = extra_font.filter(|p| readable_unwritable_file(p)) {
        binds.push(Bind {
            host: extra.display().to_string(),
            guest: format!("{CONFIG_GUEST}/fonts/updated.ttf"),
        });
    }
    Ok(Some((binds, format!("{CONFIG_GUEST}/fonts.conf"))))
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
        assert_eq!(binds[1].guest, CONFIG_GUEST);
        assert_eq!(env, "/run/droidc/fontconfig/fonts.conf");
        assert_eq!(
            fs::read_to_string(config.join("fonts.conf")).unwrap(),
            CONFIG
        );
        assert_eq!(
            fs::read_to_string(config.join("conf.d/99-droidc-android.conf")).unwrap(),
            SNIPPET
        );
        assert!(CONFIG.find("/etc/fonts/fonts.conf").unwrap() < CONFIG.find("conf.d").unwrap());
        assert_eq!(fs::read(config.join("fonts/updated.ttf")).unwrap(), b"");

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
        if readable_unwritable_file(protected) {
            assert_eq!(binds.len(), 3);
            assert_eq!(binds[2].host, "/proc/version");
            assert_eq!(binds[2].guest, "/run/droidc/fontconfig/fonts/updated.ttf");
        } else {
            assert_eq!(binds.len(), 2);
        }
    }
}
