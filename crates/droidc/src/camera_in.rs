//! `droidc camera-in`: gives the guest a camera fed by the host, from raw I420 frames on stdin.
//!
//! On Android the guest has no `/dev/video*` it may open, so a program that asks PipeWire for a
//! camera finds none. This gives the guest one video source and shows there whatever the host sends:
//!
//! 1. waits for the guest's PipeWire to answer;
//! 2. starts the image's `gst-launch-1.0` with `pipewiresink mode=provide` as a `Video/Source` node
//!    (`selkie-camera` by default), reading raw frames from its stdin (a static droidc can't load
//!    libpipewire, as in `bridge.rs`);
//! 3. copies whole frames from stdin to it: planar I420 of `--width` x `--height`. While the host
//!    sends nothing it sends a black frame now and then, so the node stays up and a program that
//!    opens the camera before the person answered sees black, not an error;
//! 4. says on stdout, one line each time it changes, whether any program is connected to the camera:
//!    `wanted 1` or `wanted 0`. The host turns the real camera on only then, and only after the
//!    person allowed it;
//! 5. when stdin ends (the host stopped) or the pipeline exits, stops the pipeline, which removes the
//!    node: the guest has no camera again.
//!
//! Nothing reaches the guest that the host did not write here. Status and errors go to stderr.
//! Needs GStreamer with the PipeWire plugin in the image. Not yet run against a real guest.

use crate::audio::{dump, node_id, wait_for_pipewire};
use crate::error::{Error, Result};
use std::io::{Read, Write};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{sync_channel, RecvTimeoutError};
use std::time::Duration;

/// `node.name` of the Android screen's video source (`droidc camera-in --screen`), which the ScreenCast
/// portal hands to apps (see [`crate::portal_host`]).
pub const SCREEN_NODE: &str = "selkie-screen";

#[derive(Debug, Clone)]
pub struct Opts {
    /// `node.name` of the camera.
    pub node: String,
    /// The frames are the Android screen, for the ScreenCast portal (see [`crate::screencast`]):
    /// the node says so, and is not offered to programs looking for a camera.
    pub screen: bool,
    pub width: u32,
    pub height: u32,
    /// Frames a second the host sends while the camera is on.
    pub fps: u32,
    /// How long to wait for the guest's PipeWire.
    pub timeout: Duration,
}

impl Default for Opts {
    fn default() -> Self {
        Opts {
            node: "selkie-camera".into(),
            screen: false,
            width: 640,
            height: 480,
            fps: 15,
            timeout: Duration::from_secs(60),
        }
    }
}

/// Bytes in one I420 frame: a full-size luma plane and two quarter-size chroma planes.
pub fn frame_bytes(width: u32, height: u32) -> usize {
    let (w, h) = (width as usize, height as usize);
    w * h + 2 * (w.div_ceil(2) * h.div_ceil(2))
}

/// A black I420 frame (video range: luma 16, chroma 128).
pub fn black_frame(width: u32, height: u32) -> Vec<u8> {
    let luma = width as usize * height as usize;
    let mut f = vec![128u8; frame_bytes(width, height)];
    f[..luma].fill(16);
    f
}

/// Whether the sizes are ones the pipeline can take: even, and small enough that a frame is not
/// an unbounded allocation made at the host's word.
pub fn valid(o: &Opts) -> bool {
    let even = (o.width | o.height) & 1 == 0;
    even && (16..=4096).contains(&o.width)
        && (16..=4096).contains(&o.height)
        && (1..=60).contains(&o.fps)
}

/// The pipeline argv: stdin as raw I420 into a PipeWire node other programs see as a camera.
pub fn pipeline_argv(o: &Opts) -> Vec<String> {
    vec![
        "gst-launch-1.0".into(),
        "-q".into(),
        "fdsrc".into(),
        "fd=0".into(),
        "!".into(),
        "rawvideoparse".into(),
        format!("width={}", o.width),
        format!("height={}", o.height),
        "format=i420".into(),
        format!("framerate={}/1", o.fps),
        "!".into(),
        "pipewiresink".into(),
        "mode=provide".into(),
        "sync=false".into(),
        format!("client-name={}", o.node),
        format!(
            "stream-properties=props,media.class=Video/Source,media.role={},node.name={},node.description={}",
            if o.screen { "Screen" } else { "Camera" },
            o.node,
            if o.screen { "Android-screen" } else { "Android-camera" },
        ),
    ]
}

