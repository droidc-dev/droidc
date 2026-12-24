//! What the guest's runtime and the host app say to each other, on one stream socket.
//!
//! Every message is `u32 length` (of what follows), `u16 kind`, then the kind's fields, all
//! little-endian. A string is `u16 length` and UTF-8. The guest speaks first.

/// The protocol's version, sent in [`Hello`]. A host that doesn't know it refuses the system.
pub const VERSION: u32 = 1;

/// No message is longer: two 4096 by 4096 eyes and a header.
pub const MAX: usize = 2 * 4096 * 4096 * 4 + 64;

pub const HELLO: u16 = 1;
pub const SESSION: u16 = 2;
pub const WAIT: u16 = 3;
pub const SUBMIT: u16 = 4;
pub const ENDED: u16 = 5;
pub const BYE: u16 = 6;
pub const SYSTEM: u16 = 0x81;
pub const STATE: u16 = 0x82;
pub const FRAME: u16 = 0x83;

/// [`Hello::flags`]: the app asked to run without drawing (`XR_MND_headless`).
pub const HEADLESS: u32 = 1;
/// [`Hello::flags`]: the app draws with OpenGL.
pub const OPENGL: u32 = 2;
/// [`Hello::flags`]: the app draws with Vulkan.
pub const VULKAN: u32 = 4;

/// Where the host wants the session: [`Target`] as a byte.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Target {
    /// The user agreed, or sent it to the background: it runs but isn't shown.
    Hidden = 1,
    /// Shown, with the host's controls in front of it.
    Visible = 2,
    /// Shown, and input is its own.
    Focused = 3,
    /// The user stopped it or refused it, or the host can't run it.
    Exit = 4,
}

impl Target {
    pub fn from(b: u8) -> Option<Target> {
        Some(match b {
            1 => Target::Hidden,
            2 => Target::Visible,
            3 => Target::Focused,
            4 => Target::Exit,
            _ => return None,
        })
    }
}

/// A position and an orientation (x, y, z, w), in metres, in the host's tracking space.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Pose {
    pub pos: [f32; 3],
    pub rot: [f32; 4],
}

impl Pose {
    pub const IDENTITY: Pose = Pose {
        pos: [0.0; 3],
        rot: [0.0, 0.0, 0.0, 1.0],
    };

    fn rotate(&self, v: [f32; 3]) -> [f32; 3] {
        let [x, y, z, w] = self.rot;
        // v + 2 q × (q × v + w v), with q the vector part.
        let c = [
            y * v[2] - z * v[1] + w * v[0],
            z * v[0] - x * v[2] + w * v[1],
            x * v[1] - y * v[0] + w * v[2],
        ];
        [
            v[0] + 2.0 * (y * c[2] - z * c[1]),
            v[1] + 2.0 * (z * c[0] - x * c[2]),
            v[2] + 2.0 * (x * c[1] - y * c[0]),
        ]
    }

    pub fn inverse(&self) -> Pose {
        let [x, y, z, w] = self.rot;
        let inv = Pose {
            pos: [0.0; 3],
            rot: [-x, -y, -z, w],
        };
        let p = inv.rotate(self.pos);
        Pose {
            pos: [-p[0], -p[1], -p[2]],
            rot: inv.rot,
        }
    }

    /// `self` then `inner`: the pose of something at `inner` in a frame that itself sits at `self`.
    pub fn then(&self, inner: &Pose) -> Pose {
        let [ax, ay, az, aw] = self.rot;
        let [bx, by, bz, bw] = inner.rot;
        let p = self.rotate(inner.pos);
        Pose {
            pos: [self.pos[0] + p[0], self.pos[1] + p[1], self.pos[2] + p[2]],
            rot: [
                aw * bx + ax * bw + ay * bz - az * by,
                aw * by - ax * bz + ay * bw + az * bx,
                aw * bz + ax * by - ay * bx + az * bw,
                aw * bw - ax * bx - ay * by - az * bz,
            ],
        }
    }

    /// Whether every number is finite and the orientation is a unit quaternion, near enough.
    pub fn valid(&self) -> bool {
        let n: f32 = self.rot.iter().map(|v| v * v).sum();
        self.pos
            .iter()
            .chain(self.rot.iter())
            .all(|v| v.is_finite())
            && (n - 1.0).abs() < 0.01
    }
}

