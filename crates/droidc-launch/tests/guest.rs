//! Real programs run through the freestanding launcher.
//!
//! The guest is a small rootfs assembled from this machine's own shell and tools, with the layout a
//! bootc image has (`/bin` a link into `/usr`, absolute links inside it). Each scenario runs twice
//! over: as it is, and under filters that allow what Android's app seccomp policy allows and trap the
//! rest, one per Android release (`tests/allowlists`, written by `tools/bionic-allowlist.py` and
//! `tools/seccomp-policy-so.py`).
//!
//! The guest also runs this test binary itself (`/probe`), for the cases a shell cannot make: calls
//! with signals blocked, a SIGSYS handler of the guest's own, the old x86-64 calls by number.

use std::collections::HashSet;
use std::ffi::CString;
use std::fs;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::OnceLock;

/// A host directory whose socket paths do not fit in a `sockaddr_un`; app storage paths are like that.
const LONG: &str = "a-directory-name-long-enough-that-no-socket-address-could-hold-a-path-below-it-as-on-a-phone-0123456789";

const ARCH: &str = if cfg!(target_arch = "aarch64") {
    "arm64"
} else {
    "x86_64"
};

/// The freestanding launcher, built once.
fn launcher() -> &'static Path {
    static BIN: OnceLock<PathBuf> = OnceLock::new();
    BIN.get_or_init(|| {
        if let Some(path) = std::env::var_os("DROIDC_LAUNCH_BIN") {
            return PathBuf::from(path);
        }
        let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../scripts/build-launch.sh");
        let out = Command::new(&script)
            .output()
            .expect("run scripts/build-launch.sh");
        assert!(
            out.status.success(),
            "build-launch.sh: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        PathBuf::from(String::from_utf8(out.stdout).unwrap().trim())
    })
}

/// Copies a host path into the rootfs the way it is on the host: links stay links (absolute ones
/// too), and what they lead to comes along.
fn import(root: &Path, path: &Path, seen: &mut HashSet<PathBuf>) {
    let mut cur = PathBuf::from("/");
    let mut parts = path
        .components()
        .filter(|c| matches!(c, Component::Normal(_)));
    while let Some(part) = parts.next() {
        cur.push(part);
        let dest = root.join(cur.strip_prefix("/").unwrap());
        let meta = fs::symlink_metadata(&cur).unwrap_or_else(|e| panic!("{}: {e}", cur.display()));
        if meta.file_type().is_symlink() {
            let target = fs::read_link(&cur).unwrap();
            if fs::symlink_metadata(&dest).is_err() {
                symlink(&target, &dest).unwrap();
            }
            let mut next = if target.is_absolute() {
                target
            } else {
                cur.parent().unwrap().join(target)
            };
            next.extend(parts);
            let mut clean = PathBuf::from("/");
            for c in next.components() {
                match c {
                    Component::ParentDir => drop(clean.pop()),
                    Component::Normal(n) => clean.push(n),
                    _ => {}
                }
            }
            return import(root, &clean, seen);
        } else if meta.is_dir() {
            fs::create_dir_all(&dest).unwrap();
        } else if seen.insert(cur.clone()) {
            fs::copy(&cur, &dest).unwrap();
        }
    }
}

/// A program and the libraries and loader it names.
fn import_program(root: &Path, program: &Path, seen: &mut HashSet<PathBuf>) {
    import(root, program, seen);
    let out = Command::new("ldd").arg(program).output().expect("ldd");
    for word in String::from_utf8_lossy(&out.stdout).split_whitespace() {
        if word.starts_with('/') {
            import(root, Path::new(word), seen);
        }
    }
}

fn which(name: &str) -> PathBuf {
    for dir in ["/usr/bin", "/bin", "/usr/sbin", "/sbin"] {
        let p = Path::new(dir).join(name);
        if p.exists() {
            return p;
        }
    }
    panic!("{name} is not installed");
}

struct Guest {
    dir: PathBuf,
}

