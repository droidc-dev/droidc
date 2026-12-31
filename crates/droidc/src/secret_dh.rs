//! The Secret Service's encrypted transport, `dh-ietf1024-sha256-aes128-cbc-pkcs7`, for
//! [`crate::secrets`]: a Diffie-Hellman exchange in the 1024-bit group of RFC 2409, a key drawn
//! from the shared number with HKDF-SHA256, and each secret under AES-128 in CBC mode.
//!
//! It keeps nothing from anyone: both ends are programs of the one user on the one session bus,
//! which already carries the `plain` transport. It is here because some clients (Python's
//! SecretStorage, Rust's keyring) speak nothing else. So the arithmetic is the plain kind, not the
//! constant-time kind.

use aes::cipher::{BlockDecrypt, BlockEncrypt, KeyInit};
use sha2::{Digest, Sha256};

pub const ALGORITHM: &str = "dh-ietf1024-sha256-aes128-cbc-pkcs7";
/// The group's size, and so a public key's, in bytes.
pub const SIZE: usize = 128;
const LIMBS: usize = SIZE / 4;
const BLOCK: usize = 16;

/// The Second Oakley Group's prime (RFC 2409, 6.2), most significant byte first. Its generator is 2.
const PRIME: [u8; SIZE] = [
    0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xC9, 0x0F, 0xDA, 0xA2, 0x21, 0x68, 0xC2, 0x34,
    0xC4, 0xC6, 0x62, 0x8B, 0x80, 0xDC, 0x1C, 0xD1, 0x29, 0x02, 0x4E, 0x08, 0x8A, 0x67, 0xCC, 0x74,
    0x02, 0x0B, 0xBE, 0xA6, 0x3B, 0x13, 0x9B, 0x22, 0x51, 0x4A, 0x08, 0x79, 0x8E, 0x34, 0x04, 0xDD,
    0xEF, 0x95, 0x19, 0xB3, 0xCD, 0x3A, 0x43, 0x1B, 0x30, 0x2B, 0x0A, 0x6D, 0xF2, 0x5F, 0x14, 0x37,
    0x4F, 0xE1, 0x35, 0x6D, 0x6D, 0x51, 0xC2, 0x45, 0xE4, 0x85, 0xB5, 0x76, 0x62, 0x5E, 0x7E, 0xC6,
    0xF4, 0x4C, 0x42, 0xE9, 0xA6, 0x37, 0xED, 0x6B, 0x0B, 0xFF, 0x5C, 0xB6, 0xF4, 0x06, 0xB7, 0xED,
    0xEE, 0x38, 0x6B, 0xFB, 0x5A, 0x89, 0x9F, 0xA5, 0xAE, 0x9F, 0x24, 0x11, 0x7C, 0x4B, 0x1F, 0xE6,
    0x49, 0x28, 0x66, 0x51, 0xEC, 0xE6, 0x53, 0x81, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF,
];

/// A number below 2^1024, least significant limb first.
type Num = [u32; LIMBS];

/// From bytes, most significant first; `None` for more than fit.
fn num(bytes: &[u8]) -> Option<Num> {
    let bytes = &bytes[bytes.iter().take_while(|b| **b == 0).count()..];
    if bytes.len() > SIZE {
        return None;
    }
    let mut n = [0u32; LIMBS];
    for (i, b) in bytes.iter().rev().enumerate() {
        n[i / 4] |= u32::from(*b) << (8 * (i % 4));
    }
    Some(n)
}

fn bytes(n: &Num) -> [u8; SIZE] {
    let mut out = [0u8; SIZE];
    for (i, limb) in n.iter().enumerate() {
        out[SIZE - 4 * i - 4..SIZE - 4 * i].copy_from_slice(&limb.to_be_bytes());
    }
    out
}

fn less(a: &Num, b: &Num) -> bool {
    for i in (0..LIMBS).rev() {
        if a[i] != b[i] {
            return a[i] < b[i];
        }
    }
    false
}

/// `a - b`, for `a >= b`.
fn sub(a: &mut Num, b: &Num) {
    let mut borrow = 0u64;
    for i in 0..LIMBS {
        let d = u64::from(a[i])
            .wrapping_sub(u64::from(b[i]))
            .wrapping_sub(borrow);
        a[i] = d as u32;
        borrow = (d >> 63) & 1;
    }
}

/// `2a mod p`, for `a < p`.
fn double(a: &mut Num, p: &Num) {
    let top = a[LIMBS - 1] >> 31;
    for i in (1..LIMBS).rev() {
        a[i] = (a[i] << 1) | (a[i - 1] >> 31);
    }
    a[0] <<= 1;
    if top == 1 || !less(a, p) {
        sub(a, p);
    }
}

/// `a + b mod p`, for both below `p`.
fn add(a: &mut Num, b: &Num, p: &Num) {
    let mut carry = 0u64;
    for i in 0..LIMBS {
        let s = u64::from(a[i]) + u64::from(b[i]) + carry;
        a[i] = s as u32;
        carry = s >> 32;
    }
    if carry == 1 || !less(a, p) {
        sub(a, p);
    }
}