/// One eye: where it is, and the half-angles of what it sees (left, right, up, down; radians).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Eye {
    pub pose: Pose,
    pub fov: [f32; 4],
}

#[derive(Clone, Debug, PartialEq, Default)]
pub struct Hello {
    pub version: u32,
    pub app: String,
    pub engine: String,
    pub flags: u32,
    pub extensions: Vec<String>,
}

/// The host's answer to [`Hello`]: the headset as the app will see it, or why there isn't one.
#[derive(Clone, Debug, PartialEq, Default)]
pub struct System {
    pub ok: bool,
    pub reason: String,
    /// One eye's recommended image, in pixels.
    pub width: u32,
    pub height: u32,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Frame {
    /// When the frame will show, in nanoseconds on the host's clock, and the time between frames.
    pub time: i64,
    pub period: i64,
    pub render: bool,
    pub tracked: bool,
    pub head: Pose,
    pub eyes: [Eye; 2],
}

#[derive(Clone, Debug, PartialEq)]
pub enum Msg {
    Hello(Hello),
    /// A session exists: the interaction profiles the app has bindings for so far.
    Session(Vec<String>),
    Wait,
    /// Both eyes side by side, left first, top row first, RGBA. `width` is one eye's; 0 by 0 is a frame with nothing drawn.
    Submit {
        width: u32,
        height: u32,
        time: i64,
        pixels: Vec<u8>,
    },
    Ended,
    Bye,
    System(System),
    State(Target, String),
    Frame(Frame),
}

struct Out(Vec<u8>);
impl Out {
    fn u8(&mut self, v: u8) {
        self.0.push(v)
    }
    fn u16(&mut self, v: u16) {
        self.0.extend(v.to_le_bytes())
    }
    fn u32(&mut self, v: u32) {
        self.0.extend(v.to_le_bytes())
    }
    fn i64(&mut self, v: i64) {
        self.0.extend(v.to_le_bytes())
    }
    fn f32(&mut self, v: f32) {
        self.0.extend(v.to_le_bytes())
    }
    fn str(&mut self, s: &str) {
        let s = &s.as_bytes()[..s.len().min(u16::MAX as usize)];
        self.u16(s.len() as u16);
        self.0.extend(s);
    }
    fn strs(&mut self, list: &[String]) {
        let list = &list[..list.len().min(u16::MAX as usize)];
        self.u16(list.len() as u16);
        for s in list {
            self.str(s)
        }
    }
    fn pose(&mut self, p: &Pose) {
        for v in p.pos.iter().chain(p.rot.iter()) {
            self.f32(*v)
        }
    }
}

struct In<'a>(&'a [u8]);
impl In<'_> {
    fn take(&mut self, n: usize) -> Option<&[u8]> {
        if self.0.len() < n {
            return None;
        }
        let (a, b) = self.0.split_at(n);
        self.0 = b;
        Some(a)
    }
    fn u8(&mut self) -> Option<u8> {
        Some(self.take(1)?[0])
    }
    fn u16(&mut self) -> Option<u16> {
        Some(u16::from_le_bytes(self.take(2)?.try_into().ok()?))
    }
    fn u32(&mut self) -> Option<u32> {
        Some(u32::from_le_bytes(self.take(4)?.try_into().ok()?))
    }
    fn i64(&mut self) -> Option<i64> {
        Some(i64::from_le_bytes(self.take(8)?.try_into().ok()?))
    }
    fn f32(&mut self) -> Option<f32> {
        Some(f32::from_le_bytes(self.take(4)?.try_into().ok()?))
    }
    fn str(&mut self) -> Option<String> {
        let n = self.u16()? as usize;
        String::from_utf8(self.take(n)?.to_vec()).ok()
    }
    fn strs(&mut self) -> Option<Vec<String>> {
        let n = self.u16()?;
        (0..n).map(|_| self.str()).collect()
    }
    fn pose(&mut self) -> Option<Pose> {
        let mut v = [0f32; 7];
        for x in &mut v {
            *x = self.f32()?
        }
        Some(Pose {
            pos: [v[0], v[1], v[2]],
            rot: [v[3], v[4], v[5], v[6]],
        })
    }
}