/// The rootfs, built once for the whole run.
fn guest() -> &'static Guest {
    static GUEST: OnceLock<Guest> = OnceLock::new();
    GUEST.get_or_init(|| {
        let dir = std::env::temp_dir().join(format!("droidc-launch-guest-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let root = dir.join("rootfs");
        for d in ["usr/bin", "etc", "tmp", "proc", "dev", "mnt", "var/home"] {
            fs::create_dir_all(root.join(d)).unwrap();
        }
        // The merged-/usr links a bootc image has, whatever this machine has.
        for (link, target) in [
            ("bin", "usr/bin"),
            ("sbin", "usr/bin"),
            ("home", "var/home"),
        ] {
            let _ = symlink(target, root.join(link));
        }
        let mut seen = HashSet::new();
        for tool in [
            "sh", "cat", "ls", "readlink", "env", "true", "sort", "id", "stat", "ln", "mv", "rm",
            "mkdir", "pwd", "chown", "seq", "tail", "test", "touch", "chmod", "echo",
        ] {
            let host = which(tool);
            import_program(&root, &host, &mut seen);
            // Under the name the guest's PATH finds it by, too.
            let name = root.join("usr/bin").join(tool);
            if fs::symlink_metadata(&name).is_err() {
                symlink(&host, &name).unwrap();
            }
        }
        let probe = std::env::current_exe().unwrap();
        import_program(&root, &probe, &mut seen);
        fs::copy(&probe, root.join("probe")).unwrap();
        fs::write(root.join("marker"), "inside the guest\n").unwrap();
        symlink("/marker", root.join("etc/absolute")).unwrap(); // a guest path, not the host's /marker
        symlink("../marker", root.join("etc/relative")).unwrap();
        fs::write(
            root.join("usr/bin/script"),
            "#!/bin/sh\necho \"script $0 $*\"\n",
        )
        .unwrap();
        fs::write(
            root.join("usr/bin/via-env"),
            "#!/usr/bin/env sh\necho \"via env $1\"\n",
        )
        .unwrap();
        fs::write(root.join("usr/bin/plain"), "echo no interpreter line\n").unwrap();
        for s in ["script", "via-env", "plain"] {
            fs::set_permissions(
                root.join("usr/bin").join(s),
                fs::Permissions::from_mode(0o755),
            )
            .unwrap();
        }
        fs::write(root.join("etc/passwd"), "root:x:0:0:root:/root:/bin/sh\n").unwrap();
        fs::write(root.join("etc/group"), "root:x:0:\n").unwrap();
        // A link2symlink chain as proot leaves it: name -> intermediate -> data file with the count.
        let (inter, data) = (
            root.join("etc/.l2s.linked0001"),
            root.join("etc/.l2s.linked0001.0002"),
        );
        fs::write(&data, "linked\n").unwrap();
        symlink(&data, &inter).unwrap();
        symlink(&inter, root.join("etc/linked")).unwrap();
        symlink(&inter, root.join("etc/linked-too")).unwrap();
        fs::create_dir_all(dir.join("shared")).unwrap();
        let _ = symlink(".", dir.join("via"));
        fs::create_dir_all(dir.join(LONG)).unwrap();
        Guest { dir }
    })
}

/// How a scenario is run: plainly, or under one Android release's app filter.
#[derive(Clone, Copy, Debug)]
enum Under {
    Nothing,
    Android(&'static str),
}

fn every_filter() -> Vec<Under> {
    let mut all = vec![Under::Nothing];
    for release in ["14", "15", "16", "17"] {
        let list = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join(format!("tests/allowlists/android-{release}-{ARCH}.txt"));
        if list.exists() {
            all.push(Under::Android(release));
        }
    }
    assert!(all.len() >= 4, "the allowlists for {ARCH} are missing");
    all
}

/// The filter Android gives an app: allow the listed calls, trap every other one.
fn android_filter(release: &str) -> Vec<libc::sock_filter> {
    let list = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join(format!("tests/allowlists/android-{release}-{ARCH}.txt"));
    let text = fs::read_to_string(list).unwrap();
    let insn = |code: u32, jt: u8, jf: u8, k: u32| libc::sock_filter {
        code: code as u16,
        jt,
        jf,
        k,
    };
    let mut prog = vec![insn(libc::BPF_LD | libc::BPF_W | libc::BPF_ABS, 0, 0, 0)];
    for nr in text
        .lines()
        .filter_map(|l| l.split_whitespace().next()?.parse::<u32>().ok())
    {
        prog.push(insn(libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K, 0, 1, nr));
        prog.push(insn(
            libc::BPF_RET | libc::BPF_K,
            0,
            0,
            libc::SECCOMP_RET_ALLOW,
        ));
    }
    prog.push(insn(
        libc::BPF_RET | libc::BPF_K,
        0,
        0,
        libc::SECCOMP_RET_TRAP,
    ));
    prog
}

struct Run<'a> {
    under: Under,
    options: &'a [&'a str],
    env: &'a [(&'a str, &'a str)],
}

