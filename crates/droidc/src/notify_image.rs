//! Notification images the guest sends as bytes, written where the host can read them.
//!
//! `image-data` (raw pixels) and an icon's bytes can't ride in a `notify` line, so they are written to
//! `$XDG_RUNTIME_DIR/droidc/notifications/<name>.png` and the line carries the path (`image`). `<name>`
//! is the notification's key with everything but `A-Za-z0-9_-` written as `%XX`, so a key never makes
//! a subdirectory. Raw pixels are encoded as PNG here (no new dependency); bytes the guest already
//! encoded are kept only when they are a PNG.

use flate2::write::ZlibEncoder;
use flate2::{Compression, Crc};
use std::io::Write;
use std::path::{Path, PathBuf};

/// Largest side, in pixels. The host decodes at most 512 px; this only bounds what is written.
const MAX_SIDE: u32 = 2048;
/// Largest file written.
const MAX_BYTES: usize = 8 * 1024 * 1024;
const PNG_MAGIC: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];
/// A name longer than this is replaced by its SHA-256.
const MAX_NAME: usize = 120;

/// Raw pixels as `image-data` gives them.
#[derive(Debug, Clone, PartialEq)]
pub struct Raw {
    pub width: i32,
    pub height: i32,
    pub rowstride: i32,
    pub has_alpha: bool,
    pub bits: i32,
    pub channels: i32,
    pub data: Vec<u8>,
}

/// An image the guest sent as bytes.
#[derive(Debug, Clone, PartialEq)]
pub enum Bytes {
    Pixels(Raw),
    /// Already encoded (a `GIcon`'s `bytes`).
    Encoded(Vec<u8>),
}

fn chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
    let len = u32::try_from(data.len()).unwrap_or(u32::MAX);
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(kind);
    out.extend_from_slice(data);
    let mut crc = Crc::new();
    crc.update(kind);
    crc.update(data);
    out.extend_from_slice(&crc.sum().to_be_bytes());
}

/// A PNG of `raw`, or `None` when it isn't 8-bit RGB(A), is too big, or its buffer is too short.
pub fn encode(raw: &Raw) -> Option<Vec<u8>> {
    let w = u32::try_from(raw.width)
        .ok()
        .filter(|w| (1..=MAX_SIDE).contains(w))?;
    let h = u32::try_from(raw.height)
        .ok()
        .filter(|h| (1..=MAX_SIDE).contains(h))?;
    let channels = usize::try_from(raw.channels)
        .ok()
        .filter(|c| *c == 3 || *c == 4)?;
    if raw.bits != 8 || (channels == 4) != raw.has_alpha {
        return None;
    }
    let (w, h) = (w as usize, h as usize);
    let stride = usize::try_from(raw.rowstride).ok()?;
    let row = w.checked_mul(channels)?;
    if stride < row {
        return None;
    }
    // The last row needs no padding.
    let need = stride.checked_mul(h - 1)?.checked_add(row)?;
    if raw.data.len() < need || row.checked_add(1)?.checked_mul(h)? > MAX_BYTES {
        return None;
    }
    let mut z = ZlibEncoder::new(Vec::new(), Compression::fast());
    for y in 0..h {
        z.write_all(&[0]).ok()?;
        z.write_all(&raw.data[y * stride..y * stride + row]).ok()?;
    }
    let idat = z.finish().ok()?;
    let mut ihdr = Vec::with_capacity(13);
    ihdr.extend_from_slice(&u32::try_from(w).ok()?.to_be_bytes());
    ihdr.extend_from_slice(&u32::try_from(h).ok()?.to_be_bytes());
    ihdr.extend_from_slice(&[8, if channels == 4 { 6 } else { 2 }, 0, 0, 0]);
    let mut out = Vec::with_capacity(idat.len() + 64);
    out.extend_from_slice(&PNG_MAGIC);
    chunk(&mut out, b"IHDR", &ihdr);
    chunk(&mut out, b"IDAT", &idat);
    chunk(&mut out, b"IEND", &[]);
    (out.len() <= MAX_BYTES).then_some(out)
}

/// The PNG to write for `bytes`, if it is one.
pub fn to_png(bytes: &Bytes) -> Option<Vec<u8>> {
    match bytes {
        Bytes::Pixels(raw) => encode(raw),
        Bytes::Encoded(b) => (b.len() <= MAX_BYTES && b.starts_with(&PNG_MAGIC)).then(|| b.clone()),
    }
}