impl Msg {
    /// The message as it goes on the socket, length first.
    pub fn encode(&self) -> Vec<u8> {
        let mut o = Out(vec![0; 4]);
        match self {
            Msg::Hello(h) => {
                o.u16(HELLO);
                o.u32(h.version);
                o.str(&h.app);
                o.str(&h.engine);
                o.u32(h.flags);
                o.strs(&h.extensions);
            }
            Msg::Session(profiles) => {
                o.u16(SESSION);
                o.strs(profiles)
            }
            Msg::Wait => o.u16(WAIT),
            Msg::Submit {
                width,
                height,
                time,
                pixels,
            } => {
                o.u16(SUBMIT);
                o.u32(*width);
                o.u32(*height);
                o.i64(*time);
                o.0.extend(pixels);
            }
            Msg::Ended => o.u16(ENDED),
            Msg::Bye => o.u16(BYE),
            Msg::System(s) => {
                o.u16(SYSTEM);
                o.u8(s.ok as u8);
                o.str(&s.reason);
                o.u32(s.width);
                o.u32(s.height);
            }
            Msg::State(t, reason) => {
                o.u16(STATE);
                o.u8(*t as u8);
                o.str(reason)
            }
            Msg::Frame(f) => {
                o.u16(FRAME);
                o.i64(f.time);
                o.i64(f.period);
                o.u8(f.render as u8);
                o.u8(f.tracked as u8);
                o.pose(&f.head);
                for e in &f.eyes {
                    o.pose(&e.pose);
                    for v in e.fov {
                        o.f32(v)
                    }
                }
            }
        }
        let n = (o.0.len() - 4) as u32;
        o.0[..4].copy_from_slice(&n.to_le_bytes());
        o.0
    }

    /// A message from its bytes after the length. `None` for anything malformed or unknown.
    pub fn decode(body: &[u8]) -> Option<Msg> {
        let mut i = In(body);
        let msg = match i.u16()? {
            HELLO => Msg::Hello(Hello {
                version: i.u32()?,
                app: i.str()?,
                engine: i.str()?,
                flags: i.u32()?,
                extensions: i.strs()?,
            }),
            SESSION => Msg::Session(i.strs()?),
            WAIT => Msg::Wait,
            SUBMIT => {
                let (width, height, time) = (i.u32()?, i.u32()?, i.i64()?);
                if width > 4096 || height > 4096 {
                    return None;
                }
                let want = width as usize * 2 * height as usize * 4;
                let pixels = i.take(want)?.to_vec();
                Msg::Submit {
                    width,
                    height,
                    time,
                    pixels,
                }
            }
            ENDED => Msg::Ended,
            BYE => Msg::Bye,
            SYSTEM => Msg::System(System {
                ok: i.u8()? != 0,
                reason: i.str()?,
                width: i.u32()?,
                height: i.u32()?,
            }),
            STATE => Msg::State(Target::from(i.u8()?)?, i.str()?),
            FRAME => {
                let (time, period, render, tracked, head) =
                    (i.i64()?, i.i64()?, i.u8()? != 0, i.u8()? != 0, i.pose()?);
                let mut eye = || -> Option<Eye> {
                    let pose = i.pose()?;
                    Some(Eye {
                        pose,
                        fov: [i.f32()?, i.f32()?, i.f32()?, i.f32()?],
                    })
                };
                let eyes = [eye()?, eye()?];
                Msg::Frame(Frame {
                    time,
                    period,
                    render,
                    tracked,
                    head,
                    eyes,
                })
            }
            _ => return None,
        };
        i.0.is_empty().then_some(msg)
    }
}