impl Run<'_> {
    fn output(&self, program: &[&str]) -> Output {
        let g = guest();
        let mut cmd = Command::new(launcher());
        cmd.args([
            "-r",
            // Through a symlink, as Android's app directory and droidc's `current` are.
            g.dir.join("via/rootfs").to_str().unwrap(),
            "-b",
            "/proc",
            "-b",
            "/dev",
        ]);
        cmd.args([
            "-b",
            &format!("{}:/mnt/shared", g.dir.join("via/shared").display()),
            "-b",
            &format!("{}:/mnt/long", g.dir.join(LONG).display()),
        ]);
        cmd.args(self.options)
            .arg("--trace")
            .arg("--")
            .args(program);
        cmd.env_clear()
            .env("PATH", "/usr/bin")
            .envs(self.env.iter().copied());
        if let Under::Android(release) = self.under {
            let prog = android_filter(release);
            // SAFETY: only async-signal-safe calls between fork and exec.
            unsafe {
                cmd.pre_exec(move || {
                    let fprog = libc::sock_fprog {
                        len: prog.len() as u16,
                        filter: prog.as_ptr() as *mut _,
                    };
                    if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0
                        || libc::prctl(
                            libc::PR_SET_SECCOMP,
                            libc::SECCOMP_MODE_FILTER,
                            &fprog as *const _,
                        ) != 0
                    {
                        return Err(std::io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
        }
        cmd.output().expect("run the launcher")
    }

    /// Standard output of a guest shell script that must succeed.
    fn sh(&self, script: &str) -> String {
        let out = self.output(&["/bin/sh", "-c", script]);
        let (stdout, stderr) = (
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr),
        );
        assert!(
            out.status.success(),
            "{:?}: `{script}` ended with {}\nstdout: {stdout}\nstderr: {stderr}",
            self.under,
            out.status
        );
        stdout.into_owned()
    }

    fn probe(&self, what: &str) -> String {
        let out = Run {
            under: self.under,
            options: self.options,
            env: &[("DROIDC_LAUNCH_PROBE", what)],
        }
        .output(&[
            "/probe",
            "--exact",
            "probe",
            "--nocapture",
            "--test-threads=1",
        ]);
        let (stdout, stderr) = (
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr),
        );
        assert!(
            out.status.success(),
            "{:?}: probe {what} ended with {}\nstdout: {stdout}\nstderr: {stderr}",
            self.under,
            out.status
        );
        // The harness prints "test probe ... " first, without a newline.
        stdout
            .lines()
            .filter_map(|l| Some(l.split_once("probe: ")?.1))
            .collect::<Vec<_>>()
            .join("\n")
    }
}

fn each(test: impl Fn(Run)) {
    for under in every_filter() {
        test(Run {
            under,
            options: &[],
            env: &[],
        });
    }
}

#[test]
fn the_guest_sees_its_own_tree() {
    each(|run| {
        assert_eq!(run.sh("cat /marker"), "inside the guest\n");
        let names = run.sh("ls /");
        for name in ["bin", "etc", "marker", "usr"] {
            assert!(names.lines().any(|l| l == name), "{names}");
        }
        assert!(
            !names.contains("rootfs"),
            "the host's side shows through: {names}"
        );
        assert_eq!(
            run.sh("cd /usr/bin && pwd && cd /bin && pwd -P"),
            "/usr/bin\n/usr/bin\n"
        );
    });
}

#[test]
fn links_lead_where_the_guest_means() {
    each(|run| {
        // The kernel alone would open the host's /marker for the absolute link.
        assert_eq!(
            run.sh("cat /etc/absolute /etc/relative"),
            "inside the guest\ninside the guest\n"
        );
        assert_eq!(run.sh("readlink /etc/absolute"), "/marker\n");
        assert_eq!(
            run.sh("ln -s /etc/absolute /tmp/chain-$$ && cat /tmp/chain-$$ && rm /tmp/chain-$$"),
            "inside the guest\n"
        );
    });
}

#[test]
fn binds_lie_over_the_tree() {
    each(|run| {
        let tag = format!("{:?}", run.under).replace(['(', ')', '"'], "");
        run.sh(&format!("echo from the guest > /mnt/shared/{tag} && mkdir -p /mnt/shared/d-{tag}/e && mv /mnt/shared/d-{tag}/e /mnt/shared/d-{tag}/f"));
        assert_eq!(
            fs::read_to_string(guest().dir.join("shared").join(&tag)).unwrap(),
            "from the guest\n"
        );
        assert!(guest().dir.join(format!("shared/d-{tag}/f")).is_dir());
        // /home is a link to /var/home in the image; a bind named through it lands on the target.
        let home = Run {
            under: run.under,
            options: &[
                "-b",
                &format!("{}:/home/user", guest().dir.join("shared").display()),
                "-w",
                "/home/user",
            ],
            env: &[],
        };
        assert_eq!(
            home.sh(&format!(
                "pwd; cat /var/home/user/{tag}; readlink /proc/self/cwd"
            )),
            "/var/home/user\nfrom the guest\n/var/home/user\n"
        );
    });
}

#[test]
fn programs_start_programs() {
    each(|run| {
        assert_eq!(
            run.sh("script a b; via-env c; plain; /usr/bin/env sh -c 'echo nested'"),
            "script /usr/bin/script a b\nvia env c\nno interpreter line\nnested\n"
        );
        assert_eq!(
            // The shell's own name first: bash runs the last command of `-c` in its own process.
            run.sh("cat /proc/$$/comm; readlink /proc/self/exe"),
            format!(
                "sh\n{}\n",
                fs::canonicalize(which("readlink")).unwrap().display()
            )
        );
        assert_eq!(
            run.sh("missing 2>/dev/null; echo $?; /marker 2>/dev/null; echo $?; (exit 7); echo $?"),
            "127\n126\n7\n"
        );
        assert_eq!(
            // Not `sort -R`: some distributions' sort loads libcrypto for it at run time, which the
            // tree made here from each tool's link-time libraries does not hold.
            run.sh("seq 1 20000 | sort -r | sort -n | tail -1"),
            "20000\n"
        );
        // The launcher's own name and options are not what the guest's command line shows.
        let cmdline = run.sh("cat /proc/self/cmdline");
        assert!(
            cmdline.starts_with("cat\0/proc/self/cmdline\0"),
            "{cmdline:?}"
        );
        assert!(!cmdline.contains("rootfs"), "{cmdline:?}");
    });
}

#[test]
fn a_script_is_run_by_its_interpreter() {
    each(|run| {
        let out = run.output(&["/usr/bin/script", "x"]);
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            "script /usr/bin/script x\n"
        );
        let out = run.output(&["script", "found on PATH"]);
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            "script /usr/bin/script found on PATH\n"
        );
        let out = run.output(&["/nowhere"]);
        assert_eq!(out.status.code(), Some(127));
        assert!(String::from_utf8_lossy(&out.stderr).contains("/nowhere: no such file"));
    });
}

