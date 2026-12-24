//! Game controllers for a root-mode container: `droidc gamepad --join PIDFILE`, run as root.
//!
//! The host has the controllers (on Android, the app on screen is given their input) and writes
//! what they do here, a line at a time. Each controller becomes a kernel input device made
//! through `/dev/uinput`, with the usual gamepad buttons and axes, so a game reads it as it would
//! one plugged into a PC. Its node is put at `/dev/input/eventN` in the container the pid file
//! names ([`crate::enter::place_node`]), since the container's `/dev` is its own. Rumble a game
//! uploads and plays comes back as lines for the host to play on the real controller.
//!
//! In, on standard input:
//!
//! ```text
//! add ID VENDOR PRODUCT NAME...     ids in hex; NAME is the rest of the line
//! key ID CODE 0|1                   a Linux BTN_ code
//! abs ID CODE VALUE                 a Linux ABS_ code: sticks -32768..32767, triggers 0..255, hat -1..1
//! syn ID                            the end of one report
//! remove ID
//! ```
//!
//! Out, on standard output: `ready ID eventN`, `failed ID reason`, `rumble ID STRONG WEAK MS`
//! (magnitudes 0..65535; MS 0 for until stopped) and `stop ID`.
//!
//! Not tried on a device: the machine it was written on has no uinput. The lines and the sizes
//! the kernel is told are tested; the calls to the kernel are not.

use crate::error::{Error, Result};
use std::collections::HashMap;
use std::io::Write as _;
use std::os::fd::{AsFd, AsRawFd, OwnedFd};

/// Controllers at once.
const MAX: usize = 8;
const MAX_LINE: usize = 512;
const MAX_EFFECTS: u32 = 16;

const EV_SYN: u16 = 0x00;
const EV_KEY: u16 = 0x01;
const EV_ABS: u16 = 0x03;
const EV_FF: u16 = 0x15;
const EV_UINPUT: u16 = 0x0101;
const UI_FF_UPLOAD: u16 = 1;
const UI_FF_ERASE: u16 = 2;
const FF_RUMBLE: u16 = 0x50;
const BUS_USB: u16 = 0x03;

/// The buttons every pad is given (`BTN_SOUTH` … `BTN_THUMBR`), as the kernel's gamepad
/// documentation lays them out.
pub const BUTTONS: [u16; 13] = [
    0x130, 0x131, 0x133, 0x134, 0x136, 0x137, 0x138, 0x139, 0x13a, 0x13b, 0x13c, 0x13d, 0x13e,
];

/// The axes every pad is given: code, least, most, and the dead zone told to games.
pub const AXES: [(u16, i32, i32, i32); 8] = [
    (0x00, -32768, 32767, 128), // ABS_X: left stick
    (0x01, -32768, 32767, 128), // ABS_Y
    (0x03, -32768, 32767, 128), // ABS_RX: right stick
    (0x04, -32768, 32767, 128), // ABS_RY
    (0x02, 0, 255, 0),          // ABS_Z: left trigger
    (0x05, 0, 255, 0),          // ABS_RZ: right trigger
    (0x10, -1, 1, 0),           // ABS_HAT0X: the D-pad
    (0x11, -1, 1, 0),           // ABS_HAT0Y
];

/// A line from the host.
#[derive(Debug, PartialEq, Eq)]
pub enum Line {
    Add {
        id: u32,
        vendor: u16,
        product: u16,
        name: String,
    },
    Key {
        id: u32,
        code: u16,
        down: bool,
    },
    Abs {
        id: u32,
        code: u16,
        value: i32,
    },
    Syn {
        id: u32,
    },
    Remove {
        id: u32,
    },
}

