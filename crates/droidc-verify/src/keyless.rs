//! Per-signature verification: payload digest, key-based, and keyless (Fulcio + Rekor) paths.

use std::time::{SystemTime, UNIX_EPOCH};

use serde::Deserialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use x509_cert::der::asn1::Utf8StringRef;
use x509_cert::der::{Decode, Encode};
use x509_cert::ext::pkix::name::GeneralName;
use x509_cert::ext::pkix::{ExtendedKeyUsage, SubjectAltName};
use x509_cert::Certificate;

use crate::crypto::{b64_decode, pem_to_der, verify_ecdsa, Hash};
use crate::trusted_root::TrustedRoot;
use crate::{
    KeylessPolicy, SignatureBlob, VerifyError, ANN_BUNDLE, ANN_CERTIFICATE, ANN_SIGNATURE,
};

const OID_FULCIO_ISSUER_V1: &str = "1.3.6.1.4.1.57264.1.1";
const OID_FULCIO_ISSUER_V2: &str = "1.3.6.1.4.1.57264.1.8";
const OID_SAN: &str = "2.5.29.17";
const OID_EKU: &str = "2.5.29.37";
const OID_EKU_CODE_SIGNING: &str = "1.3.6.1.5.5.7.3.3";
const OID_ECDSA_SHA256: &str = "1.2.840.10045.4.3.2";
const OID_ECDSA_SHA384: &str = "1.2.840.10045.4.3.3";
/// Allowed clock skew when comparing the integrated time with `now`.
const SKEW_SECS: i64 = 300;

fn invalid(m: impl Into<String>) -> VerifyError {
    VerifyError::Invalid(m.into())
}

/// Step 1: the payload's `critical.image.docker-manifest-digest` equals the pulled manifest digest.
pub(crate) fn check_payload_digest(
    sig: &SignatureBlob,
    manifest_digest: &str,
) -> Result<(), VerifyError> {
    let v: Value = serde_json::from_slice(&sig.payload)
        .map_err(|e| invalid(format!("payload is not JSON: {e}")))?;
    let crit = v
        .get("critical")
        .ok_or_else(|| invalid("payload has no `critical`"))?;
    let ty = crit.get("type").and_then(Value::as_str).unwrap_or("");
    if ty != "cosign container image signature" {
        return Err(invalid(format!("unexpected payload type `{ty}`")));
    }
    let d = crit
        .get("image")
        .and_then(|i| i.get("docker-manifest-digest"))
        .and_then(Value::as_str)
        .ok_or_else(|| invalid("payload has no docker-manifest-digest"))?;
    if d != manifest_digest {
        return Err(VerifyError::DigestMismatch(format!(
            "payload signs {d}, expected {manifest_digest}"
        )));
    }
    Ok(())
}

fn ann<'a>(sig: &'a SignatureBlob, k: &str) -> Option<&'a str> {
    sig.annotations.get(k).map(String::as_str)
}

fn sig_bytes(sig: &SignatureBlob) -> Result<Vec<u8>, VerifyError> {
    let s = ann(sig, ANN_SIGNATURE)
        .ok_or_else(|| invalid(format!("missing annotation {ANN_SIGNATURE}")))?;
    b64_decode(s).map_err(invalid)
}

/// Key-based verification: signature over the payload verifies with any of the PEM keys.
pub(crate) fn verify_keys(keys: &[String], sig: &SignatureBlob) -> Result<(), VerifyError> {
    let sb = sig_bytes(sig)?;
    let mut last = "no keys".to_string();
    for pem in keys {
        let der =
            pem_to_der(pem, "PUBLIC KEY").map_err(|e| VerifyError::Policy(format!("key: {e}")))?;
        match verify_ecdsa(&der, None, &sig.payload, &sb) {
            Ok(()) => return Ok(()),
            Err(e) => last = e,
        }
    }
    Err(VerifyError::BadSignature(format!(
        "no policy key verifies the signature ({last})"
    )))
}

