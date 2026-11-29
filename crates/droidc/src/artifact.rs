//! Offline validation of engine artifact manifests.

use std::collections::{BTreeMap, BTreeSet};

use crate::error::{Error, Result};
use crate::registry::Manifest;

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
        if title.is_empty() || title == "." || title == ".." || title.contains(['/', '\\', '\0']) {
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::ErrorKind;
    use serde_json::{json, Value};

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
        for title in ["", ".", "..", "../libdroidc.so", "a/b", r"a\b", "a\0b"] {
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
}