/// `None` for anything that isn't one of the lines, or names a button or axis no pad has.
#[must_use]
pub fn parse(line: &str) -> Option<Line> {
    let mut words = line.trim_end_matches(['\r', '\n']).splitn(5, ' ');
    let verb = words.next()?;
    let id: u32 = words.next()?.parse().ok()?;
    let line = match verb {
        "add" => {
            let vendor = u16::from_str_radix(words.next()?, 16).ok()?;
            let product = u16::from_str_radix(words.next()?, 16).ok()?;
            let name: String = words
                .next()
                .unwrap_or("Game controller")
                .chars()
                .filter(|c| !c.is_control())
                .take(60)
                .collect();
            Line::Add {
                id,
                vendor,
                product,
                name,
            }
        }
        "key" => {
            let code: u16 = words.next()?.parse().ok()?;
            let down = match words.next()? {
                "0" => false,
                "1" => true,
                _ => return None,
            };
            if !BUTTONS.contains(&code) || words.next().is_some() {
                return None;
            }
            Line::Key { id, code, down }
        }
        "abs" => {
            let code: u16 = words.next()?.parse().ok()?;
            let value: i32 = words.next()?.parse().ok()?;
            let (_, least, most, _) = AXES.iter().find(|a| a.0 == code)?;
            if words.next().is_some() {
                return None;
            }
            Line::Abs {
                id,
                code,
                value: value.clamp(*least, *most),
            }
        }
        "syn" | "remove" => {
            if words.next().is_some() {
                return None;
            }
            if verb == "syn" {
                Line::Syn { id }
            } else {
                Line::Remove { id }
            }
        }
        _ => return None,
    };
    Some(line)
}

/// An ioctl number: direction (1 to the kernel, 2 from it), `'U'`, the call, and its size.
const fn ioc(dir: u32, nr: u32, size: usize) -> u32 {
    (dir << 30) | ((size as u32) << 16) | (0x55 << 8) | nr
}

const UI_DEV_CREATE: u32 = ioc(0, 1, 0);
const UI_DEV_DESTROY: u32 = ioc(0, 2, 0);
const UI_DEV_SETUP: u32 = ioc(1, 3, std::mem::size_of::<libc::uinput_setup>());
const UI_ABS_SETUP: u32 = ioc(1, 4, std::mem::size_of::<libc::uinput_abs_setup>());
const UI_SET_EVBIT: u32 = ioc(1, 100, 4);
const UI_SET_KEYBIT: u32 = ioc(1, 101, 4);
const UI_SET_ABSBIT: u32 = ioc(1, 103, 4);
const UI_SET_FFBIT: u32 = ioc(1, 107, 4);
const UI_BEGIN_FF_UPLOAD: u32 = ioc(3, 200, std::mem::size_of::<libc::uinput_ff_upload>());
const UI_END_FF_UPLOAD: u32 = ioc(1, 201, std::mem::size_of::<libc::uinput_ff_upload>());
const UI_BEGIN_FF_ERASE: u32 = ioc(3, 202, std::mem::size_of::<libc::uinput_ff_erase>());
const UI_END_FF_ERASE: u32 = ioc(1, 203, std::mem::size_of::<libc::uinput_ff_erase>());
const SYSNAME_LEN: usize = 64;
const UI_GET_SYSNAME: u32 = ioc(2, 44, SYSNAME_LEN);