#[test]
fn the_guest_is_who_it_was_told() {
    for under in every_filter() {
        let root = Run {
            under,
            options: &["-0"],
            env: &[],
        };
        assert_eq!(
            root.sh("id -u; id -g; stat -c %u:%g /marker"),
            "0\n0\n0:0\n"
        );
        // A package script's chown: fine for root, and the guest believes it is.
        root.sh("touch /tmp/owned-$$ && chown 12:34 /tmp/owned-$$ && rm /tmp/owned-$$");
        let user = Run {
            under,
            options: &["-i", "1000:1001"],
            env: &[],
        };
        assert_eq!(
            user.sh("id -u; id -g; stat -c %u:%g /marker"),
            "1000\n1001\n1000:1001\n"
        );
        assert_eq!(user.probe("identity"), "1000 1000 1000 1001 1001 1001");
    }
}

#[test]
fn a_link2symlink_name_is_a_regular_file() {
    for under in every_filter() {
        let run = Run {
            under,
            options: &["--link2symlink"],
            env: &[],
        };
        assert_eq!(run.sh("cat /etc/linked; stat -c '%F %h' /etc/linked-too; test -L /etc/linked || echo not a link"), "linked\nregular file 2\nnot a link\n");
        assert!(run
            .output(&["/bin/sh", "-c", "readlink /etc/linked"])
            .stdout
            .is_empty());
    }
}

#[test]
fn relative_paths_stay_in_the_guest_when_the_tree_is_reached_by_a_symlink() {
    // The kernel names a working directory by its real path; the launcher must know the tree and
    // its binds by the same, or a relative path is taken for one outside the guest and an absolute
    // link under it leads into the host.
    each(|run| {
        assert_eq!(
            run.sh(
                "cd /tmp && ln -sf /etc/group rel.$$ && cat rel.$$ && rm rel.$$ && pwd -P; \
                 cd /mnt/shared && pwd -P && ln -sf /etc/group rel.$$ && cat rel.$$ && rm rel.$$"
            ),
            "root:x:0:\n/tmp\n/mnt/shared\nroot:x:0:\n"
        );
    });
}

#[test]
fn programs_started_with_many_long_options_stay_in_the_guest() {
    // The options a launcher hands to the next go in one argument. Selkie binds some eighty paths,
    // which makes that argument many times a path's length; a launcher that took it for an empty
    // one would start the next program with no root at all, in the host's tree.
    let g = guest();
    let binds: Vec<String> = (0..60)
        .flat_map(|i| {
            [
                "-b".to_string(),
                format!(
                    "{}:/mnt/{}/{i}",
                    g.dir.join("via/shared").display(),
                    "n".repeat(120)
                ),
            ]
        })
        .collect();
    let options: Vec<&str> = binds.iter().map(String::as_str).collect();
    for under in every_filter() {
        let run = Run {
            under,
            options: &options,
            env: &[],
        };
        // /etc/group is the guest's own, and a program two launchers deep reads it.
        assert_eq!(
            run.sh("cat /etc/group; /usr/bin/env sh -c 'cat /etc/group'"),
            "root:x:0:\nroot:x:0:\n"
        );
    }
}

#[test]
fn a_bind_that_holds_the_root_does_not_name_it() {
    // droidc binds a container's state directory (/run/droidc/root), and the deployment is in it. A
    // guest in `/` is in `/`, not in the deployment below that bind: from there `mnt/shared` would
    // be the deployment's own directory, under the bind, and rpm would unpack a package's /var into
    // the image's.
    let g = guest();
    let state = format!("{}:/run/state", g.dir.join("via").display());
    for under in every_filter() {
        let run = Run {
            under,
            options: &["-b", &state],
            env: &[],
        };
        assert_eq!(
            run.sh("cd / && /usr/bin/pwd -P && echo x > mnt/shared/below && cat /mnt/shared/below && rm mnt/shared/below && ls /run/state/rootfs/mnt"),
            "/\nx\n"
        );
        assert_eq!(run.sh("cd /mnt/shared && /usr/bin/pwd -P"), "/mnt/shared\n");
    }
}

#[test]
fn a_bind_over_the_root_replaces_it() {
    // droidc's bubblewrap stand-in starts `--bind / /`, which Flatpak's install triggers use, as an
    // empty root of the sandbox's own with the guest's tree bound over it.
    let g = guest();
    let empty = g.dir.join("empty");
    fs::create_dir_all(&empty).unwrap();
    let rootfs = format!("{}:/", g.dir.join("via/rootfs").display());
    for under in every_filter() {
        let run = Run {
            under,
            options: &["-r", empty.to_str().unwrap(), "-b", &rootfs],
            env: &[],
        };
        assert_eq!(
            run.sh("cat /marker; script; cd / && /usr/bin/pwd -P; ls /mnt/shared >/dev/null && echo bound"),
            "inside the guest\nscript /usr/bin/script \n/\nbound\n"
        );
    }
}

