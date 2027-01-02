//! An image in a directory, in the [OCI image layout](https://github.com/opencontainers/image-spec/blob/main/image-layout.md):
//! `index.json` and `blobs/sha256/`. `droidc switch oci:<dir>` installs one that came inside an app, with no
//! registry and no network.

use crate::error::{Context, Error, Result};
use sha2::{Digest, Sha256};
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

const REF_NAME: &str = "org.opencontainers.image.ref.name";

fn blob(dir: &Path, digest: &str) -> Result<PathBuf> {
    let hex = digest
        .strip_prefix("sha256:")
        .filter(|h| h.len() == 64 && h.bytes().all(|b| b.is_ascii_hexdigit()))
        .ok_or_else(|| Error::invalid(format!("unsupported digest {digest}")))?;
    Ok(dir.join("blobs/sha256").join(hex))
}

/// What `reference` names: a blob by its digest, or an image by its name in `index.json`. An empty one is the
/// only image there, or the whole index when there are several (one for each platform). None if it isn't there.
pub fn manifest(dir: &Path, reference: &str) -> Result<Option<Vec<u8>>> {
    if reference.starts_with("sha256:") {
        let p = blob(dir, reference)?;
        return if p.is_file() {
            bytes(dir, reference, 8 << 20).map(Some)
        } else {
            Ok(None)
        };
    }
    let path = dir.join("index.json");
    let raw = match fs::read(&path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(Error::not_found(format!(
                "{} is no OCI image layout",
                dir.display()
            )))
        }
        Err(e) => return Err(e).context(path.display()),
    };
    let v: serde_json::Value = serde_json::from_slice(&raw)
        .map_err(|e| Error::invalid(format!("{}: {e}", path.display())))?;
    let images = v["manifests"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    let found = match (reference, images) {
        ("", [only]) => Some(only),
        ("", _) => return Ok(Some(raw)),
        (name, _) => images.iter().find(|m| m["annotations"][REF_NAME] == name),
    };
    let Some(digest) = found.and_then(|m| m["digest"].as_str()) else {
        return Ok(None);
    };
    bytes(dir, digest, 8 << 20).map(Some)
}

/// A small blob, whole and checked.
pub fn bytes(dir: &Path, digest: &str, max: u64) -> Result<Vec<u8>> {
    let p = blob(dir, digest)?;
    let mut buf = Vec::new();
    fs::File::open(&p)
        .context(p.display())?
        .take(max + 1)
        .read_to_end(&mut buf)
        .context(p.display())?;
    if buf.len() as u64 > max {
        return Err(Error::invalid(format!(
            "blob {digest} larger than {max} bytes"
        )));
    }
    if format!("sha256:{}", hex::encode(Sha256::digest(&buf))) != digest {
        return Err(damaged(digest));
    }
    Ok(buf)
}

/// Copies a blob to `to`, checking it on the way. `on_bytes` hears of each piece.
pub fn copy(
    dir: &Path,
    digest: &str,
    to: &Path,
    tmp_dir: &Path,
    on_bytes: &dyn Fn(u64),
) -> Result<()> {
    let from = blob(dir, digest)?;
    let mut input = fs::File::open(&from).context(from.display())?;
    fs::create_dir_all(tmp_dir).context(tmp_dir.display())?;
    let part = tmp_dir.join(format!("{}.copy", digest.trim_start_matches("sha256:")));
    let mut out = fs::File::create(&part).context(part.display())?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 256 * 1024];
    loop {
        let n = input.read(&mut buf).context(from.display())?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        out.write_all(&buf[..n]).context(part.display())?;
        on_bytes(n as u64);
    }
    if format!("sha256:{}", hex::encode(hasher.finalize())) != digest {
        let _ = fs::remove_file(&part);
        return Err(damaged(digest));
    }
    out.sync_all()?;
    if let Some(p) = to.parent() {
        fs::create_dir_all(p)?;
    }
    fs::rename(&part, to).context(to.display())
}

