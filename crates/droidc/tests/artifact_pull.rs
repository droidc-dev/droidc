use base64::{engine::general_purpose::STANDARD, Engine};
use droidc::registry::sha256_hex;
use p256::ecdsa::{signature::Signer, Signature, SigningKey};
use p256::pkcs8::{EncodePublicKey, LineEnding};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

fn digest(bytes: &[u8]) -> String {
    format!("sha256:{}", sha256_hex(bytes))
}

struct Registry {
    address: String,
    stop: Arc<AtomicBool>,
    requests: Arc<Mutex<Vec<String>>>,
    thread: Option<thread::JoinHandle<()>>,
}

impl Drop for Registry {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        self.thread.take().unwrap().join().unwrap();
    }
}

fn registry(
    title: &str,
    artifact_type: &str,
    bad_signature: bool,
    bad_descriptor: bool,
    root: &std::path::Path,
) -> Registry {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let address = listener.local_addr().unwrap().to_string();
    let key = SigningKey::from_slice(&[1; 32]).unwrap();
    let pem = key
        .verifying_key()
        .to_public_key_pem(LineEnding::LF)
        .unwrap();
    std::fs::write(
        root.join("policy.json"),
        json!({
            "version": 1, "default": "reject",
            "images": [{"match": format!("{address}/engine"), "keys": [pem]}]
        })
        .to_string(),
    )
    .unwrap();

    let layer = b"engine fixture";
    let config = b"{}";
    let manifest = serde_json::to_vec(&json!({
        "artifactType": artifact_type,
        "config": {"digest": digest(config), "size": config.len()},
        "layers": [{"digest": digest(layer), "size": layer.len(),
                    "annotations": {"org.opencontainers.image.title": title}}],
        "annotations": {"io.github.droidc.host-link.protocol": "1", "test": "annotation"}
    }))
    .unwrap();
    let manifest_digest = digest(&manifest);
    let descriptor_digest = if bad_descriptor {
        "sha512:unverified".to_string()
    } else {
        manifest_digest.clone()
    };
    let index = serde_json::to_vec(&json!({"manifests": [
        {"digest": descriptor_digest, "size": manifest.len(),
         "platform": {"os": "android", "architecture": "arm64"}},
        {"digest": descriptor_digest, "size": manifest.len(),
         "platform": {"os": "android", "architecture": "amd64"}}
    ]}))
    .unwrap();
    let index_digest = digest(&index);
    let payload = serde_json::to_vec(&json!({"critical": {
        "identity": {"docker-reference": "fixture/engine"},
        "image": {"docker-manifest-digest": index_digest},
        "type": "cosign container image signature"
    }, "optional": null}))
    .unwrap();
    let signing_key = if bad_signature {
        SigningKey::from_slice(&[2; 32]).unwrap()
    } else {
        key
    };
    let signature: Signature = signing_key.sign(&payload);
    let signature_manifest = serde_json::to_vec(&json!({
        "config": {"digest": digest(config)},
        "layers": [{"digest": digest(&payload), "size": payload.len(),
            "annotations": {"dev.cosignproject.cosign/signature": STANDARD.encode(signature.to_der().as_bytes())}}]
    })).unwrap();
    let mut files = HashMap::new();
    files.insert("/v2/engine/manifests/latest".to_string(), index);
    files.insert(format!("/v2/engine/manifests/{manifest_digest}"), manifest);
    files.insert(
        format!("/v2/engine/manifests/sha256-{}.sig", &index_digest[7..]),
        signature_manifest,
    );
    files.insert(
        format!("/v2/engine/blobs/{}", digest(config)),
        config.to_vec(),
    );
    files.insert(
        format!("/v2/engine/blobs/{}", digest(layer)),
        layer.to_vec(),
    );
    files.insert(format!("/v2/engine/blobs/{}", digest(&payload)), payload);
    let stop = Arc::new(AtomicBool::new(false));
    let requests = Arc::new(Mutex::new(Vec::new()));
    let thread_stop = stop.clone();
    let thread_requests = requests.clone();
    let thread = thread::spawn(move || {
        while !thread_stop.load(Ordering::Relaxed) {
            let (mut stream, _) = match listener.accept() {
                Ok(pair) => pair,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(5));
                    continue;
                }
                Err(e) => panic!("{e}"),
            };
            let mut request = Vec::new();
            let mut buf = [0; 1024];
            while !request.ends_with(b"\r\n\r\n") {
                let n = stream.read(&mut buf).unwrap();
                if n == 0 {
                    break;
                }
                request.extend_from_slice(&buf[..n]);
            }
            let request = String::from_utf8(request).unwrap();
            let path = request
                .lines()
                .next()
                .unwrap()
                .split_whitespace()
                .nth(1)
                .unwrap();
            thread_requests.lock().unwrap().push(request.clone());
            if let Some(data) = files.get(path) {
                let offset = request
                    .lines()
                    .find_map(|line| {
                        line.to_ascii_lowercase()
                            .strip_prefix("range: bytes=")
                            .and_then(|v| v.strip_suffix('-'))
                            .and_then(|v| v.parse::<usize>().ok())
                    })
                    .unwrap_or(0);
                let body = &data[offset..];
                let status = if offset > 0 {
                    "206 Partial Content"
                } else {
                    "200 OK"
                };
                write!(
                    stream,
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                )
                .unwrap();
                stream.write_all(body).unwrap();
            } else {
                write!(
                    stream,
                    "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                )
                .unwrap();
            }
        }
    });
    Registry {
        address,
        stop,
        requests,
        thread: Some(thread),
    }
}

