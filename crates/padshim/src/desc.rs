//! What a placeholder says about its controller, and the answers to evdev's ioctls. Safe Rust.

/// Starts every placeholder; the 1 is the format.
pub const MAGIC: &[u8] = b"selkie-pad 1 ";
/// The most a placeholder is read.
pub const MAX: usize = 256;

pub const EV_KEY: u8 = 0x01;
pub const EV_ABS: u8 = 0x03;
pub const EV_FF: u8 = 0x15;
pub const FF_RUMBLE: u16 = 0x50;
/// Effects a program may have uploaded at once.
pub const EFFECTS: i32 = 16;

/// Records only this library and the host exchange, in `input_event`'s type: who is opening, a
/// rumble effect's strength, and an effect forgotten.
pub const HELLO: u16 = 0x7f00;
pub const UPLOAD: u16 = 0x7f01;
pub const ERASE: u16 = 0x7f02;

/// Size of `struct input_event` on 64-bit Linux: a 16-byte time, type, code, value.
pub const EVENT: usize = 24;

/// The buttons and axes of every controller, as `droidc gamepad` makes them.
pub const BUTTONS: [u16; 13] = [
    0x130, 0x131, 0x133, 0x134, 0x136, 0x137, 0x138, 0x139, 0x13a, 0x13b, 0x13c, 0x13d, 0x13e,
];
pub const AXES: [(u16, i32, i32, i32); 8] = [
    (0x00, -32768, 32767, 128),
    (0x01, -32768, 32767, 128),
    (0x03, -32768, 32767, 128),
    (0x04, -32768, 32767, 128),
    (0x02, 0, 255, 0),
    (0x05, 0, 255, 0),
    (0x10, -1, 1, 0),
    (0x11, -1, 1, 0),
];

/// One controller, from its placeholder:
/// `selkie-pad 1 ID VENDOR PRODUCT TOKEN NAME...` (ids in hex, the token 32 hex digits).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Desc {
    pub id: i32,
    pub vendor: u16,
    pub product: u16,
    /// What the host wrote for this container alone; sent back so it knows who is opening.
    pub token: [u8; 16],
    pub name: [u8; 80],
    pub name_len: usize,
}

fn hex(b: &[u8]) -> Option<u32> {
    if b.is_empty() || b.len() > 8 {
        return None;
    }
    b.iter()
        .try_fold(0u32, |n, c| Some(n << 4 | (*c as char).to_digit(16)?))
}

/// Allocates nothing: it runs inside `open`.
#[must_use]
pub fn parse(file: &[u8]) -> Option<Desc> {
    let rest = file.strip_prefix(MAGIC)?;
    let line = &rest[..rest.iter().position(|b| *b == b'\n').unwrap_or(rest.len())];
    let mut words = line.splitn(5, |b| *b == b' ');
    let id = std::str::from_utf8(words.next()?).ok()?.parse().ok()?;
    let vendor = u16::try_from(hex(words.next()?)?).ok()?;
    let product = u16::try_from(hex(words.next()?)?).ok()?;
    let t = words.next()?;
    if t.len() != 32 {
        return None;
    }
    let mut token = [0u8; 16];
    for (i, pair) in t.chunks_exact(2).enumerate() {
        token[i] = u8::try_from(hex(pair)?).ok()?;
    }
    let n = words.next().unwrap_or(b"Game controller");
    let mut name = [0u8; 80];
    let name_len = n.len().min(79);
    name[..name_len].copy_from_slice(&n[..name_len]);
    Some(Desc {
        id,
        vendor,
        product,
        token,
        name,
        name_len,
    })
}

/// `eventN`'s N for a path under `dir` (which ends in `/`).
#[must_use]
pub fn node(dir: &[u8], path: &[u8]) -> Option<u32> {
    let n = path.strip_prefix(dir)?.strip_prefix(b"event")?;
    if n.is_empty() || n.len() > 4 || !n.iter().all(u8::is_ascii_digit) {
        return None;
    }
    std::str::from_utf8(n).ok()?.parse().ok()
}