#[test]
fn hard_links_are_made_as_proot_makes_them() {
    // Android refuses link(2) to an app, so under --link2symlink a hard link is a chain of symlinks
    // that reads as one file with two names. Here the kernel would allow the real thing; the
    // launcher makes the chain all the same, as proot does, so that one tree is one or the other.
    for under in every_filter() {
        let run = Run {
            under,
            options: &["--link2symlink"],
            env: &[],
        };
        let script = "set -e; d=/tmp/hl.$$; mkdir -p $d/sub; echo hard > $d/a; \
            ln $d/a $d/sub/b; ln $d/sub/b $d/c; \
            stat -c '%F %h' $d/a $d/sub/b $d/c; \
            test \"$(stat -c %i $d/a)\" = \"$(stat -c %i $d/c)\" && echo one file; \
            test -L $d/a || echo not a link; \
            echo more >> $d/c; cat $d/a; \
            rm $d/a; stat -c %h $d/c; \
            echo other > $d/o; mv $d/o $d/sub/b; stat -c %h $d/c; cat $d/sub/b; \
            rm $d/c; set -- $d/.l2s.*; test -e \"$1\" || echo nothing left behind; \
            rm -r $d";
        assert_eq!(
            run.sh(script),
            "regular file 3\nregular file 3\nregular file 3\none file\nnot a link\nhard\nmore\n2\n1\nother\nnothing left behind\n"
        );
    }
}

#[test]
fn calls_made_with_signals_blocked_survive() {
    // A trapped call made while SIGSYS is blocked kills the process; libc blocks every signal around
    // fork, and GNU sort blocks its own around unlink.
    each(|run| {
        assert_eq!(
            run.probe("blocked"),
            "opened with every signal blocked\nopened inside a handler that masks every signal"
        );
    });
}

#[test]
fn the_guests_own_sigsys_handler_still_runs() {
    for under in every_filter() {
        let Under::Android(_) = under else { continue }; // nothing traps the call otherwise
        let run = Run {
            under,
            options: &[],
            env: &[],
        };
        // What a sandboxed program expects: its handler sees the call the outer filter refused.
        assert_eq!(
            run.probe("sigsys"),
            format!("handler saw call {}\ncall returned -7", libc::SYS_mount)
        );
    }
}

#[test]
fn threads_and_children_share_the_launcher() {
    each(|run| {
        assert_eq!(run.probe("threads"), "8 threads resolved 16000 paths");
        assert_eq!(run.probe("spawn"), "child said: inside the guest");
        assert_eq!(
            run.probe("smallstack"),
            "on a small signal stack, child said: inside the guest; 200 arguments echoed"
        );
        assert_eq!(
            run.probe("sockets"),
            "accepted on a guest path\naccepted on a long host path"
        );
    });
}

#[test]
fn calls_by_number_are_answered() {
    each(|run| {
        let got = run.probe("numbers");
        assert!(got.ends_with("all answered"), "{:?}: {got}", run.under);
    });
}

fn say(text: impl std::fmt::Display) {
    println!("probe: {text}");
}

fn c(path: &str) -> CString {
    CString::new(path).unwrap()
}

static SAW: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(-1);

extern "C" fn on_sigsys(_: libc::c_int, info: *mut libc::siginfo_t, uc: *mut libc::c_void) {
    // SAFETY: the kernel's siginfo for SIGSYS keeps the call number 24 bytes in; the context is this
    // thread's.
    unsafe {
        SAW.store(
            i64::from(*(info as *const i32).add(6)),
            std::sync::atomic::Ordering::SeqCst,
        );
        let uc = uc as *mut libc::ucontext_t;
        #[cfg(target_arch = "x86_64")]
        {
            (*uc).uc_mcontext.gregs[libc::REG_RAX as usize] = -7;
        }
        #[cfg(target_arch = "aarch64")]
        {
            (*uc).uc_mcontext.regs[0] = -7i64 as u64;
        }
    }
}

extern "C" fn on_usr1(_: libc::c_int) {
    // SAFETY: open and close are async-signal-safe.
    unsafe {
        let fd = libc::open(c"/marker".as_ptr(), libc::O_RDONLY);
        SAW.store(i64::from(fd >= 0), std::sync::atomic::Ordering::SeqCst);
        libc::close(fd);
    }
}