/// `$XDG_RUNTIME_DIR/droidc/notifications`, when there is a runtime dir.
pub fn dir() -> Option<PathBuf> {
    let r = std::env::var_os("XDG_RUNTIME_DIR").filter(|r| !r.is_empty())?;
    Some(PathBuf::from(r).join("droidc").join("notifications"))
}

/// The file name for a key: `fdo:7` is `fdo%3A7.png`.
pub fn file_name(key: &str) -> String {
    let mut name = String::with_capacity(key.len() + 4);
    for b in key.bytes() {
        if b.is_ascii_alphanumeric() || b == b'_' || b == b'-' {
            name.push(char::from(b));
        } else {
            let _ = std::fmt::Write::write_fmt(&mut name, format_args!("%{b:02X}"));
        }
    }
    if name.len() > MAX_NAME {
        use sha2::{Digest, Sha256};
        name = hex::encode(Sha256::digest(key.as_bytes()));
    }
    name + ".png"
}

/// Writes `png` for `key` in `dir` (made private if new), through a temporary file so the host never
/// reads half of it. Returns the final path.
pub fn store(dir: &Path, key: &str, png: &[u8]) -> Option<PathBuf> {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
        .ok()?;
    let path = dir.join(file_name(key));
    let tmp = dir.join(format!(".{}.tmp", file_name(key)));
    std::fs::write(&tmp, png).ok()?;
    // Readable by the host's process, which runs as the same user.
    let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
    if std::fs::rename(&tmp, &path).is_err() {
        let _ = std::fs::remove_file(&tmp);
        return None;
    }
    Some(path)
}

/// Removes the file for `key`, if any.
pub fn remove(dir: &Path, key: &str) {
    let _ = std::fs::remove_file(dir.join(file_name(key)));
}