fn damaged(digest: &str) -> Error {
    Error::invalid(format!(
        "blob {digest} is damaged: its contents don't match its digest"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::registry::{HttpConfig, ImageRef, Registry};

    fn put(dir: &Path, b: &[u8]) -> String {
        let hex = hex::encode(Sha256::digest(b));
        fs::create_dir_all(dir.join("blobs/sha256")).unwrap();
        fs::write(dir.join("blobs/sha256").join(&hex), b).unwrap();
        format!("sha256:{hex}")
    }

    /// One image with a single layer, and its manifest's digest.
    fn image(dir: &Path, arch: &str) -> String {
        let layer = put(dir, format!("layer for {arch}").as_bytes());
        let config = put(
            dir,
            format!(r#"{{"architecture":"{arch}","os":"linux"}}"#).as_bytes(),
        );
        put(
            dir,
            serde_json::json!({"schemaVersion": 2, "config": {"digest": config}, "layers": [{"digest": layer, "size": 15}]})
                .to_string()
                .as_bytes(),
        )
    }

    fn index(dir: &Path, manifests: serde_json::Value) {
        fs::write(
            dir.join("index.json"),
            serde_json::json!({ "manifests": manifests }).to_string(),
        )
        .unwrap();
    }

    fn registry() -> Registry {
        Registry::new(&HttpConfig::default()).unwrap()
    }

    fn arm64() -> crate::platform::Platform {
        crate::platform::Platform::parse("linux/arm64").unwrap()
    }

    #[test]
    fn the_only_image_needs_no_name_and_a_digest_pins_it() {
        let d = tempfile::tempdir().unwrap();
        let m = image(d.path(), "arm64");
        index(d.path(), serde_json::json!([{"digest": m}]));
        let reg = registry();
        for r in [
            format!("oci:{}", d.path().display()),
            format!("oci:{}@{m}", d.path().display()),
        ] {
            let r = ImageRef::parse(&r).unwrap();
            let res = reg.resolve(&r, &arm64()).unwrap();
            assert_eq!(res.manifest_digest, m);
            // Nothing signed it, and no trust policy names it.
            assert!(reg.fetch_signatures(&r, &m).unwrap().is_empty());
        }
        let gone = format!("oci:{}@sha256:{}", d.path().display(), "0".repeat(64));
        assert!(reg
            .resolve(&ImageRef::parse(&gone).unwrap(), &arm64())
            .is_err());
    }

    #[test]
    fn the_platform_and_the_name_choose_between_several() {
        let d = tempfile::tempdir().unwrap();
        let (x86, arm) = (image(d.path(), "amd64"), image(d.path(), "arm64"));
        let platform = |a: &str| serde_json::json!({"os": "linux", "architecture": a});
        index(
            d.path(),
            serde_json::json!([
                {"digest": x86, "platform": platform("amd64"), "annotations": {REF_NAME: "pc"}},
                {"digest": arm, "platform": platform("arm64")},
            ]),
        );
        let reg = registry();
        let at = |s: &str| ImageRef::parse(&format!("oci:{}{s}", d.path().display())).unwrap();
        assert_eq!(reg.resolve(&at(""), &arm64()).unwrap().manifest_digest, arm);
        assert_eq!(
            reg.resolve(&at(":pc"), &arm64()).unwrap().manifest_digest,
            x86
        );
        assert!(reg.resolve(&at(":other"), &arm64()).is_err());
    }

    #[test]
    fn a_damaged_blob_is_refused() {
        let d = tempfile::tempdir().unwrap();
        let digest = put(d.path(), b"whole");
        let to = d.path().join("store/blob");
        let copied = std::cell::Cell::new(0);
        copy(d.path(), &digest, &to, &d.path().join("tmp"), &|n| {
            copied.set(copied.get() + n)
        })
        .unwrap();
        assert_eq!(
            (fs::read(&to).unwrap().as_slice(), copied.get()),
            (&b"whole"[..], 5)
        );
        fs::write(blob(d.path(), &digest).unwrap(), b"cut").unwrap();
        fs::remove_file(&to).unwrap();
        assert!(copy(d.path(), &digest, &to, &d.path().join("tmp"), &|_| ()).is_err());
        assert!(bytes(d.path(), &digest, 100).is_err());
        assert!(!to.exists());
        assert!(blob(d.path(), "sha256:../../etc/passwd").is_err());
    }

    #[test]
    fn a_directory_without_an_index_says_so() {
        let d = tempfile::tempdir().unwrap();
        let e = manifest(d.path(), "").unwrap_err();
        assert!(e.to_string().contains("no OCI image layout"), "{e}");
    }
}