fn run(
    root: &std::path::Path,
    dest: &std::path::Path,
    address: &str,
) -> (std::process::Output, Value) {
    let output = Command::new(env!("CARGO_BIN_EXE_droidc"))
        .arg("--root")
        .arg(root)
        .args(["artifact", "pull"])
        .arg(format!("{address}/engine:latest"))
        .arg("--dest")
        .arg(dest)
        .args(["--platform", "android/arm64", "--json"])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let result = serde_json::from_str(stdout.lines().last().unwrap()).unwrap();
    (output, result)
}

#[test]
fn pulls_signed_index_and_resumes_layer() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("root");
    std::fs::create_dir(&root).unwrap();
    let server = registry(
        "libdroidc.so",
        "application/vnd.droidc.engine.v1",
        false,
        false,
        &root,
    );
    let partial = root.join("blobs/tmp");
    std::fs::create_dir_all(&partial).unwrap();
    std::fs::write(
        partial.join(format!("{}.part", sha256_hex(b"engine fixture"))),
        b"engine",
    )
    .unwrap();
    let dest = dir.path().join("engine");
    let (output, result) = run(&root, &dest, &server.address);
    assert!(output.status.success(), "{result}");
    assert_eq!(result["data"]["test"], "annotation");
    assert_eq!(
        std::fs::read(dest.join("libdroidc.so")).unwrap(),
        b"engine fixture"
    );
    assert!(server
        .requests
        .lock()
        .unwrap()
        .iter()
        .any(|r| r.to_ascii_lowercase().contains("range: bytes=6-")));
}

#[test]
fn default_platform_and_plain_output() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("root");
    std::fs::create_dir(&root).unwrap();
    let server = registry(
        "libdroidc.so",
        "application/vnd.droidc.engine.v1",
        false,
        false,
        &root,
    );
    let dest = dir.path().join("engine");
    let output = Command::new(env!("CARGO_BIN_EXE_droidc"))
        .arg("--root")
        .arg(&root)
        .args(["artifact", "pull"])
        .arg(format!("{}/engine:latest", server.address))
        .arg("--dest")
        .arg(&dest)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let annotations: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(annotations["test"], "annotation");
    assert_eq!(
        std::fs::read(dest.join("libdroidc.so")).unwrap(),
        b"engine fixture"
    );
}

#[test]
fn completed_or_corrupt_partials_are_recovered() {
    for (partial_bytes, expect_download) in [
        (b"engine fixture".as_slice(), false),
        (b"wrong contents".as_slice(), true),
        (b"engine fixture too long".as_slice(), true),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root");
        std::fs::create_dir(&root).unwrap();
        let server = registry(
            "libdroidc.so",
            "application/vnd.droidc.engine.v1",
            false,
            false,
            &root,
        );
        let partial = root.join("blobs/tmp");
        std::fs::create_dir_all(&partial).unwrap();
        std::fs::write(
            partial.join(format!("{}.part", sha256_hex(b"engine fixture"))),
            partial_bytes,
        )
        .unwrap();
        let dest = dir.path().join("engine");
        let (output, result) = run(&root, &dest, &server.address);
        assert!(output.status.success(), "{result}");
        assert_eq!(
            std::fs::read(dest.join("libdroidc.so")).unwrap(),
            b"engine fixture"
        );
        assert_eq!(
            server
                .requests
                .lock()
                .unwrap()
                .iter()
                .any(|r| r.contains(&digest(b"engine fixture"))),
            expect_download
        );
    }
}

#[test]
fn rejects_unverifiable_index_descriptor() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("root");
    std::fs::create_dir(&root).unwrap();
    let server = registry(
        "libdroidc.so",
        "application/vnd.droidc.engine.v1",
        false,
        true,
        &root,
    );
    let dest = dir.path().join("engine");
    let (output, result) = run(&root, &dest, &server.address);
    assert!(!output.status.success(), "{result}");
    assert_eq!(result["error"]["kind"], "invalid");
    assert!(!dest.exists());
    assert!(!server
        .requests
        .lock()
        .unwrap()
        .iter()
        .any(|r| r.contains("sha512:unverified")));
}

#[test]
fn rejects_bad_signature_traversal_and_unknown_type() {
    for (title, kind, bad_signature, expected) in [
        (
            "libdroidc.so",
            "application/vnd.droidc.engine.v1",
            true,
            "signature",
        ),
        (
            "../escape",
            "application/vnd.droidc.engine.v1",
            false,
            "invalid",
        ),
        ("libdroidc.so", "application/vnd.unknown", false, "invalid"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root");
        std::fs::create_dir(&root).unwrap();
        let server = registry(title, kind, bad_signature, false, &root);
        let dest = dir.path().join("engine");
        let (output, result) = run(&root, &dest, &server.address);
        assert!(!output.status.success(), "{result}");
        assert_eq!(result["error"]["kind"], expected);
        assert!(!dest.exists());
        assert!(!server
            .requests
            .lock()
            .unwrap()
            .iter()
            .any(|r| r.contains(&digest(b"engine fixture"))));
    }
}
