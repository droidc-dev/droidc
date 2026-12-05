//! 3-way `/etc` merge: old pristine (`usr/etc` of the current deployment), old live (its `etc`) and
//! new pristine (`usr/etc` of the new image) into the new live `etc`.
//!
//! Per path: unchanged locally (old live == old pristine) -> new pristine; modified or added locally
//! -> keep local; deleted locally -> stays deleted. Files compare by mode + bytes, symlinks by target.

use crate::error::{Context, Result};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::fs;
use std::io::Read;
use std::os::unix::fs::{symlink, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

const CONTAINER_NOTICE: &str = "\
case $- in
    *i*) printf '%s\\n' 'droidc: user namespaces are unavailable in this sandbox. Android app sandboxing blocks the namespaces needed by podman, toolbox and distrobox; proot cannot emulate them. These tools cannot run here, even if podman reports \"Cgroups v1 not supported\" or \"cannot clone\". Use skopeo to pull and inspect images instead.' >&2 ;;
esac
";

/// Add compatibility text only to the merged live /etc, never to pristine image files. Preserve
/// local replacements, and remove our unchanged notice if the host now supports user namespaces.
pub fn container_notice(etc: &Path, user_namespaces: bool) -> Result<()> {
    let dir = etc.join("profile.d");
    match fs::symlink_metadata(&dir) {
        Ok(md) if md.is_dir() => {}
        Ok(_) => return Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            if user_namespaces {
                return Ok(());
            }

            fs::create_dir(&dir).context(dir.display())?;
        }
        Err(e) => return Err(e.into()),
    }
    let path = dir.join("droidc-containers.sh");
    if user_namespaces {
        if fs::symlink_metadata(&path).is_ok_and(|md| md.is_file())
            && fs::read_to_string(&path).is_ok_and(|text| text == CONTAINER_NOTICE)
        {
            fs::remove_file(&path).context(path.display())?;
        }
    } else {
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
        {
            Ok(mut file) => {
                use std::io::Write;
                file.write_all(CONTAINER_NOTICE.as_bytes())
                    .context(path.display())?;
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok(())
}

/// Deployment merge with a host compatibility notice. A locally deleted profile directory stays
/// deleted, just like other image configuration.
pub fn merge_for_deployment(
    old_pristine: Option<&Path>,
    old_live: Option<&Path>,
    new_pristine: &Path,
    out: &Path,
    user_namespaces: bool,
    old_modes: &PristineModes,
) -> Result<MergeStats> {
    let stats = merge_with_modes(old_pristine, old_live, new_pristine, out, old_modes)?;
    let profile_deleted = old_pristine
        .is_some_and(|p| fs::symlink_metadata(p.join("profile.d")).is_ok())
        && old_live.is_some_and(|p| {
            fs::symlink_metadata(p.join("profile.d"))
                .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
        });
    if !profile_deleted {
        container_notice(out, user_namespaces)?;
    }
    Ok(stats)
}

#[derive(Debug, Default, Clone, PartialEq)]
pub struct MergeStats {
    pub taken_new: u64,
    pub kept_local: u64,
    pub kept_deleted: u64,
}

#[derive(Debug)]
enum Ent {
    None,
    Dir(u32),
    File(PathBuf, u32),
    Link(PathBuf),
    Other,
}

fn is_l2s_target(t: &Path) -> bool {
    t.file_name()
        .map(|n| {
            n.to_string_lossy().starts_with(".l2s.")
                || n.to_string_lossy().starts_with(".proot.l2s.")
        })
        .unwrap_or(false)
}

fn stat(p: Option<PathBuf>) -> Ent {
    let Some(p) = p else { return Ent::None };
    let Ok(md) = fs::symlink_metadata(&p) else {
        return Ent::None;
    };
    let ft = md.file_type();
    if ft.is_dir() {
        Ent::Dir(md.mode() & 0o777)
    } else if ft.is_symlink() {
        match fs::read_link(&p) {
            // A faked hard link made by proot in the guest: it is a regular file for the user.
            Ok(t) if is_l2s_target(&t) => match fs::metadata(&p) {
                Ok(m) => Ent::File(p, m.mode() & 0o777),
                Err(_) => Ent::Link(t),
            },
            Ok(t) => Ent::Link(t),
            Err(_) => Ent::Other,
        }
    } else if ft.is_file() {
        Ent::File(p, md.mode() & 0o777)
    } else {
        Ent::Other
    }
}

/// The modes of an old pristine tree whose write bits droidc may have cleared (`/usr` is sealed
/// after each switch). The merge needs the modes as unpack left them, or every file would look
/// locally changed: `recorded` holds them, keyed by path inside the tree (see [`pristine_modes`]),
/// and an entry it lacks gets back the owner write bit that unpack always sets. The default reads
/// modes as they are on disk (image-owned trees, which are never sealed, and plain merges).
#[derive(Debug, Default, Clone, PartialEq)]
pub struct PristineModes {
    pub sealed: bool,
    pub recorded: BTreeMap<PathBuf, u32>,
}

/// The modes the merge sees in a pristine tree before it is sealed, by path inside `tree`: what
/// [`stat`] reports for directories and regular files (a link2symlink chain counts as the file it
/// ends at). Symlinked directories are not entered.
#[must_use]
pub fn pristine_modes(tree: &Path) -> BTreeMap<PathBuf, u32> {
    fn walk(tree: &Path, dir: &Path, modes: &mut BTreeMap<PathBuf, u32>) {
        let Ok(rd) = fs::read_dir(dir) else { return };
        for e in rd.flatten() {
            let p = e.path();
            let rel = p.strip_prefix(tree).unwrap_or(&p).to_path_buf();
            match stat(Some(p.clone())) {
                Ent::Dir(m) => {
                    modes.insert(rel, m);
                    walk(tree, &p, modes);
                }
                Ent::File(_, m) => {
                    modes.insert(rel, m);
                }
                _ => {}
            }
        }
    }
    let mut modes = BTreeMap::new();
    walk(tree, tree, &mut modes);
    modes
}

fn same_content(a: &Path, b: &Path) -> bool {
    let (Ok(ma), Ok(mb)) = (fs::metadata(a), fs::metadata(b)) else {
        return false;
    };
    if ma.len() != mb.len() {
        return false;
    }
    let (Ok(mut fa), Ok(mut fb)) = (fs::File::open(a), fs::File::open(b)) else {
        return false;
    };
    let (mut ba, mut bb) = (vec![0u8; 64 * 1024], vec![0u8; 64 * 1024]);
    loop {
        let na = match read_full(&mut fa, &mut ba) {
            Ok(n) => n,
            Err(_) => return false,
        };
        let nb = match read_full(&mut fb, &mut bb) {
            Ok(n) => n,
            Err(_) => return false,
        };
        if na != nb || ba[..na] != bb[..nb] {
            return false;
        }
        if na == 0 {
            return true;
        }
    }
}

fn read_full(f: &mut fs::File, buf: &mut [u8]) -> std::io::Result<usize> {
    let mut n = 0;
    while n < buf.len() {
        let k = f.read(&mut buf[n..])?;
        if k == 0 {
            break;
        }
        n += k;
    }
    Ok(n)
}

/// An empty regular file with mode 000: what proot leaves where it binds a file the rootfs lacked.
fn is_bind_placeholder(e: &Ent) -> bool {
    match e {
        Ent::File(p, 0) => fs::symlink_metadata(p)
            .map(|m| m.len() == 0)
            .unwrap_or(false),
        _ => false,
    }
}

/// Equality of two non-directory entries (None == None).
fn same(a: &Ent, b: &Ent) -> bool {
    match (a, b) {
        (Ent::None, Ent::None) => true,
        (Ent::Link(x), Ent::Link(y)) => x == y,
        (Ent::File(pa, ma), Ent::File(pb, mb)) => ma == mb && same_content(pa, pb),
        (Ent::Dir(_), Ent::Dir(_)) => true,
        _ => false,
    }
}

fn copy_ent(e: &Ent, src: &Path, dst: &Path) -> Result<()> {
    match e {
        Ent::None | Ent::Other => Ok(()),
        Ent::Dir(_) => copy_tree(src, dst),
        Ent::File(p, mode) => {
            crate::fsutil::copy_file(p, dst).context(dst.display())?;
            fs::set_permissions(dst, fs::Permissions::from_mode(mode | 0o600))
                .context(dst.display())?;
            Ok(())
        }
        Ent::Link(t) => {
            symlink(t, dst).context(dst.display())?;
            Ok(())
        }
    }
}

/// Recursive copy preserving modes; faked hard links (l2s) are materialised as regular files.
pub fn copy_tree(src: &Path, dst: &Path) -> Result<()> {
    let md = fs::metadata(src).context(src.display())?;
    fs::create_dir_all(dst).context(dst.display())?;
    for ent in fs::read_dir(src).context(src.display())? {
        let ent = ent?;
        let s = ent.path();
        let d = dst.join(ent.file_name());
        let e = stat(Some(s.clone()));
        copy_ent(&e, &s, &d)?;
    }
    fs::set_permissions(dst, fs::Permissions::from_mode((md.mode() & 0o777) | 0o700))
        .context(dst.display())?;
    Ok(())
}

fn names(dirs: &[Option<&Path>]) -> BTreeSet<OsString> {
    let mut s = BTreeSet::new();
    for d in dirs.iter().flatten() {
        if let Ok(rd) = fs::read_dir(d) {
            for e in rd.flatten() {
                s.insert(e.file_name());
            }
        }
    }
    s
}

struct Merger<'a> {
    st: MergeStats,
    /// The old pristine tree and how to read its modes.
    op_root: Option<&'a Path>,
    old_modes: &'a PristineModes,
}

impl Merger<'_> {
    /// `stat` of an entry in the old pristine tree, with its mode from before the tree was sealed.
    fn old_stat(&self, p: Option<PathBuf>) -> Ent {
        let unseal = match (&p, self.op_root) {
            (Some(p), Some(root)) if self.old_modes.sealed => p
                .strip_prefix(root)
                .ok()
                .map(|r| self.old_modes.recorded.get(r).copied()),
            _ => None,
        };
        let mut e = stat(p);
        if let (Some(recorded), Ent::Dir(m) | Ent::File(_, m)) = (unseal, &mut e) {
            *m = recorded.unwrap_or(*m | 0o200);
        }
        e
    }

    /// Whether the old pristine subtree `a` equals the old live subtree `b`.
    fn trees_equal(&self, a: &Path, b: &Path) -> bool {
        let (ea, eb) = (
            self.old_stat(Some(a.to_path_buf())),
            stat(Some(b.to_path_buf())),
        );
        match (&ea, &eb) {
            (Ent::Dir(ma), Ent::Dir(mb)) => {
                if ma != mb {
                    return false;
                }
                names(&[Some(a), Some(b)])
                    .iter()
                    .all(|n| self.trees_equal(&a.join(n), &b.join(n)))
            }
            _ => same(&ea, &eb),
        }
    }

    fn dir(&mut self, op: Option<&Path>, ol: &Path, np: Option<&Path>, out: &Path) -> Result<()> {
        for n in names(&[op, Some(ol), np]) {
            let (cop, col, cnp) = (op.map(|p| p.join(&n)), ol.join(&n), np.map(|p| p.join(&n)));
            let eop = self.old_stat(cop.clone());
            let eol = stat(Some(col.clone()));
            // A file the image never had that is empty with mode 000 is proot's placeholder for a bind
            // target (Selkie binds its own /etc/hostname): it is no local change, and unreadable anyway.
            let eol = if matches!(eop, Ent::None) && is_bind_placeholder(&eol) {
                Ent::None
            } else {
                eol
            };
            let enp = stat(cnp.clone());
            let dst = out.join(&n);
            match (&eol, &enp) {
                (Ent::Dir(mol), Ent::Dir(mnp)) => {
                    fs::create_dir(&dst).context(dst.display())?;
                    let mode = match &eop {
                        Ent::Dir(mop) if mop == mol => *mnp,
                        _ => *mol,
                    };
                    let sub_op = if matches!(eop, Ent::Dir(_)) {
                        cop.as_deref()
                    } else {
                        None
                    };
                    self.dir(sub_op, &col, cnp.as_deref(), &dst)?;
                    fs::set_permissions(&dst, fs::Permissions::from_mode(mode | 0o700))?;
                }
                (Ent::Dir(_), _) => {
                    let unchanged = matches!(eop, Ent::Dir(_))
                        && cop
                            .as_deref()
                            .map(|p| self.trees_equal(p, &col))
                            .unwrap_or(false);
                    if unchanged {
                        copy_ent(&enp, cnp.as_deref().unwrap_or(Path::new("")), &dst)?;
                        self.st.taken_new += 1;
                    } else {
                        copy_tree(&col, &dst)?;
                        self.st.kept_local += 1;
                    }
                }
                (Ent::None, _) => {
                    if matches!(eop, Ent::None) {
                        // new in the image
                        copy_ent(&enp, cnp.as_deref().unwrap_or(Path::new("")), &dst)?;
                        self.st.taken_new += 1;
                    } else {
                        self.st.kept_deleted += 1; // deleted locally: stays deleted
                    }
                }
                _ => {
                    if same(&eol, &eop) {
                        copy_ent(&enp, cnp.as_deref().unwrap_or(Path::new("")), &dst)?;
                        self.st.taken_new += 1;
                    } else {
                        copy_ent(&eol, &col, &dst)?;
                        self.st.kept_local += 1;
                    }
                }
            }
        }
        Ok(())
    }
}