/// Runs inside the guest, as `/probe --exact probe`. Outside it there is nothing to do.
#[test]
fn probe() {
    let Ok(what) = std::env::var("DROIDC_LAUNCH_PROBE") else {
        return;
    };
    // SAFETY: plain libc calls on this process's own descriptors and buffers.
    unsafe {
        match what.as_str() {
            "identity" => {
                let (mut r, mut e, mut s) = (9, 9, 9);
                let (mut rg, mut eg, mut sg) = (9, 9, 9);
                libc::getresuid(&mut r, &mut e, &mut s);
                libc::getresgid(&mut rg, &mut eg, &mut sg);
                say(format!("{r} {e} {s} {rg} {eg} {sg}"));
            }
            "blocked" => {
                let mut all: libc::sigset_t = std::mem::zeroed();
                libc::sigfillset(&mut all);
                libc::pthread_sigmask(libc::SIG_SETMASK, &all, std::ptr::null_mut());
                let fd = libc::open(c"/etc/absolute".as_ptr(), libc::O_RDONLY);
                assert!(fd >= 0);
                say("opened with every signal blocked");
                libc::sigemptyset(&mut all);
                libc::pthread_sigmask(libc::SIG_SETMASK, &all, std::ptr::null_mut());
                let mut act: libc::sigaction = std::mem::zeroed();
                act.sa_sigaction = on_usr1 as *const () as usize;
                libc::sigfillset(&mut act.sa_mask);
                assert_eq!(
                    libc::sigaction(libc::SIGUSR1, &act, std::ptr::null_mut()),
                    0
                );
                libc::raise(libc::SIGUSR1);
                assert_eq!(SAW.load(std::sync::atomic::Ordering::SeqCst), 1);
                say("opened inside a handler that masks every signal");
            }
            "sigsys" => {
                let mut act: libc::sigaction = std::mem::zeroed();
                act.sa_sigaction = on_sigsys as *const () as usize;
                act.sa_flags = libc::SA_SIGINFO;
                libc::sigfillset(&mut act.sa_mask);
                assert_eq!(libc::sigaction(libc::SIGSYS, &act, std::ptr::null_mut()), 0);
                let mut back: libc::sigaction = std::mem::zeroed();
                libc::sigaction(libc::SIGSYS, std::ptr::null(), &mut back);
                assert_eq!(
                    back.sa_sigaction, act.sa_sigaction,
                    "the guest reads back its own handler"
                );
                let r = raw(libc::SYS_mount, [0; 6]);
                say(format!(
                    "handler saw call {}",
                    SAW.load(std::sync::atomic::Ordering::SeqCst)
                ));
                say(format!("call returned {r}"));
            }
            "threads" => {
                let threads: Vec<_> = (0..8)
                    .map(|_| {
                        std::thread::spawn(|| {
                            (0..2000)
                                .filter(|i| {
                                    fs::metadata(if i % 2 == 0 {
                                        "/etc/absolute"
                                    } else {
                                        "/bin/sh"
                                    })
                                    .is_ok()
                                })
                                .count()
                        })
                    })
                    .collect();
                let total: usize = threads.into_iter().map(|t| t.join().unwrap()).sum();
                say(format!("8 threads resolved {total} paths"));
            }
            "spawn" => {
                let out = Command::new("cat").arg("/etc/relative").output().unwrap();
                say(format!(
                    "child said: {}",
                    String::from_utf8_lossy(&out.stdout).trim()
                ));
            }
            "smallstack" => {
                // An alternate signal stack with room for the kernel's signal frame and 2 KB more.
                // The launcher's handler runs there (it must: Go's goroutine stacks are smaller
                // still), so everything it does, starting a program included, has to fit. Rust
                // programs have one of 8 KB, of which the frame takes about half on a machine
                // with AVX-512.
                // The frame is measured, not read from AT_MINSIGSTKSZ: that allows for state
                // (AMX) this process never turns on.
                extern "C" fn measure(_: i32, _: *mut libc::siginfo_t, uc: *mut libc::c_void) {
                    let here = 0u8;
                    // SAFETY: the kernel's context for this delivery.
                    let uc = unsafe { &*(uc as *const libc::ucontext_t) };
                    #[cfg(target_arch = "x86_64")]
                    let sp = uc.uc_mcontext.gregs[libc::REG_RSP as usize] as usize;
                    #[cfg(target_arch = "aarch64")]
                    let sp = uc.uc_mcontext.sp as usize;
                    FRAME.store(sp - &here as *const u8 as usize, Ordering::Relaxed);
                }
                static FRAME: AtomicUsize = AtomicUsize::new(0);
                let mut act: libc::sigaction = std::mem::zeroed();
                act.sa_sigaction =
                    measure as extern "C" fn(i32, *mut libc::siginfo_t, *mut libc::c_void) as usize;
                act.sa_flags = libc::SA_SIGINFO;
                assert_eq!(
                    libc::sigaction(libc::SIGUSR1, &act, std::ptr::null_mut()),
                    0
                );
                libc::raise(libc::SIGUSR1);
                let frame = FRAME.load(Ordering::Relaxed);
                assert!(
                    (512..16384).contains(&frame),
                    "signal frame of {frame} bytes"
                );
                let size = (frame + 2048 + 4095) & !4095;
                let guard = 4096;
                let map = libc::mmap(
                    std::ptr::null_mut(),
                    guard + size,
                    libc::PROT_NONE,
                    libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                    -1,
                    0,
                );
                assert_ne!(map, libc::MAP_FAILED);
                // The usable part ends at the top of the mapping; below it nothing is mapped.
                let room = frame + 2048;
                let base = map.byte_add(guard + size - room);
                let page = map.byte_add(guard);
                assert_eq!(
                    libc::mprotect(page, size, libc::PROT_READ | libc::PROT_WRITE),
                    0
                );
                let stack = libc::stack_t {
                    ss_sp: base,
                    ss_flags: 0,
                    ss_size: room,
                };
                assert_eq!(libc::sigaltstack(&stack, std::ptr::null_mut()), 0);
                assert_eq!(
                    fs::read_to_string("/etc/relative").unwrap().trim(),
                    "inside the guest"
                );
                assert!(fs::metadata("/usr/bin").unwrap().is_dir());
                assert!(fs::read_link("/proc/self/exe").is_ok());
                let out = Command::new("cat").arg("/etc/relative").output().unwrap();
                assert!(out.status.success(), "{:?}", out.status);
                let many: Vec<String> = (0..200).map(|i| format!("arg{i}")).collect();
                let long = Command::new("echo").args(&many).output().unwrap();
                assert!(long.status.success(), "{:?}", long.status);
                say(format!(
                    "on a small signal stack, child said: {}; {} arguments echoed",
                    String::from_utf8_lossy(&out.stdout).trim(),
                    String::from_utf8_lossy(&long.stdout)
                        .split_whitespace()
                        .count()
                ));
            }
            "sockets" => {
                use std::os::fd::AsRawFd;
                use std::os::unix::net::{UnixListener, UnixStream};
                for (dir, label) in [("/tmp", "a guest path"), ("/mnt/long", "a long host path")] {
                    let path = format!("{dir}/s{}", std::process::id());
                    let listener = UnixListener::bind(&path).unwrap();
                    let _client = UnixStream::connect(&path).unwrap();
                    // accept(2) itself, which Android refuses on arm64 in favour of accept4.
                    let fd = raw(
                        libc::SYS_accept,
                        [listener.as_raw_fd() as usize, 0, 0, 0, 0, 0],
                    );
                    assert!(fd >= 0, "accept: {fd}");
                    libc::close(fd as i32);
                    fs::remove_file(&path).unwrap();
                    say(format!("accepted on {label}"));
                }
            }
            "numbers" => numbers(),
            other => panic!("no probe named {other}"),
        }
    }
}