/// An `input_event` with no time.
#[must_use]
pub fn record(kind: u16, code: u16, value: i32) -> [u8; EVENT] {
    let mut r = [0u8; EVENT];
    r[16..18].copy_from_slice(&kind.to_le_bytes());
    r[18..20].copy_from_slice(&code.to_le_bytes());
    r[20..24].copy_from_slice(&value.to_le_bytes());
    r
}

/// The first record on the socket: the token where the time would be, and the controller.
#[must_use]
pub fn hello(d: &Desc) -> [u8; EVENT] {
    let mut r = record(HELLO, 1, d.id);
    r[..16].copy_from_slice(&d.token);
    r
}

/// A rumble effect's strength and length as one value: strong and weak in a byte each, then the
/// milliseconds.
#[must_use]
pub fn upload(strong: u16, weak: u16, ms: u16) -> i32 {
    (u32::from(strong >> 8) | u32::from(weak >> 8) << 8 | u32::from(ms) << 16) as i32
}

fn set(bits: &mut [u8], bit: u16) {
    if let Some(b) = bits.get_mut(usize::from(bit / 8)) {
        *b |= 1 << (bit % 8);
    }
}

fn put(out: &mut [u8], at: usize, v: &[u8]) {
    if let Some(to) = out.get_mut(at..at + v.len()) {
        to.copy_from_slice(v);
    }
}