fn ioctl<T>(fd: &OwnedFd, request: u32, arg: *mut T) -> std::io::Result<()> {
    // SAFETY: the caller pairs each request with the argument the kernel documents for it.
    if unsafe { libc::ioctl(fd.as_raw_fd(), request as _, arg) } < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

fn ioctl_int(fd: &OwnedFd, request: u32, value: u16) -> std::io::Result<()> {
    // SAFETY: these requests take their argument by value.
    if unsafe { libc::ioctl(fd.as_raw_fd(), request as _, libc::c_int::from(value)) } < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

/// An uploaded rumble: strong and weak magnitude, and how long it plays (0: until stopped).
type Effect = (u16, u16, u16);

struct Pad {
    fd: OwnedFd,
    /// `eventN`, and whether its node was put in the container.
    node: Option<String>,
    effects: HashMap<i16, Effect>,
}

fn event(fd: &OwnedFd, kind: u16, code: u16, value: i32) -> std::io::Result<()> {
    // SAFETY: all-zero is a valid input_event.
    let mut e: libc::input_event = unsafe { std::mem::zeroed() };
    e.type_ = kind;
    e.code = code;
    e.value = value;
    // SAFETY: a plain struct, read as its bytes for one write.
    let bytes = unsafe {
        std::slice::from_raw_parts(
            std::ptr::from_ref(&e).cast::<u8>(),
            std::mem::size_of::<libc::input_event>(),
        )
    };
    rustix::io::write(fd, bytes)?;
    Ok(())
}

/// Makes the device and says which `eventN` it is.
fn create(name: &str, vendor: u16, product: u16) -> std::io::Result<Pad> {
    use rustix::fs::{Mode, OFlags};
    let fd = rustix::fs::open(
        "/dev/uinput",
        OFlags::RDWR | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    )?;
    for kind in [EV_KEY, EV_ABS, EV_FF] {
        ioctl_int(&fd, UI_SET_EVBIT, kind)?;
    }
    for code in BUTTONS {
        ioctl_int(&fd, UI_SET_KEYBIT, code)?;
    }
    ioctl_int(&fd, UI_SET_FFBIT, FF_RUMBLE)?;
    for (code, least, most, flat) in AXES {
        ioctl_int(&fd, UI_SET_ABSBIT, code)?;
        // SAFETY: all-zero is a valid uinput_abs_setup.
        let mut abs: libc::uinput_abs_setup = unsafe { std::mem::zeroed() };
        abs.code = code;
        abs.absinfo.minimum = least;
        abs.absinfo.maximum = most;
        abs.absinfo.flat = flat;
        ioctl(&fd, UI_ABS_SETUP, &raw mut abs)?;
    }
    // SAFETY: all-zero is a valid uinput_setup.
    let mut setup: libc::uinput_setup = unsafe { std::mem::zeroed() };
    setup.id.bustype = BUS_USB;
    setup.id.vendor = vendor;
    setup.id.product = product;
    setup.id.version = 1;
    setup.ff_effects_max = MAX_EFFECTS;
    for (to, from) in setup.name.iter_mut().zip(name.bytes().take(79)) {
        *to = from as libc::c_char;
    }
    ioctl(&fd, UI_DEV_SETUP, &raw mut setup)?;
    ioctl::<u8>(&fd, UI_DEV_CREATE, std::ptr::null_mut())?;
    let mut sysname = [0u8; SYSNAME_LEN];
    ioctl(&fd, UI_GET_SYSNAME, sysname.as_mut_ptr())?;
    let sysname = String::from_utf8_lossy(&sysname)
        .trim_end_matches('\0')
        .to_string();
    let node = std::fs::read_dir(format!("/sys/devices/virtual/input/{sysname}"))?
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .find(|n| n.starts_with("event") && n[5..].bytes().all(|b| b.is_ascii_digit()));
    Ok(Pad {
        fd,
        node,
        effects: HashMap::new(),
    })
}

/// What a game asked of the pad since last time: uploads and erases answered, plays and stops
/// as lines for the host.
fn requests(id: u32, pad: &mut Pad, out: &mut Vec<String>) {
    let size = std::mem::size_of::<libc::input_event>();
    let mut buf = vec![0u8; size * 16];
    while let Ok(n) = rustix::io::read(&pad.fd, &mut buf) {
        if n < size {
            break;
        }
        for raw in buf[..n].chunks_exact(size) {
            // SAFETY: `size` bytes the kernel wrote as an input_event; read unaligned.
            let e: libc::input_event = unsafe { std::ptr::read_unaligned(raw.as_ptr().cast()) };
            match (e.type_, e.code) {
                (EV_UINPUT, UI_FF_UPLOAD) => {
                    // SAFETY: all-zero is a valid uinput_ff_upload.
                    let mut up: libc::uinput_ff_upload = unsafe { std::mem::zeroed() };
                    up.request_id = e.value as u32;
                    if ioctl(&pad.fd, UI_BEGIN_FF_UPLOAD, &raw mut up).is_err() {
                        continue;
                    }
                    if up.effect.type_ == FF_RUMBLE {
                        // The union's first member for a rumble: strong, then weak.
                        let strong = up.effect.u[0] as u16;
                        let weak = (up.effect.u[0] >> 16) as u16;
                        pad.effects
                            .insert(up.effect.id, (strong, weak, up.effect.replay.length));
                        up.retval = 0;
                    } else {
                        up.retval = -libc::EINVAL;
                    }
                    let _ = ioctl(&pad.fd, UI_END_FF_UPLOAD, &raw mut up);
                }
                (EV_UINPUT, UI_FF_ERASE) => {
                    // SAFETY: all-zero is a valid uinput_ff_erase.
                    let mut erase: libc::uinput_ff_erase = unsafe { std::mem::zeroed() };
                    erase.request_id = e.value as u32;
                    if ioctl(&pad.fd, UI_BEGIN_FF_ERASE, &raw mut erase).is_ok() {
                        pad.effects.remove(&(erase.effect_id as i16));
                        erase.retval = 0;
                        let _ = ioctl(&pad.fd, UI_END_FF_ERASE, &raw mut erase);
                    }
                }
                (EV_FF, code) => out.push(played(id, pad.effects.get(&(code as i16)), e.value)),
                _ => {}
            }
        }
    }
}

/// The line for an effect being played (`value` above 0) or stopped.
fn played(id: u32, effect: Option<&Effect>, value: i32) -> String {
    match effect {
        Some((strong, weak, ms)) if value > 0 && (*strong > 0 || *weak > 0) => {
            format!("rumble {id} {strong} {weak} {ms}")
        }
        _ => format!("stop {id}"),
    }
}

fn say(lines: &[String]) {
    let mut out = std::io::stdout().lock();
    for l in lines {
        let _ = writeln!(out, "{l}");
    }
    let _ = out.flush();
}

/// Runs until standard input ends. `join` is the container's pid file; without one the devices
/// are made and their nodes left where the kernel puts them.
pub fn run(join: Option<&str>) -> Result<i32> {
    crate::ownership::require_root("gamepad")?;
    let mut pads: HashMap<u32, Pad> = HashMap::new();
    let mut pending = Vec::<u8>::new();
    let stdin = std::io::stdin();
    rustix::fs::fcntl_setfl(&stdin, rustix::fs::OFlags::NONBLOCK)
        .map_err(|e| Error::internal(format!("standard input: {e}")))?;
    let remove = |pad: Pad| {
        let _ = ioctl::<u8>(&pad.fd, UI_DEV_DESTROY, std::ptr::null_mut());
        if let (Some(of), Some(node)) = (join, &pad.node) {
            let _ = crate::enter::remove_node(of, &format!("/dev/input/{node}"));
        }
    };
    loop {
        let ids: Vec<u32> = pads.keys().copied().collect();
        let mut fds = vec![rustix::event::PollFd::new(
            &stdin,
            rustix::event::PollFlags::IN,
        )];
        for id in &ids {
            fds.push(rustix::event::PollFd::from_borrowed_fd(
                pads[id].fd.as_fd(),
                rustix::event::PollFlags::IN,
            ));
        }
        match rustix::event::poll(&mut fds, None) {
            Ok(_) | Err(rustix::io::Errno::INTR) => {}
            Err(e) => return Err(Error::internal(format!("poll: {e}"))),
        }
        let ready: Vec<bool> = fds.iter().map(|f| !f.revents().is_empty()).collect();
        drop(fds);
        let mut out = Vec::new();
        for (id, _) in ids.iter().zip(&ready[1..]).filter(|(_, r)| **r) {
            if let Some(pad) = pads.get_mut(id) {
                requests(*id, pad, &mut out);
            }
        }
        let mut ended = false;
        if ready[0] {
            let mut buf = [0u8; 4096];
            loop {
                match rustix::io::read(&stdin, &mut buf) {
                    Ok(0) => {
                        ended = true;
                        break;
                    }
                    Ok(n) => pending.extend_from_slice(&buf[..n]),
                    Err(rustix::io::Errno::INTR) => {}
                    Err(_) => break,
                }
            }
        }
        while let Some(end) = pending.iter().position(|b| *b == b'\n') {
            let raw: Vec<u8> = pending.drain(..=end).collect();
            let Some(line) = std::str::from_utf8(&raw).ok().and_then(parse) else {
                continue;
            };
            match line {
                Line::Add {
                    id,
                    vendor,
                    product,
                    name,
                } => {
                    if let Some(old) = pads.remove(&id) {
                        remove(old);
                    }
                    if pads.len() >= MAX {
                        out.push(format!("failed {id} too many controllers"));
                        continue;
                    }
                    match create(&name, vendor, product) {
                        Ok(mut pad) => {
                            let Some(node) = pad.node.clone() else {
                                out.push(format!("failed {id} the kernel made no event device"));
                                remove(pad);
                                continue;
                            };
                            let placed = join.map_or(Ok(()), |of| {
                                crate::enter::place_node(
                                    of,
                                    std::path::Path::new(&format!("/dev/input/{node}")),
                                    &format!("/dev/input/{node}"),
                                )
                            });
                            match placed {
                                Ok(()) => {
                                    out.push(format!("ready {id} {node}"));
                                    pads.insert(id, pad);
                                }
                                Err(e) => {
                                    out.push(format!("failed {id} {e}"));
                                    pad.node = None;
                                    remove(pad);
                                }
                            }
                        }
                        Err(e) => out.push(format!("failed {id} {e}")),
                    }
                }
                Line::Key { id, code, down } => {
                    if let Some(p) = pads.get(&id) {
                        let _ = event(&p.fd, EV_KEY, code, i32::from(down));
                    }
                }
                Line::Abs { id, code, value } => {
                    if let Some(p) = pads.get(&id) {
                        let _ = event(&p.fd, EV_ABS, code, value);
                    }
                }
                Line::Syn { id } => {
                    if let Some(p) = pads.get(&id) {
                        let _ = event(&p.fd, EV_SYN, 0, 0);
                    }
                }
                Line::Remove { id } => {
                    if let Some(p) = pads.remove(&id) {
                        remove(p);
                    }
                }
            }
        }
        if pending.len() > MAX_LINE {
            pending.clear();
        }
        say(&out);
        if ended {
            for (_, pad) in pads.drain() {
                remove(pad);
            }
            return Ok(0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lines_are_read_and_anything_else_is_dropped() {
        assert_eq!(
            parse("add 3 045e 028e Xbox 360 Controller\n"),
            Some(Line::Add {
                id: 3,
                vendor: 0x045e,
                product: 0x028e,
                name: "Xbox 360 Controller".into()
            })
        );
        assert_eq!(
            parse("add 1 0 0"),
            Some(Line::Add {
                id: 1,
                vendor: 0,
                product: 0,
                name: "Game controller".into()
            })
        );
        assert_eq!(
            parse("key 3 304 1"),
            Some(Line::Key {
                id: 3,
                code: 0x130,
                down: true
            })
        );
        // Out of range is brought in: a stick can't say more than all the way.
        assert_eq!(
            parse("abs 3 0 99999"),
            Some(Line::Abs {
                id: 3,
                code: 0,
                value: 32767
            })
        );
        assert_eq!(
            parse("abs 3 17 -1"),
            Some(Line::Abs {
                id: 3,
                code: 0x11,
                value: -1
            })
        );
        assert_eq!(parse("syn 3"), Some(Line::Syn { id: 3 }));
        assert_eq!(parse("remove 3"), Some(Line::Remove { id: 3 }));
        // A key no pad has (KEY_A, a keyboard's), an axis none has, and noise.
        for bad in [
            "key 3 30 1",
            "key 3 304 2",
            "key 3 304 1 x",
            "abs 3 40 1",
            "abs 3 0",
            "syn",
            "syn x",
            "syn 3 4",
            "add 3 zz 0 n",
            "type 3 1",
            "",
        ] {
            assert_eq!(parse(bad), None, "{bad:?}");
        }
        // A name can't carry a line of its own.
        let Some(Line::Add { name, .. }) = parse("add 1 0 0 a\u{7}b\tc") else {
            panic!()
        };
        assert_eq!(name, "abc");
    }

    #[test]
    fn a_played_effect_is_a_rumble_and_anything_else_a_stop() {
        let effect = (40000u16, 1000u16, 250u16);
        assert_eq!(played(2, Some(&effect), 1), "rumble 2 40000 1000 250");
        assert_eq!(played(2, Some(&effect), 0), "stop 2");
        assert_eq!(played(2, Some(&(0, 0, 250)), 1), "stop 2");
        assert_eq!(played(2, None, 1), "stop 2");
    }

    /// The numbers the kernel's headers give on 64-bit Linux.
    #[test]
    #[cfg(target_pointer_width = "64")]
    fn the_calls_have_the_kernel_s_numbers() {
        assert_eq!(UI_DEV_CREATE, 0x5501);
        assert_eq!(UI_DEV_DESTROY, 0x5502);
        assert_eq!(UI_DEV_SETUP, 0x405c_5503);
        assert_eq!(UI_ABS_SETUP, 0x401c_5504);
        assert_eq!(UI_SET_EVBIT, 0x4004_5564);
        assert_eq!(UI_SET_KEYBIT, 0x4004_5565);
        assert_eq!(UI_SET_ABSBIT, 0x4004_5567);
        assert_eq!(UI_SET_FFBIT, 0x4004_556b);
        assert_eq!(UI_BEGIN_FF_UPLOAD, 0xc068_55c8);
        assert_eq!(UI_END_FF_UPLOAD, 0x4068_55c9);
        assert_eq!(UI_BEGIN_FF_ERASE, 0xc00c_55ca);
        assert_eq!(UI_END_FF_ERASE, 0x400c_55cb);
        assert_eq!(UI_GET_SYSNAME, 0x8040_552c);
    }
}