/// How many programs are connected to the node named `name` in `pw-dump`'s JSON: links whose
/// output is that node. None when the node isn't there.
pub fn consumers(dump: &str, name: &str) -> Option<usize> {
    let id = node_id(dump, name)? as u64;
    let v: serde_json::Value = serde_json::from_str(dump).ok()?;
    Some(
        v.as_array()?
            .iter()
            .filter(|o| {
                o.get("type").and_then(|t| t.as_str()) == Some("PipeWire:Interface:Link")
                    && o.get("info")
                        .and_then(|i| i.get("output-node-id"))
                        .and_then(|n| n.as_u64())
                        == Some(id)
            })
            .count(),
    )
}

/// The line that tells the host whether to turn the camera on.
pub fn wanted_line(wanted: bool) -> &'static str {
    if wanted {
        "wanted 1"
    } else {
        "wanted 0"
    }
}

struct Cleanup {
    pipeline: Option<Child>,
}

impl Drop for Cleanup {
    fn drop(&mut self) {
        if let Some(mut c) = self.pipeline.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

/// Copies whole frames from `input` to `to`, sending `idle` whenever none arrived within
/// `idle_every`. Returns whether `input` ended (the host stopped) rather than the pipeline going.
pub fn feed(
    input: impl Read + Send + 'static,
    to: &mut dyn Write,
    frame: usize,
    idle: &[u8],
    idle_every: Duration,
) -> bool {
    let (tx, rx) = sync_channel::<Vec<u8>>(2);
    std::thread::spawn(move || {
        let mut input = input;
        loop {
            let mut buf = vec![0u8; frame];
            if input.read_exact(&mut buf).is_err() || tx.send(buf).is_err() {
                return;
            }
        }
    });
    loop {
        let next = match rx.recv_timeout(idle_every) {
            Ok(f) => f,
            Err(RecvTimeoutError::Timeout) => idle.to_vec(),
            Err(RecvTimeoutError::Disconnected) => return true,
        };
        if to.write_all(&next).and_then(|_| to.flush()).is_err() {
            return false;
        }
    }
}

pub fn run(o: &Opts) -> Result<i32> {
    if !valid(o) {
        return Err(Error::invalid(
            "camera-in: width and height must be even and 16 to 4096, fps 1 to 60",
        ));
    }
    #[cfg(unix)]
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_IGN);
    }
    wait_for_pipewire("camera-in", o.timeout)?;
    let argv = pipeline_argv(o);
    let mut child = Command::new(&argv[0])
        .args(&argv[1..])
        .stdin(Stdio::piped())
        // stdout is ours, for the `wanted` lines.
        .stdout(Stdio::null())
        .spawn()
        .map_err(|e| Error::not_found(format!("gst-launch-1.0: {e}")))?;
    let mut to = child
        .stdin
        .take()
        .ok_or_else(|| Error::internal("gst-launch-1.0 has no stdin"))?;
    let mut cleanup = Cleanup {
        pipeline: Some(child),
    };
    eprintln!(
        "camera-in: {} takes i420 {}x{} at {} fps",
        o.node, o.width, o.height, o.fps
    );
    // Tell the host when a program connects to the camera, and when the last one leaves.
    let name = o.node.clone();
    std::thread::spawn(move || {
        let mut last = None;
        loop {
            let wanted = dump()
                .ok()
                .and_then(|d| consumers(&d, &name))
                .is_some_and(|n| n > 0);
            if last != Some(wanted) {
                last = Some(wanted);
                let mut out = std::io::stdout().lock();
                if writeln!(out, "{}", wanted_line(wanted))
                    .and_then(|_| out.flush())
                    .is_err()
                {
                    return;
                }
            }
            std::thread::sleep(Duration::from_secs(1));
        }
    });
    let ended = feed(
        std::io::stdin(),
        &mut to,
        frame_bytes(o.width, o.height),
        &black_frame(o.width, o.height),
        Duration::from_millis(500),
    );
    drop(to);
    if ended {
        return Ok(0);
    }
    let status = cleanup
        .pipeline
        .take()
        .map(|mut c| c.wait())
        .transpose()
        .map_err(|e| Error::internal(format!("gst-launch-1.0: {e}")))?;
    Ok(status.and_then(|s| s.code()).unwrap_or(1))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_frame_is_one_and_a_half_bytes_a_pixel_and_black_is_video_black() {
        assert_eq!(frame_bytes(640, 480), 460_800);
        let f = black_frame(4, 2);
        assert_eq!(f, [16, 16, 16, 16, 16, 16, 16, 16, 128, 128, 128, 128]);
    }