/// One system call by number, straight to the kernel: no libc wrapper to pick a different call.
unsafe fn raw(nr: libc::c_long, a: [usize; 6]) -> i64 {
    // SAFETY: the caller's arguments suit the call.
    let r = unsafe { libc::syscall(nr, a[0], a[1], a[2], a[3], a[4], a[5]) };
    if r == -1 {
        -i64::from(std::io::Error::last_os_error().raw_os_error().unwrap_or(0))
    } else {
        r
    }
}

unsafe fn numbers() {
    let dir = format!("/tmp/n{}", std::process::id());
    let (d, f, g, l) = (
        c(&dir),
        c(&format!("{dir}/f")),
        c(&format!("{dir}/g")),
        c(&format!("{dir}/l")),
    );
    let p = |s: &CString| s.as_ptr() as usize;
    let cwd = libc::AT_FDCWD as usize;
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    let mut buf = [0u8; 256];
    let check = |name: &str, got: i64, want: i64| assert_eq!(got, want, "{name}");
    // SAFETY: every pointer is to a live local or CString.
    unsafe {
        check(
            "mkdirat",
            raw(libc::SYS_mkdirat, [cwd, p(&d), 0o755, 0, 0, 0]),
            0,
        );
        let fd = raw(
            libc::SYS_openat,
            [
                cwd,
                p(&f),
                (libc::O_CREAT | libc::O_WRONLY) as usize,
                0o644,
                0,
                0,
            ],
        );
        assert!(fd >= 0, "openat {fd}");
        libc::close(fd as i32);
        check(
            "newfstatat",
            raw(
                libc::SYS_newfstatat,
                [cwd, p(&f), &raw mut st as usize, 0, 0, 0],
            ),
            0,
        );
        check(
            "faccessat",
            raw(
                libc::SYS_faccessat,
                [cwd, p(&f), libc::R_OK as usize, 0, 0, 0],
            ),
            0,
        );
        check(
            "renameat",
            raw(libc::SYS_renameat, [cwd, p(&f), cwd, p(&g), 0, 0]),
            0,
        );
        check(
            "symlinkat",
            raw(libc::SYS_symlinkat, [p(&c("/marker")), cwd, p(&l), 0, 0, 0]),
            0,
        );
        check(
            "readlinkat",
            raw(
                libc::SYS_readlinkat,
                [cwd, p(&l), buf.as_mut_ptr() as usize, 256, 0, 0],
            ),
            7,
        );
        assert_eq!(&buf[..7], b"/marker");
        // Calls a new libc tries first and old Androids refuse: the answer must be a result or ENOSYS,
        // which libc falls back on. Never a dead process.
        let how = [libc::O_RDONLY as u64, 0, 0];
        let fd = raw(
            libc::SYS_openat2,
            [cwd, p(&l), how.as_ptr() as usize, 24, 0, 0],
        );
        assert!(fd >= 0, "openat2 through a guest link: {fd}");
        libc::close(fd as i32);
        check(
            "faccessat2",
            raw(
                libc::SYS_faccessat2,
                [cwd, p(&l), libc::R_OK as usize, 0, 0, 0],
            ),
            0,
        );
        let mut stx = [0u8; 256];
        check(
            "statx",
            raw(
                libc::SYS_statx,
                [cwd, p(&l), 0, 0x7ff, stx.as_mut_ptr() as usize, 0],
            ),
            0,
        );
        check("chdir", raw(libc::SYS_chdir, [p(&d), 0, 0, 0, 0, 0]), 0);
        let n = raw(
            libc::SYS_getcwd,
            [buf.as_mut_ptr() as usize, 256, 0, 0, 0, 0],
        );
        assert_eq!(&buf[..n as usize - 1], dir.as_bytes(), "getcwd");
        let fd = raw(
            libc::SYS_openat,
            [cwd, p(&c("g")), libc::O_RDONLY as usize, 0, 0, 0],
        );
        assert!(fd >= 0, "relative openat {fd}");
        libc::close(fd as i32);
        check(
            "chroot to /",
            raw(libc::SYS_chroot, [p(&c("/")), 0, 0, 0, 0, 0]),
            0,
        );
        check(
            "chroot elsewhere",
            raw(libc::SYS_chroot, [p(&d), 0, 0, 0, 0, 0]),
            -i64::from(libc::EPERM),
        );
        for nr in [libc::SYS_rseq, libc::SYS_set_robust_list] {
            let r = raw(nr, [0; 6]);
            assert!(
                r == -i64::from(libc::ENOSYS)
                    || r == -i64::from(libc::EINVAL)
                    || r == -i64::from(libc::EFAULT)
                    || r == 0,
                "call {nr}: {r}"
            );
        }
        #[cfg(target_arch = "x86_64")]
        {
            let fd = raw(libc::SYS_open, [p(&g), libc::O_RDONLY as usize, 0, 0, 0, 0]);
            assert!(fd >= 0, "open {fd}");
            check(
                "stat",
                raw(libc::SYS_stat, [p(&l), &raw mut st as usize, 0, 0, 0, 0]),
                0,
            );
            assert_eq!(
                st.st_mode & libc::S_IFMT,
                libc::S_IFREG,
                "stat follows the guest link"
            );
            check(
                "lstat",
                raw(libc::SYS_lstat, [p(&l), &raw mut st as usize, 0, 0, 0, 0]),
                0,
            );
            assert_eq!(st.st_mode & libc::S_IFMT, libc::S_IFLNK);
            check(
                "access",
                raw(libc::SYS_access, [p(&g), libc::R_OK as usize, 0, 0, 0, 0]),
                0,
            );
            check(
                "readlink",
                raw(
                    libc::SYS_readlink,
                    [p(&l), buf.as_mut_ptr() as usize, 256, 0, 0, 0],
                ),
                7,
            );
            check(
                "rename",
                raw(libc::SYS_rename, [p(&g), p(&f), 0, 0, 0, 0]),
                0,
            );
            check("chmod", raw(libc::SYS_chmod, [p(&f), 0o600, 0, 0, 0, 0]), 0);
            check(
                "dup2",
                raw(libc::SYS_dup2, [fd as usize, 77, 0, 0, 0, 0]),
                77,
            );
            check(
                "dup2 onto itself",
                raw(libc::SYS_dup2, [77, 77, 0, 0, 0, 0]),
                77,
            );
            let mut ends = [0i32; 2];
            check(
                "pipe",
                raw(libc::SYS_pipe, [ends.as_mut_ptr() as usize, 0, 0, 0, 0, 0]),
                0,
            );
            let mut pfd = libc::pollfd {
                fd: ends[1],
                events: libc::POLLOUT,
                revents: 0,
            };
            check(
                "poll",
                raw(libc::SYS_poll, [&raw mut pfd as usize, 1, 100, 0, 0, 0]),
                1,
            );
            let now = raw(libc::SYS_time, [0; 6]);
            assert!(now > 1_700_000_000, "time {now}");
            check("alarm", raw(libc::SYS_alarm, [0; 6]), 0);
            let dirfd = raw(
                libc::SYS_open,
                [
                    p(&d),
                    (libc::O_RDONLY | libc::O_DIRECTORY) as usize,
                    0,
                    0,
                    0,
                    0,
                ],
            );
            let n = raw(
                libc::SYS_getdents,
                [dirfd as usize, buf.as_mut_ptr() as usize, 256, 0, 0, 0],
            );
            assert!(n > 0, "getdents {n}");
            let mut names = Vec::new();
            let mut at = 0;
            while at < n as usize {
                let len = usize::from(u16::from_ne_bytes([buf[at + 16], buf[at + 17]]));
                let name = &buf[at + 18..at + len - 1];
                names.push(
                    String::from_utf8_lossy(&name[..name.iter().position(|&b| b == 0).unwrap()])
                        .into_owned(),
                );
                at += len;
            }
            names.sort();
            assert_eq!(names, [".", "..", "f", "l"], "getdents");
            let pid = raw(libc::SYS_fork, [0; 6]);
            if pid == 0 {
                libc::_exit(42);
            }
            let mut status = 0;
            libc::waitpid(pid as i32, &mut status, 0);
            assert_eq!(libc::WEXITSTATUS(status), 42, "fork");
            check("unlink", raw(libc::SYS_unlink, [p(&f), 0, 0, 0, 0, 0]), 0);
            check("mkdir", raw(libc::SYS_mkdir, [p(&f), 0o755, 0, 0, 0, 0]), 0);
            check("rmdir", raw(libc::SYS_rmdir, [p(&f), 0, 0, 0, 0, 0]), 0);
        }
        #[cfg(target_arch = "aarch64")]
        check(
            "unlinkat",
            raw(libc::SYS_unlinkat, [cwd, p(&g), 0, 0, 0, 0]),
            0,
        );
        check(
            "unlinkat link",
            raw(libc::SYS_unlinkat, [cwd, p(&l), 0, 0, 0, 0]),
            0,
        );
        check(
            "chdir /",
            raw(libc::SYS_chdir, [p(&c("/")), 0, 0, 0, 0, 0]),
            0,
        );
        check(
            "rmdir",
            raw(
                libc::SYS_unlinkat,
                [cwd, p(&d), libc::AT_REMOVEDIR as usize, 0, 0, 0],
            ),
            0,
        );
    }
    say("all answered");
}