fn secs(t: SystemTime) -> i64 {
    match t.duration_since(UNIX_EPOCH) {
        Ok(d) => d.as_secs() as i64,
        Err(e) => -(e.duration().as_secs() as i64),
    }
}

fn cert_secs(t: &x509_cert::time::Time) -> i64 {
    t.to_unix_duration().as_secs() as i64
}

fn cert_window_contains(c: &Certificate, t: i64) -> bool {
    let v = c.tbs_certificate().validity();
    cert_secs(&v.not_before) <= t && t <= cert_secs(&v.not_after)
}

/// Verify that `cert` is signed by `issuer`.
fn cert_signed_by(cert: &Certificate, issuer: &Certificate) -> Result<(), String> {
    let hash = match cert.signature_algorithm().oid.to_string().as_str() {
        OID_ECDSA_SHA256 => Hash::Sha256,
        OID_ECDSA_SHA384 => Hash::Sha384,
        o => return Err(format!("unsupported certificate signature algorithm {o}")),
    };
    let tbs = cert.tbs_certificate().to_der().map_err(|e| e.to_string())?;
    let spki = issuer
        .tbs_certificate()
        .subject_public_key_info()
        .to_der()
        .map_err(|e| e.to_string())?;
    let sig = cert
        .signature()
        .as_bytes()
        .ok_or("unaligned signature bits")?;
    verify_ecdsa(&spki, Some(hash), &tbs, sig)
}

