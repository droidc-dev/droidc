//! Runtime configuration for nested Phosh.

use crate::apps::GuestFs;
use crate::error::{Context, Error, Result};
use crate::layout::Root;
use rustix::fs::{fchown, open, openat, Mode, OFlags};
use rustix::process::{Gid, Uid};
use std::fs::{self, File};
use std::io::Write;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

pub const TARGET: &str = "/etc/phosh/phoc.ini";
pub const DEFAULT: &str = "/usr/share/phosh/phoc.ini";

pub fn path(root: &Root) -> PathBuf {
    root.cdir.join("phoc/phoc.ini")
}

fn image_config(guest: &GuestFs) -> Result<String> {
    for name in [TARGET, DEFAULT] {
        let host = guest
            .host(Path::new(name))
            .ok_or_else(|| Error::invalid(format!("cannot resolve {name}")))?;
        if fs::metadata(&host).is_ok_and(|m| m.is_file() && m.len() == 0 && m.mode() & 0o7777 == 0)
        {
            continue;
        }
        match fs::read_to_string(&host) {
            Ok(contents) => return Ok(contents),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e).context(host.display()),
        }
    }
    Ok(String::new())
}

fn hand_back(root: &Root, file: &impl std::os::fd::AsFd) -> Result<()> {
    if rustix::process::geteuid().is_root() {
        let owner = fs::metadata(&root.path).context(root.path.display())?;
        if owner.uid() != 0 {
            fchown(
                file,
                Some(Uid::from_raw(owner.uid())),
                Some(Gid::from_raw(owner.gid())),
            )
            .map_err(std::io::Error::from)
            .context("hand back Phosh runtime config")?;
            if let Some(label) = crate::fsutil::selinux_label(&root.path, true) {
                let _ = rustix::fs::fsetxattr(
                    file,
                    "security.selinux",
                    &label,
                    rustix::fs::XattrFlags::empty(),
                );
            }
        }
    }
    Ok(())
}