/// Answers an evdev ioctl that reads (`nr` is its number, `out` the caller's buffer, zeroed
/// here): what `ioctl` returns, or the errno.
pub fn answer(d: &Desc, nr: u8, out: &mut [u8]) -> Result<i32, i32> {
    out.fill(0);
    let len = i32::try_from(out.len()).unwrap_or(i32::MAX);
    match nr {
        // EVIOCGVERSION
        0x01 => put(out, 0, &0x0001_0001i32.to_le_bytes()),
        // EVIOCGID: bus (USB), vendor, product, version
        0x02 => {
            put(out, 0, &3u16.to_le_bytes());
            put(out, 2, &d.vendor.to_le_bytes());
            put(out, 4, &d.product.to_le_bytes());
            put(out, 6, &1u16.to_le_bytes());
        }
        // EVIOCGNAME
        0x06 => {
            let n = d.name_len.min(out.len().saturating_sub(1));
            out[..n].copy_from_slice(&d.name[..n]);
            return Ok(i32::try_from(n + 1).unwrap_or(len).min(len));
        }
        // EVIOCGPHYS, EVIOCGUNIQ: it has none
        0x07 | 0x08 => return Err(libc::ENOENT),
        // EVIOCGPROP, EVIOCGKEY, EVIOCGLED, EVIOCGSND, EVIOCGSW: nothing set, nothing held
        0x09 | 0x18..=0x1b => return Ok(len),
        // EVIOCGEFFECTS
        0x84 => put(out, 0, &EFFECTS.to_le_bytes()),
        // EVIOCGBIT(type)
        0x20..=0x3f => {
            match nr - 0x20 {
                0 => {
                    for kind in [0, EV_KEY, EV_ABS, EV_FF] {
                        set(out, u16::from(kind));
                    }
                }
                EV_KEY => BUTTONS.iter().for_each(|b| set(out, *b)),
                EV_ABS => AXES.iter().for_each(|a| set(out, a.0)),
                EV_FF => set(out, FF_RUMBLE),
                _ => {}
            }
            return Ok(len);
        }
        // EVIOCGABS(axis): value, minimum, maximum, fuzz, flat, resolution
        0x40..=0x7f => {
            let (_, least, most, flat) = AXES
                .iter()
                .find(|a| a.0 == u16::from(nr - 0x40))
                .ok_or(libc::EINVAL)?;
            put(out, 4, &least.to_le_bytes());
            put(out, 8, &most.to_le_bytes());
            put(out, 16, &flat.to_le_bytes());
        }
        _ => return Err(libc::EINVAL),
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    const FILE: &[u8] =
        b"selkie-pad 1 7 045e 028e 000102030405060708090a0b0c0d0e0f Xbox Wireless Controller\n";

    #[test]
    fn a_placeholder_is_read() {
        let d = parse(FILE).unwrap();
        assert_eq!((d.id, d.vendor, d.product), (7, 0x045e, 0x028e));
        assert_eq!(d.token[15], 0x0f);
        assert_eq!(&d.name[..d.name_len], b"Xbox Wireless Controller");
        for bad in [
            &b""[..],
            b"selkie-pad 2 7 045e 028e 000102030405060708090a0b0c0d0e0f n",
            b"selkie-pad 1 x 045e 028e 000102030405060708090a0b0c0d0e0f n",
            b"selkie-pad 1 7 045e 028e 0001 n",
            b"selkie-pad 1 7 12345 028e 000102030405060708090a0b0c0d0e0f n",
            b"\x7fELF",
        ] {
            assert_eq!(parse(bad), None);
        }
    }

    #[test]
    fn only_event_nodes_in_the_directory_count() {
        assert_eq!(node(b"/dev/input/", b"/dev/input/event12"), Some(12));
        for bad in [
            &b"/dev/input/js0"[..],
            b"/dev/input/event",
            b"/dev/input/event1x",
            b"/dev/input/event12345",
            b"/dev/input/by-id/event1",
            b"/etc/event1",
        ] {
            assert_eq!(node(b"/dev/input/", bad), None);
        }
    }

    #[test]
    fn the_questions_a_game_asks_are_answered() {
        let d = parse(FILE).unwrap();
        let mut id = [0xffu8; 8];
        assert_eq!(answer(&d, 0x02, &mut id), Ok(0));
        assert_eq!(id, [3, 0, 0x5e, 0x04, 0x8e, 0x02, 1, 0]);
        let mut name = [0u8; 256];
        assert_eq!(answer(&d, 0x06, &mut name), Ok(25));
        assert_eq!(&name[..25], b"Xbox Wireless Controller\0");
        let mut short = [0xffu8; 5];
        assert_eq!(answer(&d, 0x06, &mut short), Ok(5));
        assert_eq!(&short, b"Xbox\0");
        // Which kinds of event: SYN, KEY, ABS and FF.
        let mut kinds = [0u8; 4];
        assert_eq!(answer(&d, 0x20, &mut kinds), Ok(4));
        assert_eq!(kinds, [0b0000_1011, 0, 0b0010_0000, 0]);
        let mut keys = [0u8; 96];
        assert_eq!(answer(&d, 0x21, &mut keys), Ok(96));
        assert_eq!(keys[0x130 / 8], 0b1101_1011);
        assert_eq!(keys.iter().map(|b| b.count_ones()).sum::<u32>(), 13);
        let mut ff = [0u8; 16];
        answer(&d, 0x20 + EV_FF, &mut ff).unwrap();
        assert_eq!(ff[10], 1);
        // A stick's range, and a trigger's.
        let mut abs = [0u8; 24];
        assert_eq!(answer(&d, 0x40, &mut abs), Ok(0));
        assert_eq!(abs[4..8], (-32768i32).to_le_bytes());
        assert_eq!(abs[8..12], 32767i32.to_le_bytes());
        answer(&d, 0x45, &mut abs).unwrap();
        assert_eq!(abs[8..12], 255i32.to_le_bytes());
        assert_eq!(answer(&d, 0x46, &mut abs), Err(libc::EINVAL));
        assert_eq!(answer(&d, 0x08, &mut abs), Err(libc::ENOENT));
        let mut n = [0u8; 4];
        assert_eq!(answer(&d, 0x84, &mut n), Ok(0));
        assert_eq!(n, 16i32.to_le_bytes());
    }

    #[test]
    fn records_are_input_events() {
        let d = parse(FILE).unwrap();
        let h = hello(&d);
        assert_eq!(h[..16], d.token);
        assert_eq!(h[16..], [0x00, 0x7f, 1, 0, 7, 0, 0, 0]);
        assert_eq!(upload(0xffff, 0x8000, 250), 0x00fa_80ff);
        assert_eq!(record(UPLOAD, 3, 5)[16..], [0x01, 0x7f, 3, 0, 5, 0, 0, 0]);
    }
}