/// Build and verify the chain leaf -> ... -> self-signed root from the trusted root's CA pool.
fn verify_chain(root: &TrustedRoot, leaf: &Certificate, t: i64) -> Result<(), VerifyError> {
    let err = |m: String| VerifyError::CertChain(m);
    let mut last =
        "no certificate authority in the trusted root is valid at the integrated time".to_string();
    for ca in root.cas.iter().filter(|c| c.valid.contains(t)) {
        let pool: Vec<Certificate> = ca
            .certs
            .iter()
            .map(|d| Certificate::from_der(d).map_err(|e| err(format!("trusted root cert: {e}"))))
            .collect::<Result<_, _>>()?;
        let mut cur = leaf;
        for _ in 0..4 {
            let issuer_name = cur
                .tbs_certificate()
                .issuer()
                .to_der()
                .map_err(|e| err(e.to_string()))?;
            let mut found = None;
            for cand in &pool {
                let sn = cand
                    .tbs_certificate()
                    .subject()
                    .to_der()
                    .map_err(|e| err(e.to_string()))?;
                if sn == issuer_name && cert_signed_by(cur, cand).is_ok() {
                    found = Some(cand);
                    break;
                }
            }
            let Some(issuer) = found else {
                last = "certificate is not signed by a trusted Fulcio CA".into();
                break;
            };
            if !cert_window_contains(issuer, t) {
                last = "Fulcio CA certificate not valid at the integrated time".into();
                break;
            }
            if issuer.tbs_certificate().subject().to_der().ok()
                == issuer.tbs_certificate().issuer().to_der().ok()
            {
                // Self-signed root reached (its signature over itself was just verified).
                return Ok(());
            }
            cur = issuer;
        }
    }
    Err(err(last))
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Bundle {
    signed_entry_timestamp: String,
    payload: Value,
}

fn leaf_identity(cert: &Certificate) -> Result<(String, String), VerifyError> {
    let err = |m: &str| VerifyError::IdentityMismatch(m.to_string());
    let exts = cert
        .tbs_certificate()
        .extensions()
        .ok_or_else(|| err("leaf has no extensions"))?;
    let mut san: Option<String> = None;
    let mut issuer: Option<String> = None;
    let mut code_signing = false;
    for e in exts {
        match e.extn_id.to_string().as_str() {
            OID_SAN => {
                let s = SubjectAltName::from_der(e.extn_value.as_bytes())
                    .map_err(|e| VerifyError::CertChain(format!("bad SAN: {e}")))?;
                for n in s.0 {
                    match n {
                        GeneralName::UniformResourceIdentifier(u) if san.is_none() => {
                            san = Some(u.to_string())
                        }
                        GeneralName::Rfc822Name(u) if san.is_none() => san = Some(u.to_string()),
                        _ => {}
                    }
                }
            }
            OID_FULCIO_ISSUER_V2 => {
                if let Ok(s) = Utf8StringRef::from_der(e.extn_value.as_bytes()) {
                    issuer = Some(s.as_str().to_string());
                }
            }
            OID_FULCIO_ISSUER_V1 if issuer.is_none() => {
                // Deprecated form: raw UTF-8, not DER-wrapped.
                issuer = std::str::from_utf8(e.extn_value.as_bytes())
                    .ok()
                    .map(str::to_string);
            }
            OID_EKU => {
                if let Ok(k) = ExtendedKeyUsage::from_der(e.extn_value.as_bytes()) {
                    code_signing = k.0.iter().any(|o| o.to_string() == OID_EKU_CODE_SIGNING);
                }
            }
            _ => {}
        }
    }
    if !code_signing {
        return Err(VerifyError::CertChain(
            "leaf certificate lacks the code signing EKU".into(),
        ));
    }
    Ok((
        san.ok_or_else(|| err("leaf certificate has no URI/email SAN"))?,
        issuer.ok_or_else(|| err("leaf certificate has no Fulcio OIDC issuer extension"))?,
    ))
}

fn rekor_payload_hash_matches(spec: &Value, payload: &[u8]) -> bool {
    let hash = spec.pointer("/data/hash");
    let alg = hash
        .and_then(|h| h.get("algorithm"))
        .and_then(Value::as_str);
    let val = hash.and_then(|h| h.get("value")).and_then(Value::as_str);
    alg == Some("sha256") && val == Some(hex::encode(Sha256::digest(payload)).as_str())
}

/// Keyless verification of one signature. Returns (subject, issuer).
pub(crate) fn verify_keyless(
    root: &TrustedRoot,
    pol: &KeylessPolicy,
    sig: &SignatureBlob,
    now: SystemTime,
) -> Result<(String, String), VerifyError> {
    let cert_pem = ann(sig, ANN_CERTIFICATE)
        .ok_or_else(|| invalid("no certificate annotation (not a keyless signature)"))?;
    let cert_der = pem_to_der(cert_pem, "CERTIFICATE").map_err(VerifyError::CertChain)?;
    let leaf = Certificate::from_der(&cert_der)
        .map_err(|e| VerifyError::CertChain(format!("leaf: {e}")))?;
    let sb = sig_bytes(sig)?;

    let tlog = |m: String| VerifyError::Tlog(m);
    let bundle_s = ann(sig, ANN_BUNDLE).ok_or_else(|| tlog("no Rekor bundle annotation".into()))?;
    let bundle: Bundle =
        serde_json::from_str(bundle_s).map_err(|e| tlog(format!("bad bundle: {e}")))?;
    let p = &bundle.payload;
    let integrated = p
        .get("integratedTime")
        .and_then(Value::as_i64)
        .ok_or_else(|| tlog("bundle has no integratedTime".into()))?;
    let log_id = p
        .get("logID")
        .and_then(Value::as_str)
        .ok_or_else(|| tlog("bundle has no logID".into()))?;
    let body_b64 = p
        .get("body")
        .and_then(Value::as_str)
        .ok_or_else(|| tlog("bundle has no body".into()))?;
    if p.get("logIndex").and_then(Value::as_i64).is_none() {
        return Err(tlog("bundle has no logIndex".into()));
    }

    // (2) chain
    verify_chain(root, &leaf, integrated)?;

    // (3) signature over payload with the leaf key
    let leaf_spki = leaf
        .tbs_certificate()
        .subject_public_key_info()
        .to_der()
        .map_err(|e| VerifyError::CertChain(e.to_string()))?;
    verify_ecdsa(&leaf_spki, None, &sig.payload, &sb).map_err(VerifyError::BadSignature)?;

    // (4) Rekor SET over canonical JSON of {body, integratedTime, logID, logIndex}
    let key = root
        .tlogs
        .iter()
        .find(|k| hex::encode(Sha256::digest(&k.spki)) == log_id)
        .ok_or_else(|| tlog(format!("logID {log_id} is not in the trusted root")))?;
    if !key.valid.contains(integrated) {
        return Err(tlog(
            "Rekor key was not valid at the integrated time".into(),
        ));
    }
    if !key.details.contains("ECDSA_P256") {
        return Err(tlog(format!(
            "unsupported Rekor key type `{}`",
            key.details
        )));
    }
    let signed = serde_json::json!({
        "body": body_b64,
        "integratedTime": integrated,
        "logID": log_id,
        "logIndex": p["logIndex"],
    });
    let canon = serde_json_canonicalizer::to_vec(&signed)
        .map_err(|e| tlog(format!("canonicalize: {e}")))?;
    let set = b64_decode(&bundle.signed_entry_timestamp).map_err(tlog)?;
    verify_ecdsa(&key.spki, Some(Hash::Sha256), &canon, &set)
        .map_err(|e| tlog(format!("SignedEntryTimestamp: {e}")))?;
    if integrated > secs(now) + SKEW_SECS {
        return Err(tlog("integrated time is in the future".into()));
    }

    // (5) leaf validity contains integratedTime
    if !cert_window_contains(&leaf, integrated) {
        return Err(VerifyError::CertExpired(format!(
            "integrated time {integrated} outside leaf validity"
        )));
    }

    // (6) Rekor hashedrekord body matches payload hash, signature, certificate
    let body: Value = serde_json::from_slice(&b64_decode(body_b64).map_err(tlog)?)
        .map_err(|e| tlog(format!("body: {e}")))?;
    if body.get("kind").and_then(Value::as_str) != Some("hashedrekord") {
        return Err(tlog("Rekor entry is not a hashedrekord".into()));
    }
    let spec = body
        .get("spec")
        .ok_or_else(|| tlog("body has no spec".into()))?;
    if !rekor_payload_hash_matches(spec, &sig.payload) {
        return Err(tlog("Rekor entry hash does not match the payload".into()));
    }
    let body_sig = spec
        .pointer("/signature/content")
        .and_then(Value::as_str)
        .map(b64_decode);
    if !matches!(body_sig, Some(Ok(ref b)) if *b == sb) {
        return Err(tlog("Rekor entry signature does not match".into()));
    }
    let body_cert = spec
        .pointer("/signature/publicKey/content")
        .and_then(Value::as_str)
        .and_then(|s| b64_decode(s).ok())
        .and_then(|pem| String::from_utf8(pem).ok())
        .and_then(|pem| pem_to_der(&pem, "CERTIFICATE").ok());
    if body_cert.as_deref() != Some(&cert_der[..]) {
        return Err(tlog("Rekor entry certificate does not match".into()));
    }

    // (7) identity
    let (subject, issuer) = leaf_identity(&leaf)?;
    let id = |m: String| VerifyError::IdentityMismatch(m);
    if issuer != pol.issuer {
        return Err(id(format!("issuer `{issuer}` != policy `{}`", pol.issuer)));
    }
    if let Some(s) = &pol.subject {
        if &subject != s {
            return Err(id(format!("subject `{subject}` != policy `{s}`")));
        }
    }
    if let Some(r) = &pol.subject_regex {
        let re = regex::Regex::new(r).map_err(|e| VerifyError::Policy(e.to_string()))?;
        if !re.is_match(&subject) {
            return Err(id(format!("subject `{subject}` does not match /{r}/")));
        }
    }
    Ok((subject, issuer))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::time::Duration;

    const FIXTURE_SAN: &str =
        "https://github.com/projectbluefin/actions/.github/workflows/reusable-build.yml@refs/tags/v1";
    const FIXTURE_ISSUER: &str = "https://token.actions.githubusercontent.com";

    fn fixture() -> SignatureBlob {
        let json: Value = serde_json::from_str(include_str!(
            "../tests/fixtures/bluefin-lts-stable-arm64.json"
        ))
        .unwrap();
        SignatureBlob {
            payload: include_bytes!("../tests/fixtures/bluefin-lts-stable-arm64.payload").to_vec(),
            annotations: serde_json::from_value(json["annotations"].clone()).unwrap(),
        }
    }

    fn der_length(len: usize) -> Vec<u8> {
        if len < 128 {
            return vec![u8::try_from(len).unwrap()];
        }
        let bytes = len.to_be_bytes();
        let first = bytes.iter().position(|b| *b != 0).unwrap();
        let len_bytes = &bytes[first..];
        let mut encoded = vec![0x80 | u8::try_from(len_bytes.len()).unwrap()];
        encoded.extend_from_slice(len_bytes);
        encoded
    }

    fn der_tlv(tag: u8, content: &[u8]) -> Vec<u8> {
        let mut out = vec![tag];
        out.extend(der_length(content.len()));
        out.extend_from_slice(content);
        out
    }

    fn der_item(bytes: &[u8], start: usize) -> (u8, usize, usize) {
        let tag = bytes[start];
        let first = bytes[start + 1];
        let (header_len, content_len) = if first & 0x80 == 0 {
            (2, first as usize)
        } else {
            let count = (first & 0x7f) as usize;
            let mut len = 0usize;
            for byte in &bytes[start + 2..start + 2 + count] {
                len = (len << 8) | *byte as usize;
            }
            (2 + count, len)
        };
        let content_start = start + header_len;
        (tag, content_start, content_start + content_len)
    }

    fn der_oid(oid: &str) -> Vec<u8> {
        fn base128(mut n: u64) -> Vec<u8> {
            let mut bytes = vec![(n & 0x7f) as u8];
            n >>= 7;
            while n != 0 {
                bytes.push(((n & 0x7f) as u8) | 0x80);
                n >>= 7;
            }
            bytes.reverse();
            bytes
        }

        let arcs: Vec<u64> = oid.split('.').map(|arc| arc.parse().unwrap()).collect();
        let mut content = base128(arcs[0] * 40 + arcs[1]);
        for arc in &arcs[2..] {
            content.extend(base128(*arc));
        }
        der_tlv(0x06, &content)
    }

    fn extension(oid: &str, value: &[u8]) -> Vec<u8> {
        let mut content = der_oid(oid);
        content.extend(der_tlv(0x04, value));
        der_tlv(0x30, &content)
    }

    fn transform_extensions(
        cert_der: &[u8],
        target_oid: Option<&str>,
        replacement: Option<&[u8]>,
        additions: &[Vec<u8>],
    ) -> Vec<u8> {
        let (_, outer_content, outer_end) = der_item(cert_der, 0);
        let (_, tbs_content, tbs_end) = der_item(cert_der, outer_content);
        let mut extensions = Vec::new();
        let mut found = false;
        let mut offset = tbs_content;
        while offset < tbs_end {
            let (_, child_content, child_end) = der_item(cert_der, offset);
            if cert_der[offset] == 0xa3 {
                let (_, sequence_content, sequence_end) = der_item(cert_der, child_content);
                let mut ext_offset = sequence_content;
                while ext_offset < sequence_end {
                    let (_, ext_content, ext_end) = der_item(cert_der, ext_offset);
                    let (_, _, oid_end) = der_item(cert_der, ext_content);
                    let oid = target_oid.map(der_oid);
                    if oid.as_deref() == Some(&cert_der[ext_content..oid_end]) {
                        found = true;
                        if let Some(replacement) = replacement {
                            extensions.extend_from_slice(replacement);
                        }
                    } else {
                        extensions.extend_from_slice(&cert_der[ext_offset..ext_end]);
                    }
                    ext_offset = ext_end;
                }
                for addition in additions {
                    extensions.extend_from_slice(addition);
                }
                let extension_sequence = der_tlv(0x30, &extensions);
                let explicit = der_tlv(0xa3, &extension_sequence);
                let mut tbs_body = cert_der[tbs_content..offset].to_vec();
                tbs_body.extend(explicit);
                tbs_body.extend_from_slice(&cert_der[child_end..tbs_end]);
                let tbs = der_tlv(0x30, &tbs_body);
                let mut certificate_body = tbs;
                certificate_body.extend_from_slice(&cert_der[tbs_end..outer_end]);
                assert!(target_oid.is_none() || found, "target extension not found");
                return der_tlv(0x30, &certificate_body);
            }
            offset = child_end;
        }
        panic!("certificate has no extensions")
    }

    fn hide_extension(cert_der: &[u8], oid: &str) -> Vec<u8> {
        let oid_der = der_oid(oid);
        let mut changed = cert_der.to_vec();
        let matches: Vec<_> = changed
            .windows(oid_der.len())
            .enumerate()
            .filter_map(|(i, window)| (window == oid_der).then_some(i))
            .collect();
        assert_eq!(matches.len(), 1, "extension OID should occur once");
        let last = matches[0] + oid_der.len() - 1;
        changed[last] ^= 0x01;
        changed
    }

    fn tamper_signature(cert_der: &[u8]) -> Vec<u8> {
        let cert = Certificate::from_der(cert_der).unwrap();
        let signature = cert.signature().as_bytes().unwrap();
        let mut changed = cert_der.to_vec();
        let matches: Vec<_> = changed
            .windows(signature.len())
            .enumerate()
            .filter_map(|(i, window)| (window == signature).then_some(i))
            .collect();
        assert_eq!(
            matches.len(),
            1,
            "signature should occur once in certificate"
        );
        changed[matches[0] + signature.len() - 1] ^= 0x01;
        changed
    }

    fn fixture_certificate_der() -> Vec<u8> {
        pem_to_der(&fixture().annotations[ANN_CERTIFICATE], "CERTIFICATE").unwrap()
    }

    fn integrated_time(sig: &SignatureBlob) -> i64 {
        let bundle: Value = serde_json::from_str(&sig.annotations[ANN_BUNDLE]).unwrap();
        bundle["Payload"]["integratedTime"].as_i64().unwrap()
    }

    #[test]
    fn payload_digest_checks_type_shape_and_value() {
        let sig = |payload: &str| SignatureBlob {
            payload: payload.as_bytes().to_vec(),
            annotations: BTreeMap::new(),
        };
        let valid = sig(
            r#"{"critical":{"type":"cosign container image signature","image":{"docker-manifest-digest":"sha256:abc"}}}"#,
        );
        assert_eq!(check_payload_digest(&valid, "sha256:abc"), Ok(()));
        assert_eq!(
            check_payload_digest(&valid, "sha256:other"),
            Err(VerifyError::DigestMismatch(
                "payload signs sha256:abc, expected sha256:other".into()
            ))
        );
        for (payload, message) in [
            ("{}", "payload has no `critical`"),
            (r#"{"critical":{}}"#, "unexpected payload type ``"),
            (
                r#"{"critical":{"type":"other"}}"#,
                "unexpected payload type `other`",
            ),
            (
                r#"{"critical":{"type":"cosign container image signature"}}"#,
                "payload has no docker-manifest-digest",
            ),
            (
                r#"{"critical":{"type":"cosign container image signature","image":{"docker-manifest-digest":123}}}"#,
                "payload has no docker-manifest-digest",
            ),
        ] {
            assert_eq!(
                check_payload_digest(&sig(payload), "sha256:abc"),
                Err(VerifyError::Invalid(message.into())),
                "{payload}"
            );
        }
        assert!(matches!(
            check_payload_digest(&sig("{"), "sha256:abc"),
            Err(VerifyError::Invalid(message)) if message.starts_with("payload is not JSON:")
        ));
    }

    #[test]
    fn seconds_and_certificate_validity_boundaries() {
        assert_eq!(secs(UNIX_EPOCH), 0);
        assert_eq!(secs(UNIX_EPOCH + Duration::from_secs(42)), 42);
        assert_eq!(secs(UNIX_EPOCH - Duration::from_secs(42)), -42);

        let sig = fixture();
        let der = pem_to_der(&sig.annotations[ANN_CERTIFICATE], "CERTIFICATE").unwrap();
        let cert = Certificate::from_der(&der).unwrap();
        let validity = cert.tbs_certificate().validity();
        let start = cert_secs(&validity.not_before);
        let end = cert_secs(&validity.not_after);
        assert!(start < end);
        assert!(!cert_window_contains(&cert, start - 1));
        assert!(cert_window_contains(&cert, start));
        assert!(cert_window_contains(&cert, end));
        assert!(!cert_window_contains(&cert, end + 1));
    }

    #[test]
    fn certificate_chain_requires_signatures_and_a_verified_self_signed_root() {
        let sig = fixture();
        let leaf_der = fixture_certificate_der();
        let leaf = Certificate::from_der(&leaf_der).unwrap();
        let root = TrustedRoot::embedded();
        let t = integrated_time(&sig);
        assert!(verify_chain(&root, &leaf, t).is_ok());

        let bad_leaf = Certificate::from_der(&tamper_signature(&leaf_der)).unwrap();
        let mut matching_issuer_found = false;
        for ca in &root.cas {
            for der in &ca.certs {
                let issuer = Certificate::from_der(der).unwrap();
                let subject = issuer.tbs_certificate().subject().to_der().unwrap();
                if subject == leaf.tbs_certificate().issuer().to_der().unwrap() {
                    assert!(cert_signed_by(&leaf, &issuer).is_ok());
                    matching_issuer_found = true;
                    assert!(cert_signed_by(&bad_leaf, &issuer).is_err());
                }
            }
        }
        assert!(matching_issuer_found);
        assert!(verify_chain(&root, &bad_leaf, t).is_err());

        let mut rootless = TrustedRoot::embedded();
        for ca in &mut rootless.cas {
            ca.certs.retain(|der| {
                let cert = Certificate::from_der(der).unwrap();
                cert.tbs_certificate().subject().to_der().ok()
                    != cert.tbs_certificate().issuer().to_der().ok()
            });
        }
        assert!(verify_chain(&rootless, &leaf, t).is_err());
    }

    #[test]
    fn leaf_identity_requires_san_and_issuer_and_preserves_extension_precedence() {
        let original = fixture_certificate_der();
        let cert = Certificate::from_der(&original).unwrap();
        assert_eq!(
            leaf_identity(&cert).unwrap(),
            (FIXTURE_SAN.into(), FIXTURE_ISSUER.into())
        );

        let without_san = Certificate::from_der(&hide_extension(&original, OID_SAN)).unwrap();
        assert_eq!(
            leaf_identity(&without_san),
            Err(VerifyError::IdentityMismatch(
                "leaf certificate has no URI/email SAN".into()
            ))
        );
        let without_v1 = transform_extensions(&original, Some(OID_FULCIO_ISSUER_V1), None, &[]);
        let without_issuer =
            transform_extensions(&without_v1, Some(OID_FULCIO_ISSUER_V2), None, &[]);
        let without_issuer = Certificate::from_der(&without_issuer).unwrap();
        assert_eq!(
            leaf_identity(&without_issuer),
            Err(VerifyError::IdentityMismatch(
                "leaf certificate has no Fulcio OIDC issuer extension".into()
            ))
        );

        let without_v1 = transform_extensions(&original, Some(OID_FULCIO_ISSUER_V1), None, &[]);
        let without_v1_or_v2 =
            transform_extensions(&without_v1, Some(OID_FULCIO_ISSUER_V2), None, &[]);
        let v2_only = transform_extensions(
            &without_v1_or_v2,
            None,
            None,
            &[extension(
                OID_FULCIO_ISSUER_V2,
                &der_tlv(0x0c, FIXTURE_ISSUER.as_bytes()),
            )],
        );
        assert_eq!(
            leaf_identity(&Certificate::from_der(&v2_only).unwrap()).unwrap(),
            (FIXTURE_SAN.into(), FIXTURE_ISSUER.into())
        );

        let v1_extension = extension(OID_FULCIO_ISSUER_V1, b"https://v1.example");
        let v2_extension = extension(OID_FULCIO_ISSUER_V2, &der_tlv(0x0c, b"https://v2.example"));
        let v1_only = transform_extensions(&original, Some(OID_FULCIO_ISSUER_V2), None, &[]);
        assert_eq!(
            leaf_identity(&Certificate::from_der(&v1_only).unwrap())
                .unwrap()
                .1,
            FIXTURE_ISSUER
        );
        let v1_then_v2 = transform_extensions(&v1_only, None, None, &[v2_extension]);
        assert_eq!(
            leaf_identity(&Certificate::from_der(&v1_then_v2).unwrap())
                .unwrap()
                .1,
            "https://v2.example"
        );
        let v2_then_v1 = transform_extensions(&v2_only, None, None, &[v1_extension]);
        assert_eq!(
            leaf_identity(&Certificate::from_der(&v2_then_v1).unwrap())
                .unwrap()
                .1,
            FIXTURE_ISSUER
        );

        let uri_one = "https://first.example/identity";
        let mut uri_email = der_tlv(0x86, uri_one.as_bytes());
        uri_email.extend(der_tlv(0x86, b"https://second.example/identity"));
        uri_email.extend(der_tlv(0x81, b"ignored@example.com"));
        let san_with_uri_then_email = extension(OID_SAN, &der_tlv(0x30, &uri_email));
        let reordered_san = transform_extensions(
            &original,
            Some(OID_SAN),
            Some(&san_with_uri_then_email),
            &[],
        );
        assert_eq!(
            leaf_identity(&Certificate::from_der(&reordered_san).unwrap())
                .unwrap()
                .0,
            uri_one
        );

        let email_only = extension(OID_SAN, &der_tlv(0x30, &der_tlv(0x81, b"only@example.com")));
        let email_only = transform_extensions(&original, Some(OID_SAN), Some(&email_only), &[]);
        assert_eq!(
            leaf_identity(&Certificate::from_der(&email_only).unwrap())
                .unwrap()
                .0,
            "only@example.com"
        );
    }

    #[test]
    fn rekor_payload_hash_requires_matching_algorithm_and_value() {
        let payload = b"fixture payload";
        let hash = hex::encode(Sha256::digest(payload));
        let spec = |algorithm: &str, value: &str| serde_json::json!({"data": {"hash": {"algorithm": algorithm, "value": value}}});
        assert!(rekor_payload_hash_matches(&spec("sha256", &hash), payload));
        assert!(!rekor_payload_hash_matches(&spec("sha384", &hash), payload));
        assert!(!rekor_payload_hash_matches(&spec("sha256", "00"), payload));
    }

    #[test]
    fn keyless_future_skew_boundary_is_inclusive() {
        let sig = fixture();
        let integrated = u64::try_from(integrated_time(&sig)).unwrap();
        let root = TrustedRoot::embedded();
        let policy = crate::Policy::default_policy().images[0]
            .keyless
            .clone()
            .unwrap();
        let at_limit = UNIX_EPOCH + Duration::from_secs(integrated - SKEW_SECS as u64);
        assert!(verify_keyless(&root, &policy, &sig, at_limit).is_ok());
        assert_eq!(
            verify_keyless(&root, &policy, &sig, at_limit - Duration::from_secs(1)),
            Err(VerifyError::Tlog("integrated time is in the future".into()))
        );
    }
}