/// Reads one message. `Ok(None)` is a message this side doesn't understand, which is skipped.
pub fn read(from: &mut impl std::io::Read) -> std::io::Result<Option<Msg>> {
    let mut len = [0u8; 4];
    from.read_exact(&mut len)?;
    let len = u32::from_le_bytes(len) as usize;
    if !(2..=MAX).contains(&len) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "message length",
        ));
    }
    let mut body = vec![0u8; len];
    from.read_exact(&mut body)?;
    Ok(Msg::decode(&body))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn eye(x: f32) -> Eye {
        Eye {
            pose: Pose {
                pos: [x, 1.6, 0.0],
                rot: [0.0, 0.0, 0.0, 1.0],
            },
            fov: [-0.8, 0.8, 0.7, -0.7],
        }
    }

    #[test]
    fn every_message_survives_the_wire() {
        let all = [
            Msg::Hello(Hello {
                version: VERSION,
                app: "hello_xr".into(),
                engine: "".into(),
                flags: OPENGL,
                extensions: vec!["XR_KHR_opengl_enable".into()],
            }),
            Msg::Session(vec!["/interaction_profiles/khr/simple_controller".into()]),
            Msg::Wait,
            Msg::Submit {
                width: 2,
                height: 1,
                time: 5,
                pixels: (0..16).collect(),
            },
            Msg::Submit {
                width: 0,
                height: 0,
                time: 5,
                pixels: vec![],
            },
            Msg::Ended,
            Msg::Bye,
            Msg::System(System {
                ok: true,
                reason: String::new(),
                width: 1024,
                height: 1024,
            }),
            Msg::System(System {
                ok: false,
                reason: "This device is not a headset.".into(),
                ..System::default()
            }),
            Msg::State(Target::Exit, "Stopped from Selkie".into()),
            Msg::Frame(Frame {
                time: 1 << 40,
                period: 13_888_888,
                render: true,
                tracked: true,
                head: Pose::IDENTITY,
                eyes: [eye(-0.03), eye(0.03)],
            }),
        ];
        for m in all {
            let bytes = m.encode();
            assert_eq!(
                u32::from_le_bytes(bytes[..4].try_into().unwrap()) as usize,
                bytes.len() - 4
            );
            assert_eq!(read(&mut &bytes[..]).unwrap(), Some(m));
        }
    }

    #[test]
    fn what_is_malformed_is_not_a_message() {
        assert_eq!(Msg::decode(&[]), None);
        assert_eq!(Msg::decode(&[0xff, 0xff]), None);
        // Trailing bytes.
        assert_eq!(Msg::decode(&[WAIT as u8, 0, 1]), None);
        // A frame that claims more pixels than it carries, and one too large to be an eye.
        let mut short = Msg::Submit {
            width: 2,
            height: 2,
            time: 0,
            pixels: vec![0; 32],
        }
        .encode();
        short.truncate(short.len() - 1);
        assert_eq!(Msg::decode(&short[4..]), None);
        let mut huge = vec![];
        huge.extend(SUBMIT.to_le_bytes());
        huge.extend(5000u32.to_le_bytes());
        huge.extend(1u32.to_le_bytes());
        huge.extend(0i64.to_le_bytes());
        assert_eq!(Msg::decode(&huge), None);
        assert_eq!(Msg::decode(&[STATE as u8, 0, 9, 0, 0]), None);
        // A length no message has.
        assert!(read(&mut &[0u8, 0, 0, 0][..]).is_err());
        assert!(read(&mut &u32::MAX.to_le_bytes()[..]).is_err());
    }

    #[test]
    fn poses_compose_and_invert() {
        // A quarter turn to the left about y, one metre up.
        let h = std::f32::consts::FRAC_1_SQRT_2;
        let a = Pose {
            pos: [0.0, 1.0, 0.0],
            rot: [0.0, h, 0.0, h],
        };
        // Something one metre ahead (-z) of it sits one metre to its left in the world (-x).
        let ahead = Pose {
            pos: [0.0, 0.0, -1.0],
            rot: [0.0, 0.0, 0.0, 1.0],
        };
        let w = a.then(&ahead);
        assert!(
            (w.pos[0] + 1.0).abs() < 1e-5 && (w.pos[1] - 1.0).abs() < 1e-5 && w.pos[2].abs() < 1e-5,
            "{w:?}"
        );
        let back = a.inverse().then(&w);
        for (got, want) in back.pos.iter().zip(ahead.pos) {
            assert!((got - want).abs() < 1e-5)
        }
        let id = a.then(&a.inverse());
        assert!(id.pos.iter().all(|v| v.abs() < 1e-5) && (id.rot[3].abs() - 1.0).abs() < 1e-5);
        assert!(a.valid() && Pose::IDENTITY.valid());
        assert!(!Pose {
            pos: [f32::NAN, 0.0, 0.0],
            rot: [0.0, 0.0, 0.0, 1.0]
        }
        .valid());
        assert!(!Pose {
            pos: [0.0; 3],
            rot: [0.0; 4]
        }
        .valid());
    }
}
