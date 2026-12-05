//! The guest fallback can be read without Android's logd.
use droidc::journal::{Record, Store};
use std::io::{BufRead, BufReader};
use std::process::{Command, Stdio};

fn directory() -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix(".journal-cli-")
        .tempdir()
        .unwrap()
}

#[test]
fn log_read_filters_units_without_logcat() {
    let dir = directory();
    let mut store = Store::open(dir.path()).unwrap();
    for unit in ["first.service", "second.service"] {
        store
            .append(&Record {
                ident: "same-identifier".into(),
                unit: unit.into(),
                priority: 6,
                message: format!("from {unit}"),
            })
            .unwrap();
    }
    let output = Command::new(env!("CARGO_BIN_EXE_droidc"))
        .env("XDG_RUNTIME_DIR", dir.path())
        .args(["log", "--read", "-u", "second.service"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        "same-identifier [second.service]: from second.service\n"
    );
}

#[test]
fn log_read_requires_runtime_and_write_still_requires_message() {
    let output = Command::new(env!("CARGO_BIN_EXE_droidc"))
        .env_remove("XDG_RUNTIME_DIR")
        .args(["log", "--read"])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("XDG_RUNTIME_DIR"));
    for args in [
        vec!["log"],
        vec!["log", "-f"],
        vec!["log", "-u", "x"],
        vec!["log", "--read", "message"],
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_droidc"))
            .args(args)
            .output()
            .unwrap();
        assert!(!output.status.success());
    }
}

#[test]
fn log_follow_delivers_new_records_and_survives_compaction() {
    let dir = directory();
    let mut store = Store::open(dir.path()).unwrap();
    let record = Record {
        ident: "tag".into(),
        unit: "test.service".into(),
        priority: 6,
        message: "before".into(),
    };
    store.append(&record).unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_droidc"))
        .env("XDG_RUNTIME_DIR", dir.path())
        .args(["log", "--read", "-f", "-u", "test.service"])
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let stdout = child.stdout.take().unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    let reader = std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if tx.send(line).is_err() {
                break;
            }
        }
    });
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        assert_eq!(
            rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap(),
            "tag [test.service]: before"
        );
        let mut filler = record.clone();
        filler.unit = "other.service".into();
        filler.message = "x".repeat(64 * 1024);
        for _ in 0..30 {
            store.append(&filler).unwrap();
        }
        let mut after = record;
        after.message = "after compaction".into();
        store.append(&after).unwrap();
        assert_eq!(
            rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap(),
            "tag [test.service]: after compaction"
        );
    }));
    let _ = child.kill();
    let _ = child.wait();
    reader.join().unwrap();
    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
}
