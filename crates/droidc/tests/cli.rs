//! Small CLI behaviours (droidc #9).
use std::process::Command;

#[test]
fn platform_reports_real_probe_result_without_changing_parent_namespace() {
    let before = std::fs::read_link("/proc/self/ns/user").unwrap();
    let probe = droidc().arg("__probe-user-namespace").status().unwrap();
    let out = droidc().args(["--json", "platform"]).output().unwrap();
    assert!(out.status.success(), "{out:?}");
    let result: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(result["data"]["os"], "linux");
    assert!(result["data"]["arch"].is_string());
    assert_eq!(result["data"]["user_namespaces"], probe.success());
    assert_eq!(std::fs::read_link("/proc/self/ns/user").unwrap(), before);
}

#[cfg(target_os = "linux")]
#[test]
fn platform_handles_success_denial_and_seccomp_kill() {
    use std::os::unix::process::CommandExt;
    for (action, available) in [
        (libc::SECCOMP_RET_ERRNO, true),
        (libc::SECCOMP_RET_ERRNO | libc::EPERM as u32, false),
        (libc::SECCOMP_RET_KILL_PROCESS, false),
    ] {
        let mut command = droidc();
        command.args(["--json", "platform"]);
        // SAFETY: the child installs a valid, local filter before exec. A zero errno simulates
        // success so the test also covers hosts whose outer sandbox prohibits user namespaces.
        unsafe {
            command.pre_exec(move || {
                let mut filter = [
                    libc::sock_filter {
                        code: 0x20,
                        jt: 0,
                        jf: 0,
                        k: 0,
                    },
                    libc::sock_filter {
                        code: 0x15,
                        jt: 0,
                        jf: 3,
                        k: libc::SYS_unshare as u32,
                    },
                    libc::sock_filter {
                        code: 0x20,
                        jt: 0,
                        jf: 0,
                        k: 16,
                    },
                    libc::sock_filter {
                        code: 0x15,
                        jt: 0,
                        jf: 1,
                        k: libc::CLONE_NEWUSER as u32,
                    },
                    libc::sock_filter {
                        code: 0x06,
                        jt: 0,
                        jf: 0,
                        k: action,
                    },
                    libc::sock_filter {
                        code: 0x06,
                        jt: 0,
                        jf: 0,
                        k: libc::SECCOMP_RET_ALLOW,
                    },
                ];
                let program = libc::sock_fprog {
                    len: filter.len() as u16,
                    filter: filter.as_mut_ptr(),
                };
                if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0
                    || libc::prctl(libc::PR_SET_SECCOMP, libc::SECCOMP_MODE_FILTER, &program) != 0
                {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let out = command.output().unwrap();
        assert!(out.status.success(), "{out:?}");
        let result: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(result["data"]["user_namespaces"], available);
    }
}

#[test]
fn container_notice_is_only_printed_for_interactive_shells() {
    let d = tempfile::tempdir().unwrap();
    droidc::etcmerge::container_notice(d.path(), false).unwrap();
    let notice = d.path().join("profile.d/droidc-containers.sh");
    for (flag, interactive) in [("-c", false), ("-ic", true)] {
        let out = Command::new("sh")
            .args([flag, ". \"$1\"", "sh"])
            .arg(&notice)
            .output()
            .unwrap();
        assert!(out.status.success());
        assert!(out.stdout.is_empty());
        let stderr = String::from_utf8_lossy(&out.stderr);
        for text in [
            "user namespaces",
            "Android",
            "proot",
            "podman",
            "toolbox",
            "distrobox",
            "skopeo",
            "Cgroups v1 not supported",
        ] {
            assert_eq!(stderr.contains(text), interactive, "{stderr}");
        }
    }
}

#[test]
fn apps_reports_and_filters_availability_using_image_path() {
    use std::os::unix::fs::{symlink, PermissionsExt};
    let d = tempfile::tempdir().unwrap();
    let root = d.path();
    let deployment = root.join("deployments/test");
    let rootfs = deployment.join("rootfs");
    std::fs::create_dir_all(rootfs.join("usr/share/applications")).unwrap();
    std::fs::create_dir_all(rootfs.join("opt/bin")).unwrap();
    std::fs::create_dir_all(root.join("blobs/sha256")).unwrap();
    symlink("deployments/test", root.join("current")).unwrap();
    let record = droidc::record::Deployment {
        id: "test".into(),
        image_ref: "test".into(),
        manifest_digest: "sha256:manifest".into(),
        index_digest: None,
        config_digest: "sha256:config".into(),
        platform: "linux/amd64".into(),
        created: None,
        deployed_at: "test".into(),
        session_label: None,
        labels: Default::default(),
        signature: droidc::record::SignatureInfo::none(),
        insecure: true,
        stats: Default::default(),
        ownership: None,
    };
    std::fs::write(
        deployment.join("deployment.json"),
        serde_json::to_vec(&record).unwrap(),
    )
    .unwrap();
    std::fs::write(
        root.join("blobs/sha256/config"),
        r#"{"config":{"Env":["PATH=/opt/bin"]}}"#,
    )
    .unwrap();
    let program = rootfs.join("opt/bin/example");
    std::fs::write(&program, "binary").unwrap();
    std::fs::set_permissions(program, std::fs::Permissions::from_mode(0o755)).unwrap();
    for program in ["gnome-disks", "gcm-viewer", "ujust"] {
        let path = rootfs.join("opt/bin").join(program);
        std::fs::write(&path, "binary").unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    for (name, exec) in [
        ("Present", "example"),
        ("Missing", "/absent"),
        ("Disks", "gnome-disks"),
        ("Color", "/opt/bin/gcm-viewer"),
        ("Update", "/opt/bin/ujust update"),
        ("Other", "ujust other"),
    ] {
        std::fs::write(
            rootfs.join(format!("usr/share/applications/{name}.desktop")),
            format!("[Desktop Entry]\nType=Application\nName={name}\nExec={exec}\n"),
        )
        .unwrap();
    }
    let run = |args: &[&str]| {
        let out = droidc()
            .arg("--root")
            .arg(root)
            .arg("--json")
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice::<serde_json::Value>(&out.stdout).unwrap()["data"].clone()
    };
    let all = run(&["apps"]);
    let apps = all["apps"].as_array().unwrap();
    assert_eq!(apps.len(), 6);
    let app = |name| apps.iter().find(|app| app["name"] == name).unwrap();
    assert_eq!(app("Missing")["unavailable_reason"], "exec-not-found");
    for (name, service) in [
        ("Disks", "UDisks2"),
        ("Color", "colord"),
        ("Update", "bootc"),
    ] {
        assert_eq!(app(name)["available"], false);
        assert_eq!(app(name)["unavailable_reason"], "service-missing");
        assert_eq!(app(name)["unavailable_service"], service);
    }
    assert_eq!(app("Present")["available"], true);
    assert_eq!(
        app("Present")["unavailable_reason"],
        serde_json::Value::Null
    );
    assert_eq!(
        app("Present")["unavailable_service"],
        serde_json::Value::Null
    );
    let filtered = run(&["apps", "--available"]);
    assert_eq!(filtered["apps"].as_array().unwrap().len(), 2);
    assert_eq!(filtered["apps"][0]["name"], "Other");
    assert_eq!(filtered["apps"][1]["name"], "Present");
    assert_eq!(filtered["hidden"], all["hidden"]);
}

fn droidc() -> Command {
    Command::new(env!("CARGO_BIN_EXE_droidc"))
}

#[test]
fn version_starts_with_the_package_version() {
    let out = droidc().arg("--version").output().unwrap();
    assert!(out.status.success());
    let v = String::from_utf8(out.stdout).unwrap();
    let want = format!("droidc {}", env!("CARGO_PKG_VERSION"));
    assert!(v.starts_with(&want), "{v:?}");
    // With a git checkout (or DROIDC_GIT_REV) the revision follows in parentheses.
    if let Some(rev) = droidc::git_rev() {
        assert_eq!(v.trim(), format!("{want} ({rev})"));
    }
}

#[test]
fn version_reports_the_host_link_protocol() {
    let expected = serde_json::json!({
        "version": droidc::VERSION,
        "git_rev": droidc::git_rev(),
        "host_link_protocol": 1,
        "features": ["enter-seal", "enter-join", "gamepad", "openxr", "gc-plan", "launcher-direct"],
    });
    for json in [false, true] {
        let mut cmd = droidc();
        if json {
            cmd.arg("--json");
        }
        let out = cmd
            .env("DROIDC_CONTAINER", "invalid/name")
            .arg("version")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let output: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        if json {
            assert_eq!(output["event"], "result");
            assert_eq!(output["ok"], true);
            assert_eq!(output["data"], expected);
        } else {
            assert_eq!(output, expected);
        }
    }
}

#[test]
fn status_reports_the_version() {
    let d = tempfile::tempdir().unwrap();
    let out = droidc()
        .arg("--root")
        .arg(d.path())
        .args(["--json", "status"])
        .output()
        .unwrap();
    let last: serde_json::Value = serde_json::from_str(
        String::from_utf8(out.stdout)
            .unwrap()
            .lines()
            .last()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(last["ok"], true);
    assert_eq!(last["data"]["version"], droidc::VERSION);
    assert_eq!(last["data"]["git_rev"].as_str(), droidc::git_rev());
}

#[test]
fn doctor_reports_preload_configuration_without_a_deployment() {
    let d = tempfile::tempdir().unwrap();
    let path = d.path().join("custom-ifshim.so");
    let out = droidc()
        .args(["--json", "doctor"])
        .env("DROIDC_CONTAINER", "invalid/name")
        .env("DROIDC_IFSHIM", &path)
        .env("LD_PRELOAD", &path)
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let result: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(result["event"], "result");
    assert_eq!(result["ok"], true);
    assert_eq!(result["data"]["network_shim"]["state"], "configured");
    assert_eq!(result["data"]["network_shim"]["ld_preload"], true);
}

#[test]
fn session_without_a_subcommand_shows() {
    let d = tempfile::tempdir().unwrap();
    let run = |args: &[&str]| {
        let out = droidc()
            .arg("--root")
            .arg(d.path())
            .arg("--json")
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let s = String::from_utf8(out.stdout).unwrap();
        serde_json::from_str::<serde_json::Value>(s.lines().last().unwrap()).unwrap()
    };
    let bare = run(&["session"]);
    assert_eq!(bare["ok"], true);
    assert_eq!(bare["data"], run(&["session", "show"])["data"]);
}

#[test]
fn session_list_has_the_override_and_its_devices() {
    let d = tempfile::tempdir().unwrap();
    let run = |args: &[&str]| {
        let out = droidc()
            .arg("--root")
            .arg(d.path())
            .arg("--json")
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let s = String::from_utf8(out.stdout).unwrap();
        serde_json::from_str::<serde_json::Value>(s.lines().last().unwrap()).unwrap()
    };
    let empty = run(&["session", "list"]);
    assert_eq!(empty["data"]["sessions"], serde_json::json!([]));
    assert_eq!(empty["data"]["default"], serde_json::Value::Null);
    let set = run(&[
        "session",
        "set",
        "--renderer",
        "wayland",
        "--exec",
        r#"["phoc","-E","phosh-session"]"#,
        "--name",
        "Phosh",
        "--form-factors",
        "Phone;tablet",
    ]);
    assert_eq!(set["data"]["id"], "override");
    let list = run(&["session", "list"]);
    assert_eq!(list["data"]["default"], "override");
    let s = &list["data"]["sessions"][0];
    assert_eq!(s["name"], "Phosh");
    assert_eq!(s["runnable"], true);
    assert_eq!(s["form_factors"], serde_json::json!(["phone", "tablet"]));
}