    #[test]
    fn odd_or_huge_sizes_are_refused() {
        assert!(valid(&Opts::default()));
        for (w, h, fps) in [(641, 480, 15), (640, 8, 15), (8192, 480, 15), (640, 480, 0)] {
            let o = Opts {
                width: w,
                height: h,
                fps,
                ..Opts::default()
            };
            assert!(!valid(&o), "{w}x{h}@{fps}");
        }
    }

    #[test]
    fn the_pipeline_provides_a_camera_from_stdin() {
        let argv = pipeline_argv(&Opts::default());
        assert_eq!(argv[0], "gst-launch-1.0");
        assert!(argv.contains(&"fd=0".to_string()));
        assert!(argv.contains(&"width=640".to_string()));
        assert!(argv.contains(&"format=i420".to_string()));
        assert!(argv.contains(&"mode=provide".to_string()));
        let props = argv.last().unwrap();
        assert!(props.contains("media.class=Video/Source"));
        assert!(props.contains("node.name=selkie-camera"));
    }

    #[test]
    fn a_program_connected_to_the_camera_is_counted() {
        let dump = r#"[
          {"id": 40, "type": "PipeWire:Interface:Node", "info": {"props": {"node.name": "selkie-camera"}}},
          {"id": 41, "type": "PipeWire:Interface:Node", "info": {"props": {"node.name": "other"}}},
          {"id": 50, "type": "PipeWire:Interface:Link", "info": {"output-node-id": 40, "input-node-id": 60}},
          {"id": 51, "type": "PipeWire:Interface:Link", "info": {"output-node-id": 41, "input-node-id": 60}}
        ]"#;
        assert_eq!(consumers(dump, "selkie-camera"), Some(1));
        assert_eq!(consumers(dump, "other"), Some(1));
        assert_eq!(consumers(dump, "missing"), None);
        assert_eq!(consumers("[]", "selkie-camera"), None);
        assert_eq!(wanted_line(true), "wanted 1");
        assert_eq!(wanted_line(false), "wanted 0");
    }

    #[test]
    fn whole_frames_pass_and_black_fills_the_gaps() {
        // Two frames and a torn third: the torn one is dropped, the host ending stops the feed.
        let input = std::io::Cursor::new(vec![1u8, 1, 2, 2, 3]);
        let mut out = Vec::new();
        assert!(feed(input, &mut out, 2, &[0, 0], Duration::from_secs(5)));
        assert_eq!(out, [1, 1, 2, 2]);

        // A host that sends nothing: black goes out until the pipeline stops taking it.
        struct Never;
        impl Read for Never {
            fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
                std::thread::sleep(Duration::from_secs(3600));
                Ok(0)
            }
        }
        struct Three(Vec<u8>);
        impl Write for Three {
            fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
                if self.0.len() >= 6 {
                    return Err(std::io::ErrorKind::BrokenPipe.into());
                }
                self.0.extend_from_slice(b);
                Ok(b.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let mut to = Three(Vec::new());
        assert!(!feed(Never, &mut to, 2, &[9, 9], Duration::from_millis(5)));
        assert_eq!(to.0, [9, 9, 9, 9, 9, 9]);
    }
}