fn open_config(root: &Root, flags: OFlags) -> Result<File> {
    let path = path(root);
    let dir = path.parent().expect("phoc directory");
    let fd = open(
        dir,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(std::io::Error::from)
    .context(dir.display())?;
    let file = openat(
        &fd,
        "phoc.ini",
        flags | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::from_raw_mode(0o644),
    )
    .map(File::from)
    .map_err(std::io::Error::from)
    .context(path.display())?;
    let metadata = file.metadata().context(path.display())?;
    if !metadata.is_file() || metadata.nlink() != 1 {
        return Err(Error::invalid(format!(
            "{} is not a private regular file",
            path.display()
        )));
    }
    Ok(file)
}

/// Seed a stable inode before the launcher binds it. Existing sessions may already bind it.
pub fn prepare(root: &Root, guest: &GuestFs) -> Result<PathBuf> {
    let path = path(root);
    let dir = path.parent().expect("phoc directory");
    fs::create_dir_all(dir).context(dir.display())?;
    let dir_fd = open(
        dir,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map(File::from)
    .map_err(std::io::Error::from)
    .context(dir.display())?;
    if dir_fd.metadata().context(dir.display())?.uid() == 0 {
        hand_back(root, &dir_fd)?;
    }
    let input = image_config(guest)?;
    let mut file = match open_config(root, OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL) {
        Ok(file) => file,
        Err(_) if fs::symlink_metadata(&path).is_ok() => {
            let file = open_config(root, OFlags::RDONLY)?;
            if file.metadata().context(path.display())?.uid() == 0 {
                hand_back(root, &file)?;
            }
            return Ok(path);
        }
        Err(e) => return Err(e),
    };
    file.write_all(input.as_bytes()).context(path.display())?;
    hand_back(root, &file)?;
    Ok(path)
}

fn rewrite(input: &str, scale: f64) -> String {
    let mut out = String::new();
    let mut in_output = false;
    let mut found = false;
    for line in input.split_inclusive('\n') {
        let trimmed = line.trim();
        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            in_output = trimmed == "[output:WL-1]";
            if in_output && !found {
                found = true;
                out.push_str(line);
                if !line.ends_with('\n') {
                    out.push('\n');
                }
                out.push_str(&format!("scale = {scale}\n"));
                continue;
            }
        } else if in_output
            && trimmed
                .split_once('=')
                .is_some_and(|(key, _)| matches!(key.trim(), "mode" | "scale"))
        {
            continue;
        }
        out.push_str(line);
    }
    if !found {
        if !out.is_empty() && !out.ends_with('\n') {
            out.push('\n');
        }
        out.push_str(&format!("[output:WL-1]\nscale = {scale}\n"));
    }
    out
}

/// Update the same inode the launcher bound, using the current image's unmodified configuration.
pub fn set_scale(root: &Root, scale: f64) -> Result<()> {
    if !scale.is_finite() || scale <= 0.0 {
        return Err(Error::invalid(
            "Phosh session scale must be finite and positive",
        ));
    }
    let path = path(root);
    // A session started without `shell-spec` having prepared the file (a deployment with no
    // `/etc/phosh/phoc.ini` to bind over, or phoc started directly) still gets one.
    if fs::symlink_metadata(&path).is_err() {
        prepare(root, &GuestFs::for_root(root)?)?;
    }
    let mut file = open_config(root, OFlags::WRONLY)?;
    let input = image_config(&GuestFs::for_root(root)?)?;
    let output = rewrite(&input, scale);
    file.set_len(0).context(path.display())?;
    file.write_all(output.as_bytes()).context(path.display())?;
    Ok(())
}

/// `exec` with `-C config` added when it starts phoc itself without naming a configuration.
/// phoc otherwise reads `phoc.ini` from its working directory, never the bound `/etc` file that
/// `phosh-session` passes. `None` leaves `exec` as it is.
pub fn with_config(exec: &[String], config: &Path) -> Option<Vec<String>> {
    let program = Path::new(exec.first()?).file_name()?;
    if program != "phoc"
        || exec[1..]
            .iter()
            .any(|a| a == "--config" || a.starts_with("--config=") || a.starts_with("-C"))
    {
        return None;
    }
    let mut out = vec![exec[0].clone(), "-C".into(), config.display().to_string()];
    out.extend_from_slice(&exec[1..]);
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rewrite_only_changes_nested_output_scale_and_mode() {
        let input = "[core]\nxwayland = true\n[output:WL-1]\nmode = 360x720\nscale=1\nrotate = 90\n# mode = 1x1\n[output:DSI-1]\nmode = 720x1440\nscale = 2\n";
        assert_eq!(
            rewrite(input, 1.5),
            "[core]\nxwayland = true\n[output:WL-1]\nscale = 1.5\nrotate = 90\n# mode = 1x1\n[output:DSI-1]\nmode = 720x1440\nscale = 2\n"
        );
        assert_eq!(
            rewrite("[core]\nxwayland = false", 2.0),
            "[core]\nxwayland = false\n[output:WL-1]\nscale = 2\n"
        );
        assert_eq!(rewrite("", 1.0), "[output:WL-1]\nscale = 1\n");
        assert_eq!(
            rewrite("[output:WL-1]\nmode=1x1\n[output:WL-1]\nscale=3", 2.0),
            "[output:WL-1]\nscale = 2\n[output:WL-1]\n"
        );
    }

    #[test]
    fn prepare_prefers_etc_then_share_and_preserves_inode() {
        use std::os::unix::fs::MetadataExt;
        let t = tempfile::tempdir().unwrap();
        let root = Root::new(t.path());
        let image = t.path().join("image");
        let guest = GuestFs::new(&image, vec![]);
        let share = image.join("usr/share/phosh/phoc.ini");
        fs::create_dir_all(share.parent().unwrap()).unwrap();
        fs::write(&share, "[core]\nxwayland=true\n").unwrap();
        let path = prepare(&root, &guest).unwrap();
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "[core]\nxwayland=true\n"
        );
        let inode = fs::metadata(&path).unwrap().ino();
        let etc = image.join("etc/phosh/phoc.ini");
        fs::create_dir_all(etc.parent().unwrap()).unwrap();
        fs::write(&etc, "[output:WL-1]\nmode=360x720\n").unwrap();
        assert_eq!(
            image_config(&guest).unwrap(),
            "[output:WL-1]\nmode=360x720\n"
        );
        prepare(&root, &guest).unwrap();
        assert_eq!(fs::metadata(&path).unwrap().ino(), inode);
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "[core]\nxwayland=true\n"
        );
        fs::remove_file(&etc).unwrap();
        fs::write(&etc, "").unwrap();
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&etc, fs::Permissions::from_mode(0o000)).unwrap();
        assert_eq!(image_config(&guest).unwrap(), "[core]\nxwayland=true\n");
        fs::remove_file(etc).unwrap();
        fs::remove_file(share).unwrap();
        assert_eq!(image_config(&guest).unwrap(), "");
    }

    #[test]
    fn refuses_links_to_other_files() {
        let t = tempfile::tempdir().unwrap();
        let root = Root::new(t.path());
        let guest = GuestFs::new(t.path().join("image"), vec![]);
        let outside = t.path().join("outside");
        fs::write(&outside, "unchanged").unwrap();
        let dir = t.path().join("phoc");
        fs::create_dir(&dir).unwrap();
        let config = dir.join("phoc.ini");
        std::os::unix::fs::symlink(&outside, &config).unwrap();
        assert!(prepare(&root, &guest).is_err());
        fs::remove_file(&config).unwrap();
        fs::hard_link(&outside, &config).unwrap();
        assert!(prepare(&root, &guest).is_err());
        assert_eq!(fs::read_to_string(outside).unwrap(), "unchanged");
    }

    #[test]
    fn root_preparation_hands_runtime_files_to_root_owner() {
        if !rustix::process::geteuid().is_root() {
            return;
        }
        let t = tempfile::tempdir().unwrap();
        let root = Root::new(t.path().join("root"));
        fs::create_dir(&root.path).unwrap();
        let cwd = rustix::fs::CWD;
        rustix::fs::chownat(
            cwd,
            &root.path,
            Some(Uid::from_raw(12345)),
            Some(Gid::from_raw(12345)),
            rustix::fs::AtFlags::empty(),
        )
        .unwrap();
        let guest = GuestFs::new(t.path().join("image"), vec![]);
        let config = prepare(&root, &guest).unwrap();
        assert_eq!(fs::metadata(config.parent().unwrap()).unwrap().uid(), 12345);
        assert_eq!(fs::metadata(&config).unwrap().uid(), 12345);
        if let Some(label) = crate::fsutil::selinux_label(&root.path, true) {
            assert_eq!(
                crate::fsutil::selinux_label(config.parent().unwrap(), true),
                Some(label.clone())
            );
            assert_eq!(crate::fsutil::selinux_label(&config, true), Some(label));
        }
    }

    #[test]
    fn with_config_names_the_file_only_for_a_direct_phoc() {
        let v = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let c = Path::new("/r/phoc/phoc.ini");
        assert_eq!(
            with_config(&v(&["phoc", "-E", "phosh-session"]), c).unwrap(),
            v(&["phoc", "-C", "/r/phoc/phoc.ini", "-E", "phosh-session"])
        );
        assert_eq!(
            with_config(&v(&["/usr/bin/phoc"]), c).unwrap(),
            v(&["/usr/bin/phoc", "-C", "/r/phoc/phoc.ini"])
        );
        for given in [
            v(&["phoc", "-C", "/x.ini"]),
            v(&["phoc", "-C/x.ini"]),
            v(&["phoc", "--config", "/x.ini"]),
            v(&["phoc", "--config=/x.ini"]),
            v(&["phosh-session"]),
            v(&["env", "phoc"]),
            v(&[]),
        ] {
            assert_eq!(with_config(&given, c), None, "{given:?}");
        }
    }
}