/// Merge into `out` (must not exist). With no old live tree this is a plain copy of `new_pristine`.
pub fn merge(
    old_pristine: Option<&Path>,
    old_live: Option<&Path>,
    new_pristine: &Path,
    out: &Path,
) -> Result<MergeStats> {
    merge_with_modes(
        old_pristine,
        old_live,
        new_pristine,
        out,
        &PristineModes::default(),
    )
}

/// [`merge`], reading the old pristine tree's modes as `old_modes` says.
///
/// # Errors
///
/// When `out` or an entry in it cannot be created.
pub fn merge_with_modes(
    old_pristine: Option<&Path>,
    old_live: Option<&Path>,
    new_pristine: &Path,
    out: &Path,
    old_modes: &PristineModes,
) -> Result<MergeStats> {
    let op = old_pristine.filter(|p| p.is_dir());
    let mut m = Merger {
        st: MergeStats::default(),
        op_root: op,
        old_modes,
    };
    match old_live {
        Some(ol) if ol.is_dir() => {
            fs::create_dir(out).context(out.display())?;
            let np = if new_pristine.is_dir() {
                Some(new_pristine)
            } else {
                None
            };
            m.dir(op, ol, np, out)?;
            let mode = fs::metadata(ol)
                .map(|md| md.mode() & 0o777)
                .unwrap_or(0o755);
            fs::set_permissions(out, fs::Permissions::from_mode(mode | 0o700))?;
        }
        _ => {
            if new_pristine.is_dir() {
                copy_tree(new_pristine, out)?;
            } else {
                fs::create_dir(out)?;
            }
        }
    }
    Ok(m.st)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn container_notice_survives_merge_without_changing_pristine() {
        let d = tempfile::tempdir().unwrap();
        let pristine = d.path().join("pristine");
        fs::create_dir(&pristine).unwrap();
        let live = d.path().join("live");
        merge_for_deployment(
            None,
            None,
            &pristine,
            &live,
            false,
            &PristineModes::default(),
        )
        .unwrap();
        container_notice(&live, false).unwrap();
        let notice = "profile.d/droidc-containers.sh";
        assert_eq!(
            fs::read_to_string(live.join(notice)).unwrap(),
            CONTAINER_NOTICE
        );
        assert!(!pristine.join("profile.d").exists());
        let next = d.path().join("next");
        merge_for_deployment(
            Some(&pristine),
            Some(&live),
            &pristine,
            &next,
            false,
            &PristineModes::default(),
        )
        .unwrap();
        assert_eq!(
            fs::read_to_string(next.join(notice)).unwrap(),
            CONTAINER_NOTICE
        );
        container_notice(&next, true).unwrap();
        assert!(!next.join(notice).exists());
        fs::write(next.join(notice), "local replacement").unwrap();
        for available in [false, true] {
            container_notice(&next, available).unwrap();
            assert_eq!(
                fs::read_to_string(next.join(notice)).unwrap(),
                "local replacement"
            );
        }
    }

    #[test]
    fn container_notice_does_not_follow_symlinks() {
        let d = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let dir = d.path().join("profile.d");
        symlink(outside.path(), &dir).unwrap();
        container_notice(d.path(), false).unwrap();
        container_notice(d.path(), true).unwrap();
        assert_eq!(fs::read_dir(outside.path()).unwrap().count(), 0);
        fs::remove_file(&dir).unwrap();
        fs::create_dir(&dir).unwrap();
        let target = outside.path().join("notice");
        fs::write(&target, CONTAINER_NOTICE).unwrap();
        let path = dir.join("droidc-containers.sh");
        symlink(&target, &path).unwrap();
        for available in [false, true] {
            container_notice(d.path(), available).unwrap();
            assert_eq!(fs::read_link(&path).unwrap(), target);
            assert_eq!(fs::read_to_string(&target).unwrap(), CONTAINER_NOTICE);
        }
    }

    #[test]
    fn available_user_namespaces_need_no_notice() {
        let d = tempfile::tempdir().unwrap();
        container_notice(d.path(), true).unwrap();
        assert_eq!(fs::read_dir(d.path()).unwrap().count(), 0);
    }

    #[test]
    fn deployment_notice_preserves_local_profile_directory_deletion() {
        let d = tempfile::tempdir().unwrap();
        let pristine = d.path().join("pristine");
        fs::create_dir_all(pristine.join("profile.d")).unwrap();
        let live = d.path().join("live");
        fs::create_dir(&live).unwrap();
        let next = d.path().join("next");
        merge_for_deployment(
            Some(&pristine),
            Some(&live),
            &pristine,
            &next,
            false,
            &PristineModes::default(),
        )
        .unwrap();
        assert!(!next.join("profile.d").exists());
    }

    struct T {
        _d: tempfile::TempDir,
        op: PathBuf,
        ol: PathBuf,
        np: PathBuf,
        out: PathBuf,
    }
    fn t() -> T {
        let d = tempfile::tempdir().unwrap();
        let r = d.path().to_path_buf();
        for n in ["op", "ol", "np"] {
            fs::create_dir(r.join(n)).unwrap();
        }
        T {
            op: r.join("op"),
            ol: r.join("ol"),
            np: r.join("np"),
            out: r.join("out"),
            _d: d,
        }
    }
    fn w(root: &Path, p: &str, c: &str, mode: u32) {
        let f = root.join(p);
        fs::create_dir_all(f.parent().unwrap()).unwrap();
        fs::write(&f, c).unwrap();
        fs::set_permissions(&f, fs::Permissions::from_mode(mode)).unwrap();
    }
    fn rd(root: &Path, p: &str) -> Option<String> {
        fs::read_to_string(root.join(p)).ok()
    }

    #[test]
    fn sealed_old_pristine_uses_recorded_modes() {
        let t = t();
        for (tree, c) in [(&t.op, "x"), (&t.ol, "x"), (&t.np, "new")] {
            w(tree, "group", c, 0o664);
            w(tree, "plain", c, 0o644);
            w(tree, "d/f", c, 0o644);
            fs::set_permissions(tree.join("d"), fs::Permissions::from_mode(0o775)).unwrap();
        }
        let recorded = pristine_modes(&t.op);
        assert_eq!(recorded.get(Path::new("group")), Some(&0o664));
        assert_eq!(recorded.get(Path::new("d")), Some(&0o775));
        assert_eq!(recorded.get(Path::new("d/f")), Some(&0o644));
        // seal the old pristine tree, as deploy does
        for (p, m) in [
            ("group", 0o444),
            ("plain", 0o444),
            ("d/f", 0o444),
            ("d", 0o555),
        ] {
            fs::set_permissions(t.op.join(p), fs::Permissions::from_mode(m)).unwrap();
        }
        let run = |modes: &PristineModes| {
            let _ = fs::remove_dir_all(&t.out);
            merge_with_modes(Some(&t.op), Some(&t.ol), &t.np, &t.out, modes).unwrap();
            ["group", "plain", "d/f"].map(|p| rd(&t.out, p).unwrap())
        };
        // modes on disk: every sealed entry looks locally changed
        assert_eq!(run(&PristineModes::default()), ["x", "x", "x"]);
        // recorded modes: all unchanged locally, so all taken from the new image
        let sealed = PristineModes {
            sealed: true,
            recorded,
        };
        assert_eq!(run(&sealed), ["new", "new", "new"]);
        assert_eq!(fs::metadata(t.out.join("d")).unwrap().mode() & 0o777, 0o775);
        // no record: only the owner write bit comes back, so a group-writable file stays local
        let lost = PristineModes {
            sealed: true,
            recorded: BTreeMap::new(),
        };
        assert_eq!(run(&lost), ["x", "new", "new"]);
        for p in ["d", "d/f", "group", "plain"] {
            let mode = if p == "d" { 0o755 } else { 0o644 };
            fs::set_permissions(t.op.join(p), fs::Permissions::from_mode(mode)).unwrap();
        }
    }

    #[test]
    fn pristine_modes_follow_l2s_chains_only() {
        let d = tempfile::tempdir().unwrap();
        let etc = d.path().join("etc");
        w(&etc, ".l2s.f0001.0002", "x", 0o640);
        symlink(etc.join(".l2s.f0001.0002"), etc.join(".l2s.f0001")).unwrap();
        symlink(etc.join(".l2s.f0001"), etc.join("f")).unwrap();
        // a symlinked directory is not entered, an ordinary symlink is no file
        let outside = d.path().join("outside");
        w(&outside, "inner", "x", 0o600);
        symlink(&outside, etc.join("dir-link")).unwrap();
        symlink(outside.join("inner"), etc.join("file-link")).unwrap();
        let modes = pristine_modes(&etc);
        assert_eq!(modes.get(Path::new("f")), Some(&0o640));
        assert!(!modes.contains_key(Path::new("dir-link")));
        assert!(!modes.contains_key(Path::new("dir-link/inner")));
        assert!(!modes.contains_key(Path::new("file-link")));
        assert!(pristine_modes(&d.path().join("missing")).is_empty());
    }

    #[test]
    fn three_way_cases() {
        let t = t();
        // unchanged locally -> new wins
        for r in [&t.op, &t.ol] {
            w(r, "same.conf", "v1", 0o644);
            w(r, "edited.conf", "v1", 0o644);
            w(r, "deleted.conf", "v1", 0o644);
            w(r, "removed-upstream", "v1", 0o644);
            w(r, "sub/x", "v1", 0o644);
        }
        w(&t.ol, "edited.conf", "LOCAL", 0o644);
        w(&t.ol, "added-local", "mine", 0o600);
        fs::remove_file(t.ol.join("deleted.conf")).unwrap();
        w(&t.np, "same.conf", "v2", 0o644);
        w(&t.np, "edited.conf", "v2", 0o644);
        w(&t.np, "deleted.conf", "v2", 0o644);
        w(&t.np, "brand-new", "n", 0o644);
        w(&t.np, "sub/x", "v2", 0o644);
        w(&t.np, "sub/y", "v2y", 0o644);
        let st = merge(Some(&t.op), Some(&t.ol), &t.np, &t.out).unwrap();
        assert_eq!(rd(&t.out, "same.conf").unwrap(), "v2");
        assert_eq!(rd(&t.out, "edited.conf").unwrap(), "LOCAL");
        assert_eq!(rd(&t.out, "deleted.conf"), None);
        assert_eq!(rd(&t.out, "removed-upstream"), None);
        assert_eq!(rd(&t.out, "added-local").unwrap(), "mine");
        assert_eq!(
            fs::metadata(t.out.join("added-local")).unwrap().mode() & 0o777,
            0o600
        );
        assert_eq!(rd(&t.out, "brand-new").unwrap(), "n");
        assert_eq!(rd(&t.out, "sub/x").unwrap(), "v2");
        assert_eq!(rd(&t.out, "sub/y").unwrap(), "v2y");
        assert_eq!(st.kept_deleted, 1);
        assert!(st.kept_local >= 2);
    }

    #[test]
    fn mode_only_change_counts_as_local_edit() {
        let t = t();
        w(&t.op, "f", "x", 0o644);
        w(&t.ol, "f", "x", 0o600);
        w(&t.np, "f", "y", 0o644);
        merge(Some(&t.op), Some(&t.ol), &t.np, &t.out).unwrap();
        assert_eq!(rd(&t.out, "f").unwrap(), "x");
        assert_eq!(fs::metadata(t.out.join("f")).unwrap().mode() & 0o777, 0o600);
    }

    #[test]
    fn symlinks_and_dirs() {
        let t = t();
        symlink("a", t.op.join("l1")).unwrap();
        symlink("a", t.ol.join("l1")).unwrap();
        symlink("b", t.np.join("l1")).unwrap(); // unchanged locally -> new target
        symlink("a", t.op.join("l2")).unwrap();
        symlink("LOCAL", t.ol.join("l2")).unwrap();
        symlink("b", t.np.join("l2")).unwrap(); // local change kept
                                                // directory added locally with content; directory removed upstream but locally modified
        w(&t.ol, "mydir/f", "1", 0o644);
        w(&t.op, "olddir/f", "1", 0o644);
        w(&t.ol, "olddir/f", "1", 0o644);
        w(&t.ol, "olddir/extra", "2", 0o644);
        // directory removed upstream, untouched locally -> gone
        w(&t.op, "cleandir/f", "1", 0o644);
        w(&t.ol, "cleandir/f", "1", 0o644);
        // file replaced by a directory upstream, untouched locally
        w(&t.op, "f2d", "x", 0o644);
        w(&t.ol, "f2d", "x", 0o644);
        w(&t.np, "f2d/inner", "i", 0o644);
        // symlink-to-file locally changed to a regular file
        merge(Some(&t.op), Some(&t.ol), &t.np, &t.out).unwrap();
        assert_eq!(fs::read_link(t.out.join("l1")).unwrap(), PathBuf::from("b"));
        assert_eq!(
            fs::read_link(t.out.join("l2")).unwrap(),
            PathBuf::from("LOCAL")
        );
        assert_eq!(rd(&t.out, "mydir/f").unwrap(), "1");
        assert_eq!(rd(&t.out, "olddir/extra").unwrap(), "2");
        assert_eq!(rd(&t.out, "olddir/f").unwrap(), "1");
        assert!(!t.out.join("cleandir").exists());
        assert_eq!(rd(&t.out, "f2d/inner").unwrap(), "i");
    }

    #[test]
    fn proot_bind_placeholder_is_not_a_local_file() {
        let t = t();
        w(&t.op, "keep", "k", 0o644);
        w(&t.ol, "keep", "k", 0o644);
        // proot's placeholder for a bind target the image lacks: empty, mode 000, unreadable
        w(&t.ol, "hostname", "", 0o000);
        let st = merge(Some(&t.op), Some(&t.ol), &t.np, &t.out).unwrap();
        assert!(!t.out.join("hostname").exists());
        assert_eq!(st.kept_local, 0);
        // a new image that ships the file gets its own
        let t = super::tests::t();
        w(&t.ol, "hostname", "", 0o000);
        w(&t.np, "hostname", "img\n", 0o644);
        merge(Some(&t.op), Some(&t.ol), &t.np, &t.out).unwrap();
        assert_eq!(rd(&t.out, "hostname").unwrap(), "img\n");
    }

    #[test]
    fn first_deployment_is_plain_copy() {
        let t = t();
        w(&t.np, "a/b", "x", 0o640);
        symlink("a/b", t.np.join("lnk")).unwrap();
        let st = merge(None, None, &t.np, &t.out).unwrap();
        assert_eq!(rd(&t.out, "a/b").unwrap(), "x");
        assert_eq!(
            fs::metadata(t.out.join("a/b")).unwrap().mode() & 0o777,
            0o640
        );
        assert_eq!(
            fs::read_link(t.out.join("lnk")).unwrap(),
            PathBuf::from("a/b")
        );
        assert_eq!(st, MergeStats::default());
    }

    #[test]
    fn dir_mode_follows_local_only_if_changed() {
        let t = t();
        for r in [&t.op, &t.ol, &t.np] {
            fs::create_dir(r.join("d")).unwrap();
        }
        fs::set_permissions(t.op.join("d"), fs::Permissions::from_mode(0o755)).unwrap();
        fs::set_permissions(t.ol.join("d"), fs::Permissions::from_mode(0o755)).unwrap();
        fs::set_permissions(t.np.join("d"), fs::Permissions::from_mode(0o750)).unwrap();
        merge(Some(&t.op), Some(&t.ol), &t.np, &t.out).unwrap();
        assert_eq!(fs::metadata(t.out.join("d")).unwrap().mode() & 0o777, 0o750);
    }
}