/// `a * b mod p`, a bit of `b` at a time.
fn mul(a: &Num, b: &Num, p: &Num) -> Num {
    let mut out = [0u32; LIMBS];
    for i in (0..LIMBS * 32).rev() {
        double(&mut out, p);
        if (b[i / 32] >> (i % 32)) & 1 == 1 {
            add(&mut out, a, p);
        }
    }
    out
}

/// `base ^ exponent mod p`, for `base < p`.
fn power(base: &Num, exponent: &Num, p: &Num) -> Num {
    let mut out = [0u32; LIMBS];
    out[0] = 1;
    for i in (0..LIMBS * 32).rev() {
        out = mul(&out, &out, p);
        if (exponent[i / 32] >> (i % 32)) & 1 == 1 {
            out = mul(&out, base, p);
        }
    }
    out
}

fn hmac(key: &[u8], message: &[u8]) -> [u8; 32] {
    let mut block = [0u8; 64];
    if key.len() > 64 {
        block[..32].copy_from_slice(&Sha256::digest(key));
    } else {
        block[..key.len()].copy_from_slice(key);
    }
    let inner = Sha256::new()
        .chain_update(block.map(|b| b ^ 0x36))
        .chain_update(message)
        .finalize();
    Sha256::new()
        .chain_update(block.map(|b| b ^ 0x5c))
        .chain_update(inner)
        .finalize()
        .into()
}

/// HKDF-SHA256 (RFC 5869) with no salt and no info, for the 16 bytes of an AES-128 key.
fn derive(shared: &[u8]) -> [u8; BLOCK] {
    let prk = hmac(&[0u8; 32], shared);
    let okm = hmac(&prk, &[1]);
    let mut key = [0u8; BLOCK];
    key.copy_from_slice(&okm[..BLOCK]);
    key
}

/// Fills `buf` from the kernel.
///
/// # Errors
/// `/dev/urandom` couldn't be read.
pub fn random(buf: &mut [u8]) -> std::io::Result<()> {
    use std::io::Read as _;
    std::fs::File::open("/dev/urandom")?.read_exact(buf)
}

/// This side of an exchange: what to send the other, and the key the two then share.
///
/// # Errors
/// No random numbers, or `theirs` isn't a public key of this group.
pub fn exchange(theirs: &[u8]) -> std::io::Result<([u8; SIZE], [u8; BLOCK])> {
    let mut secret = [0u8; SIZE];
    random(&mut secret)?;
    exchange_with(theirs, &secret)
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidInput, "not a public key"))
}

/// [`exchange`] with this side's private number given: 1024 bits, of which the top is dropped.
#[must_use]
pub fn exchange_with(theirs: &[u8], secret: &[u8; SIZE]) -> Option<([u8; SIZE], [u8; BLOCK])> {
    let p = num(&PRIME)?;
    let theirs = num(theirs)?;
    // 0, 1 and p-1 would make the shared number one anybody can name.
    let mut top = p;
    top[0] -= 1;
    let mut one = [0u32; LIMBS];
    one[0] = 1;
    if !less(&one, &theirs) || !less(&theirs, &top) {
        return None;
    }
    let mut x = num(secret)?;
    x[LIMBS - 1] &= 0x7fff_ffff;
    let mut two = [0u32; LIMBS];
    two[0] = 2;
    let ours = bytes(&power(&two, &x, &p));
    // The whole 128 bytes, leading zeros and all, as the other implementations do.
    let shared = bytes(&power(&theirs, &x, &p));
    Some((ours, derive(&shared)))
}

/// `plain` under `key`: the 16 bytes it was started with, and the padded, encrypted blocks.
///
/// # Errors
/// No random numbers.
pub fn seal(key: &[u8; BLOCK], plain: &[u8]) -> std::io::Result<(Vec<u8>, Vec<u8>)> {
    let mut iv = [0u8; BLOCK];
    random(&mut iv)?;
    Ok((iv.to_vec(), seal_with(key, &iv, plain)))
}

#[must_use]
pub fn seal_with(key: &[u8; BLOCK], iv: &[u8; BLOCK], plain: &[u8]) -> Vec<u8> {
    let cipher = aes::Aes128::new(key.into());
    let pad = BLOCK - plain.len() % BLOCK;
    let mut data = plain.to_vec();
    data.resize(plain.len() + pad, pad as u8);
    let mut last = *iv;
    for start in (0..data.len()).step_by(BLOCK) {
        let chunk = &mut data[start..start + BLOCK];
        for (b, l) in chunk.iter_mut().zip(last) {
            *b ^= l;
        }
        cipher.encrypt_block(chunk.into());
        last.copy_from_slice(chunk);
    }
    data
}