/// Empties `dir`: the link starts with no notifications, so nothing in it is still shown.
pub fn prune(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for e in entries.flatten() {
        if e.file_type().is_ok_and(|t| t.is_file()) {
            let _ = std::fs::remove_file(e.path());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    fn raw(w: i32, h: i32, stride: i32, alpha: bool, data: Vec<u8>) -> Raw {
        Raw {
            width: w,
            height: h,
            rowstride: stride,
            has_alpha: alpha,
            bits: 8,
            channels: if alpha { 4 } else { 3 },
            data,
        }
    }

    /// Pulls the scanlines back out of a PNG made by [`encode`].
    fn decode(png: &[u8]) -> (u32, u32, u8, Vec<u8>) {
        assert_eq!(&png[..8], &PNG_MAGIC);
        let mut at = 8;
        let (mut w, mut h, mut ty) = (0, 0, 0);
        let mut idat = Vec::new();
        let mut ended = false;
        while at < png.len() {
            let len = u32::from_be_bytes(png[at..at + 4].try_into().unwrap()) as usize;
            let kind = &png[at + 4..at + 8];
            let data = &png[at + 8..at + 8 + len];
            let mut crc = Crc::new();
            crc.update(kind);
            crc.update(data);
            let want = u32::from_be_bytes(png[at + 8 + len..at + 12 + len].try_into().unwrap());
            assert_eq!(crc.sum(), want, "crc of {}", String::from_utf8_lossy(kind));
            match kind {
                b"IHDR" => {
                    w = u32::from_be_bytes(data[0..4].try_into().unwrap());
                    h = u32::from_be_bytes(data[4..8].try_into().unwrap());
                    assert_eq!(data[8], 8);
                    ty = data[9];
                }
                b"IDAT" => idat.extend_from_slice(data),
                b"IEND" => ended = true,
                _ => panic!("unexpected chunk"),
            }
            at += 12 + len;
        }
        assert!(ended);
        let mut raw = Vec::new();
        flate2::read::ZlibDecoder::new(&idat[..])
            .read_to_end(&mut raw)
            .unwrap();
        (w, h, ty, raw)
    }

    #[test]
    fn rgb_pixels_become_a_png_without_the_row_padding() {
        // 2x2 RGB with a rowstride of 8 (2 padding bytes per row).
        let data = vec![1, 2, 3, 4, 5, 6, 9, 9, 7, 8, 9, 10, 11, 12, 9, 9];
        let png = encode(&raw(2, 2, 8, false, data)).unwrap();
        let (w, h, ty, scan) = decode(&png);
        assert_eq!((w, h, ty), (2, 2, 2));
        assert_eq!(scan, vec![0, 1, 2, 3, 4, 5, 6, 0, 7, 8, 9, 10, 11, 12]);
    }

    #[test]
    fn the_last_row_needs_no_padding_and_rgba_is_color_type_6() {
        // 1x2 RGBA, rowstride 6: the second row is only 4 bytes long.
        let data = vec![1, 2, 3, 4, 0, 0, 5, 6, 7, 8];
        let png = encode(&raw(1, 2, 6, true, data)).unwrap();
        let (w, h, ty, scan) = decode(&png);
        assert_eq!((w, h, ty), (1, 2, 6));
        assert_eq!(scan, vec![0, 1, 2, 3, 4, 0, 5, 6, 7, 8]);
    }

    #[test]
    fn bad_pixels_are_refused() {
        let ok = raw(2, 1, 6, false, vec![0; 6]);
        assert!(encode(&ok).is_some());
        let mut r = ok.clone();
        r.data.pop();
        assert!(encode(&r).is_none(), "short buffer");
        let mut r = ok.clone();
        r.rowstride = 5;
        assert!(encode(&r).is_none(), "stride below the row");
        let mut r = ok.clone();
        r.bits = 16;
        assert!(encode(&r).is_none());
        let mut r = ok.clone();
        r.has_alpha = true;
        assert!(encode(&r).is_none(), "alpha flag against channels");
        let mut r = ok.clone();
        r.channels = 1;
        assert!(encode(&r).is_none());
        let mut r = ok.clone();
        r.width = 0;
        assert!(encode(&r).is_none());
        let mut r = ok.clone();
        r.height = -1;
        assert!(encode(&r).is_none());
        let mut r = ok;
        r.width = i32::try_from(MAX_SIDE).unwrap() + 1;
        r.rowstride = i32::MAX;
        assert!(encode(&r).is_none(), "too wide");
        let big = i32::try_from(MAX_SIDE).unwrap();
        let side = raw(big, 1, big * 3, false, vec![0; (big * 3) as usize]);
        assert!(encode(&side).is_some(), "the largest side is allowed");
        let tall = raw(1, big, 3, false, vec![0; 3 * big as usize]);
        assert!(encode(&tall).is_some());
        let mut over = tall;
        over.height = big + 1;
        over.data = vec![0; 3 * (big as usize + 1)];
        assert!(encode(&over).is_none(), "too tall");
    }

    #[test]
    fn encoded_bytes_count_only_when_they_are_a_png() {
        let mut png = PNG_MAGIC.to_vec();
        png.extend_from_slice(b"rest");
        assert_eq!(to_png(&Bytes::Encoded(png.clone())), Some(png));
        assert_eq!(to_png(&Bytes::Encoded(b"\xff\xd8\xff jpeg".to_vec())), None);
        assert_eq!(to_png(&Bytes::Encoded(Vec::new())), None);
        assert!(to_png(&Bytes::Pixels(raw(1, 1, 3, false, vec![1, 2, 3]))).is_some());
    }

    #[test]
    fn keys_make_flat_file_names() {
        assert_eq!(file_name("fdo:7"), "fdo%3A7.png");
        assert_eq!(
            file_name("gtk:org.gnome.Fractal/m-1_x"),
            "gtk%3Aorg%2Egnome%2EFractal%2Fm-1_x.png"
        );
        assert!(!file_name("tag:../../x/y").contains('/'));
        let long = file_name(&"k".repeat(500));
        assert_eq!(long.len(), 64 + 4);
        assert_ne!(long, file_name(&"k".repeat(501)));
    }

    #[test]
    fn files_are_written_whole_private_and_removable() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("droidc").join("notifications");
        let p = store(&dir, "fdo:7", b"one").unwrap();
        assert_eq!(p, dir.join("fdo%3A7.png"));
        assert_eq!(std::fs::read(&p).unwrap(), b"one");
        assert_eq!(
            std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777,
            0o700
        );
        // Replaced, with no temporary file left.
        store(&dir, "fdo:7", b"two").unwrap();
        assert_eq!(std::fs::read(&p).unwrap(), b"two");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        store(&dir, "fdo:8", b"x").unwrap();
        remove(&dir, "fdo:7");
        assert!(!p.exists());
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        prune(&dir);
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
        prune(&tmp.path().join("missing"));
    }
}
