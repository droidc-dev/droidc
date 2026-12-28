//! The library preloaded into real programs: on its own, where it must change nothing, and under
//! the direct launcher, where the calls it replaces must reach the launcher without a trap.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;

fn workspace() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

/// The cdylib, built once.
fn hook() -> &'static Path {
    static LIB: OnceLock<PathBuf> = OnceLock::new();
    LIB.get_or_init(|| {
        let status = Command::new(env!("CARGO"))
            .args(["build", "-p", "guesthook"])
            .current_dir(workspace())
            .status()
            .expect("cargo build");
        assert!(status.success(), "cargo build -p guesthook");
        let target = std::env::var_os("CARGO_TARGET_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| workspace().join("target"));
        fs::canonicalize(target.join("debug/libguesthook.so")).expect("libguesthook.so")
    })
}

fn launcher() -> &'static Path {
    static BIN: OnceLock<PathBuf> = OnceLock::new();
    BIN.get_or_init(|| {
        if let Some(path) = std::env::var_os("DROIDC_LAUNCH_BIN") {
            return PathBuf::from(path);
        }
        let out = Command::new(workspace().join("scripts/build-launch.sh"))
            .output()
            .expect("build-launch.sh");
        assert!(
            out.status.success(),
            "build-launch.sh: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        PathBuf::from(String::from_utf8(out.stdout).unwrap().trim())
    })
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

fn counts(stats: &Path) -> Vec<usize> {
    fs::read_to_string(stats)
        .unwrap_or_default()
        .lines()
        .filter_map(|l| {
            l.strip_prefix("guesthook: ")?
                .split(' ')
                .next()?
                .parse()
                .ok()
        })
        .collect()
}

#[test]
fn on_its_own_it_changes_nothing() {
    let dir = std::env::temp_dir().join(format!("guesthook-alone-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("file"), "contents\n").unwrap();
    std::os::unix::fs::symlink("file", dir.join("link")).unwrap();
    let script = format!(
        "cat {d}/link && readlink {d}/link && stat -c '%F %s' {d}/file {d}/link && test -r {d}/file && id -u && cat {d}/missing",
        d = dir.display()
    );
    let run = |preload: bool| {
        let mut cmd = Command::new("sh");
        cmd.args(["-c", &script]);
        if preload {
            cmd.env("LD_PRELOAD", hook())
                .env("DROIDC_GUESTHOOK_STATS", dir.join("stats"));
        }
        cmd.output().unwrap()
    };
    let (plain, hooked) = (run(false), run(true));
    assert_eq!(text(&hooked.stdout), text(&plain.stdout));
    assert_eq!(hooked.status.code(), plain.status.code());
    assert!(
        text(&plain.stdout).starts_with("contents\nfile\nregular file 9\nsymbolic link 4\n"),
        "{}",
        text(&plain.stdout)
    );
    assert!(
        text(&hooked.stderr).contains("No such file or directory"),
        "errno survives: {}",
        text(&hooked.stderr)
    );
    // Loaded into the shell and each program it ran, and not one call went anywhere but libc and
    // the kernel.
    let counts = counts(&dir.join("stats"));
    assert!(counts.len() >= 5, "{counts:?}");
    assert!(counts.iter().all(|&n| n == 0), "{counts:?}");
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn under_the_launcher_its_calls_skip_the_trap() {
    let dir = std::env::temp_dir().join(format!("guesthook-launched-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("file"), "bound\n").unwrap();
    std::os::unix::fs::symlink("/mnt/guesthook/file", dir.join("absolute")).unwrap();
    // The tree is this machine's own, with one bind: /mnt/guesthook exists only for the guest, so
    // every answer below needed the launcher's path mapping.
    let run = |hooked: bool, script: &str| {
        let mut cmd = Command::new(launcher());
        cmd.args(["-r", "/", "-0", "-b"])
            .arg(format!("{}:/mnt/guesthook", dir.display()));
        if hooked {
            cmd.arg("--hook").arg(hook());
        }
        cmd.args(["--", "/bin/sh", "-c", script])
            .env("DROIDC_GUESTHOOK_STATS", "/mnt/guesthook/stats");
        let out = cmd.output().unwrap();
        assert!(
            out.status.success(),
            "{script}: {}\n{}",
            out.status,
            text(&out.stderr)
        );
        text(&out.stdout)
    };
    let script = "cat /mnt/guesthook/absolute && readlink /mnt/guesthook/absolute && stat -c '%F %u' /mnt/guesthook/file && test -r /mnt/guesthook/file && id -u";
    let plain = run(false, script);
    assert_eq!(plain, "bound\n/mnt/guesthook/file\nregular file 0\n0\n");
    assert!(!dir.join("stats").exists(), "not loaded unless asked for");
    let hooked = run(true, script);
    assert_eq!(
        hooked, plain,
        "the short cut and the trap give the same answers"
    );
    // One line per process that exited normally: the shell and each program it ran.
    let counts = counts(&dir.join("stats"));
    assert!(counts.len() >= 4, "{counts:?}");
    assert!(counts.iter().sum::<usize>() >= 8, "{counts:?}");

    // The launcher puts the library first in LD_PRELOAD for glibc programs, once.
    let env = run(true, "echo $LD_PRELOAD; sh -c 'echo $LD_PRELOAD'");
    let hook = hook().to_str().unwrap();
    assert_eq!(env, format!("{hook}\n{hook}\n"));

    // A tree that has no file there gets no preload, and so no complaint from its loader: a
    // sandbox with another root keeps the launcher's options.
    let out = Command::new(launcher())
        .args(["-r", "/", "--hook", "/mnt/guesthook/absent.so", "--"])
        .args(["/bin/sh", "-c", "echo \"[$LD_PRELOAD]\"; ls / >/dev/null"])
        .output()
        .unwrap();
    assert_eq!(
        (text(&out.stdout).as_str(), text(&out.stderr).as_str()),
        ("[]\n", "")
    );
    fs::remove_dir_all(dir).unwrap();
}