/// What `sealed` holds; `None` when it isn't whole blocks under this key and `iv`.
#[must_use]
pub fn open(key: &[u8; BLOCK], iv: &[u8], sealed: &[u8]) -> Option<Vec<u8>> {
    if iv.len() != BLOCK || sealed.is_empty() || !sealed.len().is_multiple_of(BLOCK) {
        return None;
    }
    let cipher = aes::Aes128::new(key.into());
    let mut data = sealed.to_vec();
    let mut last = [0u8; BLOCK];
    last.copy_from_slice(iv);
    for start in (0..data.len()).step_by(BLOCK) {
        let chunk = &mut data[start..start + BLOCK];
        let mut next = [0u8; BLOCK];
        next.copy_from_slice(chunk);
        cipher.decrypt_block(chunk.into());
        for (b, l) in chunk.iter_mut().zip(last) {
            *b ^= l;
        }
        last = next;
    }
    let pad = usize::from(*data.last()?);
    if pad == 0
        || pad > BLOCK
        || data[data.len() - pad..]
            .iter()
            .any(|b| usize::from(*b) != pad)
    {
        return None;
    }
    data.truncate(data.len() - pad);
    Some(data)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unhex(s: &str) -> Vec<u8> {
        hex::decode(s).unwrap()
    }

    /// Against Python's `pow` and `hmac`, and OpenSSL's `enc -aes-128-cbc`.
    #[test]
    fn the_exchange_and_the_cipher_match_other_implementations() {
        let mut secret = [0u8; SIZE];
        for (i, b) in secret.iter_mut().enumerate() {
            *b = ((i * 7 + 3) % 256) as u8;
        }
        let theirs = unhex(
            "af9e189839a7588ce318bc1e2c16a4dbeffdfaea2f5d1abf3b2f3ca8d75ea9ce2d884d63029bfb16cd25c146e472d10d\
             002c20164f989293413ea1528e82487582b290bf2aa4d8fe5075bc6eb6243f98ea99aa8fc5c9c17543bc05a6667674d0\
             c02b33da98c14b7c3f0d63b0bc12691b65067ec06208f1f09095813d910c13fa",
        );
        let (ours, key) = exchange_with(&theirs, &secret).unwrap();
        assert_eq!(
            hex::encode(ours),
            "7b1d7d3188d79522e49e1ef8a54a32403fa559965ff46561a8d12fc1f79273e70b2c6ea601992ec15910b87dffa61090\
             4bdbc2bdd35b13c95a0d7cb40a0d62720f4a904259982b507d9981f4eedb7371db1336d26e29d58e2d2da00d7928a64c\
             adc4eb683c04df21ac4f5f71174805326a640a789679de2fc1b3ed28d2c9ba71"
        );
        assert_eq!(hex::encode(key), "0eea0688043260834edb94c2b354b1c7");

        let iv: [u8; 16] = std::array::from_fn(|i| i as u8);
        let sealed = seal_with(&key, &iv, b"correct horse battery");
        assert_eq!(
            hex::encode(&sealed),
            "3c3f3d5609ef26e2eee8835c5fb93d54f4ba303a5d4968bc39a17a72bfc819d3"
        );
        assert_eq!(open(&key, &iv, &sealed).unwrap(), b"correct horse battery");
    }

    #[test]
    fn both_ends_come_to_the_same_key() {
        let (a, b) = ([0x11u8; SIZE], [0x7eu8; SIZE]);
        // Each side's public key comes from an exchange with any valid key.
        let (pub_a, _) = exchange_with(&[2], &a).unwrap();
        let (pub_b, key_b) = exchange_with(&pub_a, &b).unwrap();
        let (_, key_a) = exchange_with(&pub_b, &a).unwrap();
        assert_eq!(key_a, key_b);
    }

    #[test]
    fn what_is_no_key_or_no_secret_is_refused() {
        let x = [5u8; SIZE];
        let mut p_less_one = PRIME;
        p_less_one[SIZE - 1] -= 1;
        for bad in [&[][..], &[0], &[1], &PRIME, &p_less_one, &[1u8; SIZE + 1]] {
            assert!(exchange_with(bad, &x).is_none(), "{bad:?}");
        }
        let key = [9u8; 16];
        let iv = [0u8; 16];
        // Whole blocks, every length: a full block of padding after 16 bytes.
        for n in [0usize, 1, 15, 16, 17, 100] {
            let plain = vec![0xabu8; n];
            let sealed = seal_with(&key, &iv, &plain);
            assert_eq!(sealed.len(), (n / 16 + 1) * 16);
            assert_eq!(open(&key, &iv, &sealed).unwrap(), plain);
        }
        let sealed = seal_with(&key, &iv, b"secret");
        assert!(open(&[8u8; 16], &iv, &sealed).is_none());
        assert!(open(&key, &iv[..8], &sealed).is_none());
        assert!(open(&key, &iv, &sealed[..15]).is_none());
        assert!(open(&key, &iv, &[]).is_none());
    }
}
