//! Fetch and validate engine artifacts.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

use sha2::{Digest, Sha256};

use crate::error::{Context, Error, Result};
use crate::events::Emitter;
use crate::layout::Root;
use crate::platform::{arch_from_machine, Platform};
use crate::registry::{HttpConfig, ImageRef, Manifest, Registry};

pub const ENGINE_ARTIFACT_TYPE: &str = "application/vnd.droidc.engine.v1";
const TITLE: &str = "org.opencontainers.image.title";
const PROTOCOL: &str = "io.github.droidc.host-link.protocol";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EngineFile {
    pub title: String,
    pub digest: String,
    pub size: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EngineManifest {
    pub files: Vec<EngineFile>,
    pub annotations: BTreeMap<String, String>,
    pub host_link_protocol: Option<u32>,
}

pub fn engine_files(m: &Manifest) -> Result<EngineManifest> {
    if m.artifact_type.as_deref() != Some(ENGINE_ARTIFACT_TYPE) {
        return Err(Error::invalid(format!(
            "unknown or missing artifactType: {:?}",
            m.artifact_type
        )));
    }

    let host_link_protocol = m
        .annotations
        .get(PROTOCOL)
        .map(|value| {
            if value.is_empty() || !value.bytes().all(|b| b.is_ascii_digit()) {
                return Err(Error::invalid(format!("bad {PROTOCOL}: {value:?}")));
            }
            value
                .parse::<u32>()
                .map_err(|_| Error::invalid(format!("bad {PROTOCOL}: {value:?}")))
        })
        .transpose()?;

    let mut titles = BTreeSet::new();
    let mut files = Vec::with_capacity(m.layers.len());
    for layer in &m.layers {
        let title = layer
            .annotations
            .get(TITLE)
            .ok_or_else(|| Error::invalid(format!("missing {TITLE} for layer {}", layer.digest)))?;
        if title.is_empty()
            || title == "."
            || title.contains("..")
            || title.contains(['/', '\\', '\0'])
        {
            return Err(Error::invalid(format!("bad {TITLE}: {title:?}")));
        }
        if !titles.insert(title) {
            return Err(Error::invalid(format!("duplicate {TITLE}: {title:?}")));
        }
        let valid_digest = layer.digest.strip_prefix("sha256:").is_some_and(|hex| {
            hex.len() == 64
                && hex
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        });
        if !valid_digest {
            return Err(Error::invalid(format!(
                "bad digest {:?} for {TITLE} {title:?}",
                layer.digest
            )));
        }
        files.push(EngineFile {
            title: title.clone(),
            digest: layer.digest.clone(),
            size: layer.size,
        });
    }

    Ok(EngineManifest {
        files,
        annotations: m.annotations.clone(),
        host_link_protocol,
    })
}

pub fn pull(
    target: &Root,
    reference: &str,
    dest: &Path,
    platform: Option<&str>,
    http: &HttpConfig,
    em: &Emitter,
) -> Result<BTreeMap<String, String>> {
    let platform = match platform {
        Some(value) => {
            let (os, arch) = value.split_once('/').ok_or_else(|| {
                Error::invalid(format!("platform '{value}' must look like os/arch"))
            })?;
            if os != "android" {
                return Err(Error::invalid(format!("unsupported artifact os '{os}'")));
            }
            Platform {
                os: os.into(),
                arch: arch_from_machine(arch)?.into(),
            }
        }
        None => Platform {
            os: "android".into(),
            arch: Platform::detect()?.arch,
        },
    };
    let (root, _lock) = crate::deploy::open_root(target)?;
    let reg = Registry::new(http)?;
    let image = ImageRef::parse(reference)?;
    em.progress("resolve", 0, 1, "layers", &format!("resolving {reference}"));
    let res = reg.resolve(&image, &platform)?;
    em.progress("verify", 0, 1, "layers", "checking cosign signature");
    let policy = crate::deploy::load_policy(&root)?;
    crate::deploy::verify_image(&reg, &policy, &res, em)?;
    let engine = engine_files(&res.manifest)?;
    for (i, layer) in res.manifest.layers.iter().enumerate() {
        em.progress(
            "download",
            i as u64,
            engine.files.len() as u64,
            "layers",
            &engine.files[i].title,
        );
        reg.fetch_blob(
            &image,
            layer,
            &root.blob(&layer.digest),
            &root.blob_tmp(),
            &|_| {},
        )?;
    }
    place_files(&engine, &root.blobs(), dest)?;
    Ok(engine.annotations)
}

/// Place previously downloaded blobs from a validated engine manifest.
pub fn place_files(engine: &EngineManifest, blobs: &Path, dest: &Path) -> Result<()> {
    match fs::symlink_metadata(dest) {
        Ok(_) => {
            return Err(Error::invalid(format!(
                "destination {} exists",
                dest.display()
            )))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e).context(dest.display()),
    }

    dest.file_name()
        .ok_or_else(|| Error::invalid(format!("invalid destination {}", dest.display())))?;
    let parent = dest
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    fs::create_dir_all(parent).context(parent.display())?;

    static NEXT_STAGING: AtomicU64 = AtomicU64::new(0);
    let staging = loop {
        let staging_name = format!(
            ".droidc-artifact.partial-{}-{}",
            std::process::id(),
            NEXT_STAGING.fetch_add(1, Ordering::Relaxed)
        );
        let path = parent.join(staging_name);
        match DirBuilder::new().mode(0o700).create(&path) {
            Ok(()) => break path,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e).context(path.display()),
        }
    };

    let result = (|| {
        fs::set_permissions(&staging, fs::Permissions::from_mode(0o700))
            .context(staging.display())?;
        for file in &engine.files {
            let hex = file.digest.strip_prefix("sha256:").ok_or_else(|| {
                Error::invalid(format!("bad digest for {}: {}", file.title, file.digest))
            })?;
            let mut input = File::open(blobs.join(hex)).context(&file.title)?;
            let mut output = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(staging.join(&file.title))
                .context(&file.title)?;
            let mut hasher = Sha256::new();
            let mut size = 0u64;
            let mut buf = [0u8; 64 * 1024];
            loop {
                let n = input.read(&mut buf).context(&file.title)?;
                if n == 0 {
                    break;
                }
                size = size
                    .checked_add(n as u64)
                    .ok_or_else(|| Error::invalid(format!("size mismatch for {}", file.title)))?;
                if size > file.size {
                    return Err(Error::invalid(format!("size mismatch for {}", file.title)));
                }
                hasher.update(&buf[..n]);
                output.write_all(&buf[..n]).context(&file.title)?;
            }
            if size != file.size {
                return Err(Error::invalid(format!("size mismatch for {}", file.title)));
            }
            if hex::encode(hasher.finalize()) != hex {
                return Err(Error::invalid(format!(
                    "digest mismatch for {}",
                    file.title
                )));
            }
            output
                .set_permissions(fs::Permissions::from_mode(0o644))
                .context(&file.title)?;
        }
        fs::set_permissions(&staging, fs::Permissions::from_mode(0o755))
            .context(staging.display())?;
        rustix::fs::renameat_with(
            rustix::fs::CWD,
            &staging,
            rustix::fs::CWD,
            dest,
            rustix::fs::RenameFlags::NOREPLACE,
        )
        .map_err(std::io::Error::from)
        .context(dest.display())?;
        Ok(())
    })();

    if let Err(error) = result {
        if let Err(cleanup) = fs::remove_dir_all(&staging) {
            return Err(Error::new(
                error.kind,
                format!("{error}; cleanup {}: {cleanup}", staging.display()),
            ));
        }
        return Err(error);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::ErrorKind;
    use serde_json::{json, Value};
    use tempfile::TempDir;

    fn fixture() -> Value {
        json!({
            "artifactType": ENGINE_ARTIFACT_TYPE,
            "config": {"digest": "empty"},
            "layers": [
                {"digest": format!("sha256:{}", "a".repeat(64)), "size": 123,
                 "annotations": {TITLE: "libdroidc.so"}},
                {"digest": format!("sha256:{}", "0".repeat(64)), "size": 456,
                 "annotations": {TITLE: "libcgshim.so"}}
            ],
            "annotations": {PROTOCOL: "1", "other": "value"}
        })
    }

    fn check(value: Value) -> Result<EngineManifest> {
        engine_files(&serde_json::from_value(value).unwrap())
    }

    fn assert_invalid(value: Value, field: &str) {
        let err = check(value).unwrap_err();
        assert_eq!(err.kind, ErrorKind::Invalid);
        assert!(err.message.contains(field), "{}", err.message);
    }

    #[test]
    fn accepts_engine_files_and_annotations() {
        let result = check(fixture()).unwrap();
        assert_eq!(
            result.files,
            vec![
                EngineFile {
                    title: "libdroidc.so".into(),
                    digest: format!("sha256:{}", "a".repeat(64)),
                    size: 123,
                },
                EngineFile {
                    title: "libcgshim.so".into(),
                    digest: format!("sha256:{}", "0".repeat(64)),
                    size: 456,
                },
            ]
        );
        assert_eq!(result.host_link_protocol, Some(1));
        assert_eq!(result.annotations[PROTOCOL], "1");
        assert_eq!(result.annotations["other"], "value");

        let mut no_annotations = fixture();
        no_annotations
            .as_object_mut()
            .unwrap()
            .remove("annotations");
        let result = check(no_annotations).unwrap();
        assert_eq!(result.host_link_protocol, None);
        assert!(result.annotations.is_empty());
    }

    #[test]
    fn rejects_unknown_or_missing_artifact_type() {
        let mut value = fixture();
        value["artifactType"] = json!("application/unknown");
        assert_invalid(value, "artifactType");
        let mut value = fixture();
        value.as_object_mut().unwrap().remove("artifactType");
        let manifest: Manifest = serde_json::from_value(value).unwrap();
        assert!(manifest.artifact_type.is_none());
        assert_invalid(
            serde_json::from_str(r#"{"config":{"digest":"x"},"layers":[]}"#).unwrap(),
            "artifactType",
        );
    }

    #[test]
    fn rejects_missing_unsafe_and_duplicate_titles() {
        let mut value = fixture();
        value["layers"][0]["annotations"]
            .as_object_mut()
            .unwrap()
            .remove(TITLE);
        assert_invalid(value, TITLE);
        for title in [
            "",
            ".",
            "..",
            "../libdroidc.so",
            "a..b",
            "a/b",
            r"a\b",
            "a\0b",
        ] {
            let mut value = fixture();
            value["layers"][0]["annotations"][TITLE] = json!(title);
            assert_invalid(value, TITLE);
        }
        let mut value = fixture();
        value["layers"][1]["annotations"][TITLE] = json!("libdroidc.so");
        assert_invalid(value, "libdroidc.so");
    }

    #[test]
    fn rejects_bad_digests() {
        for digest in [
            "sha256:bad".to_string(),
            format!("sha256:{}", "A".repeat(64)),
            format!("sha256:{}", "g".repeat(64)),
            format!("sha512:{}", "a".repeat(64)),
            format!("sha256:{}", "a".repeat(65)),
        ] {
            let mut value = fixture();
            value["layers"][0]["digest"] = json!(digest);
            assert_invalid(value, "digest");
        }
    }

    #[test]
    fn rejects_invalid_protocols() {
        for protocol in ["not-an-integer", "", "+1", "-1", " 1", "1.0", "4294967296"] {
            let mut value = fixture();
            value["annotations"][PROTOCOL] = json!(protocol);
            assert_invalid(value, PROTOCOL);
        }
    }

    fn placement_fixture() -> (TempDir, EngineManifest) {
        let tmp = TempDir::new().unwrap();
        let blobs = tmp.path().join("blobs");
        fs::create_dir(&blobs).unwrap();
        let mut value = fixture();
        for (index, content) in [b"engine".as_slice(), b"shim"].iter().enumerate() {
            let hex = hex::encode(Sha256::digest(content));
            fs::write(blobs.join(&hex), content).unwrap();
            value["layers"][index]["digest"] = json!(format!("sha256:{hex}"));
            value["layers"][index]["size"] = json!(content.len());
        }
        (tmp, check(value).unwrap())
    }

    fn assert_clean_failure(tmp: &TempDir, engine: &EngineManifest, title: &str) {
        let parent = tmp.path().join("parent");
        let dest = parent.join("engine");
        let err = place_files(engine, &tmp.path().join("blobs"), &dest).unwrap_err();
        assert!(err.message.contains(title), "{}", err.message);
        assert!(!dest.exists());
        assert_eq!(fs::read_dir(parent).unwrap().count(), 0);
    }

    #[test]
    fn places_files_with_contents_and_modes() {
        let (tmp, engine) = placement_fixture();
        let dest = tmp.path().join("new/engine");
        place_files(&engine, &tmp.path().join("blobs"), &dest).unwrap();
        assert_eq!(
            fs::metadata(&dest).unwrap().permissions().mode() & 0o7777,
            0o755
        );
        for (name, content) in [
            ("libdroidc.so", b"engine".as_slice()),
            ("libcgshim.so", b"shim".as_slice()),
        ] {
            let path = dest.join(name);
            assert_eq!(fs::read(&path).unwrap(), content);
            assert_eq!(
                fs::metadata(path).unwrap().permissions().mode() & 0o7777,
                0o644
            );
        }
        assert_eq!(fs::read_dir(dest.parent().unwrap()).unwrap().count(), 1);
    }

    #[test]
    fn missing_blob_cleans_staging() {
        let (tmp, engine) = placement_fixture();
        fs::remove_file(tmp.path().join("blobs").join(&engine.files[1].digest[7..])).unwrap();
        assert_clean_failure(&tmp, &engine, "libcgshim.so");
    }

    #[test]
    fn wrong_size_cleans_staging() {
        for adjustment in [-1, 1] {
            let (tmp, mut engine) = placement_fixture();
            engine.files[1].size = engine.files[1].size.checked_add_signed(adjustment).unwrap();
            assert_clean_failure(&tmp, &engine, "libcgshim.so");
        }
    }

    #[test]
    fn wrong_digest_cleans_staging() {
        let (tmp, engine) = placement_fixture();
        fs::write(
            tmp.path().join("blobs").join(&engine.files[1].digest[7..]),
            b"fake",
        )
        .unwrap();
        assert_clean_failure(&tmp, &engine, "libcgshim.so");
    }

    #[test]
    fn existing_destination_is_untouched() {
        let (tmp, engine) = placement_fixture();
        let dest = tmp.path().join("engine");
        fs::create_dir(&dest).unwrap();
        fs::write(dest.join("sentinel"), b"keep").unwrap();
        assert!(place_files(&engine, &tmp.path().join("blobs"), &dest).is_err());
        assert_eq!(fs::read(dest.join("sentinel")).unwrap(), b"keep");
        assert_eq!(fs::read_dir(tmp.path()).unwrap().count(), 2);

        fs::remove_dir_all(&dest).unwrap();
        std::os::unix::fs::symlink("missing", &dest).unwrap();
        assert!(place_files(&engine, &tmp.path().join("blobs"), &dest).is_err());
        assert_eq!(fs::read_link(dest).unwrap(), Path::new("missing"));
        assert_eq!(fs::read_dir(tmp.path()).unwrap().count(), 2);
    }

    #[test]
    fn places_files_under_long_destination_name() {
        let (tmp, engine) = placement_fixture();
        let dest = tmp.path().join("x".repeat(255));
        place_files(&engine, &tmp.path().join("blobs"), &dest).unwrap();
        assert_eq!(fs::read(dest.join("libdroidc.so")).unwrap(), b"engine");
    }

    #[test]
    fn concurrent_placements_do_not_replace_destination() {
        let (tmp, engine) = placement_fixture();
        let barrier = std::sync::Barrier::new(2);
        std::thread::scope(|scope| {
            let place = || {
                barrier.wait();
                place_files(
                    &engine,
                    &tmp.path().join("blobs"),
                    &tmp.path().join("engine"),
                )
            };
            let first = scope.spawn(place);
            let second = scope.spawn(place);
            assert_ne!(
                first.join().unwrap().is_ok(),
                second.join().unwrap().is_ok()
            );
        });
        assert_eq!(
            fs::read(tmp.path().join("engine/libdroidc.so")).unwrap(),
            b"engine"
        );
        assert_eq!(fs::read_dir(tmp.path()).unwrap().count(), 2);
    }
}
