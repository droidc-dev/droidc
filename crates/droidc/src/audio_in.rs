//! `droidc audio-in`: gives the guest a microphone fed by the host, from raw PCM on stdin.
//!
//! The mirror of `audio-out`. On Android there is no capture device behind the guest's PipeWire, so
//! a program that asks for a microphone finds none. This gives the guest one source to record from
//! and plays into it whatever the host sends:
//!
//! 1. waits for the guest's PipeWire to answer;
//! 2. creates a virtual source (`selkie-in` by default) with `pw-cli create-node`, or reuses one of
//!    that name left by an earlier run, and makes it the configured default source with `pw-metadata`;
//! 3. plays stdin into it with the image's `pw-play`, as interleaved signed 16-bit little-endian PCM
//!    at `--rate` and `--channels`. Where `pw-play` has no `--raw`, a WAV header of unknown length is
//!    written first, as `pw-record` writes one on the way out;
//! 4. when stdin ends (the host stopped sending) or the player exits, stops the player and removes
//!    the source it created, so the guest has no microphone again.
//!
//! The host decides whether there is sound to send at all: it records only after the person allowed
//! the microphone, and nothing reaches the guest that the host did not write here. While the host
//! sends nothing the source is silent. Status and errors go to stderr.

use crate::audio::{dump, node_id, positions, run_tool, wait_for_pipewire};
use crate::error::{Error, Result};
use std::io::{Read, Write};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

#[derive(Debug, Clone)]
pub struct Opts {
    /// `node.name` of the source.
    pub source: String,
    pub rate: u32,
    pub channels: u32,
    /// Player latency, as `pw-play --latency` takes it (`20ms`).
    pub latency: String,
    /// How long to wait for the guest's PipeWire.
    pub timeout: Duration,
}

impl Default for Opts {
    fn default() -> Self {
        Opts {
            source: "selkie-in".into(),
            rate: 48_000,
            channels: 1,
            latency: "20ms".into(),
            timeout: Duration::from_secs(60),
        }
    }
}

/// The `pw-cli` argv that creates the source: a null sink in the `Audio/Source/Virtual` class, whose
/// input is what we play and whose output programs record. `object.linger` keeps it after `pw-cli`
/// exits; we remove it ourselves when we stop.
pub fn create_source_argv(o: &Opts) -> Vec<String> {
    let props = format!(
        "{{ factory.name=support.null-audio-sink node.name={name} node.description=\"Android microphone\" \
         media.class=Audio/Source/Virtual audio.rate={rate} audio.channels={ch} audio.position={pos} \
         object.linger=true }}",
        name = o.source,
        rate = o.rate,
        ch = o.channels,
        pos = positions(o.channels),
    );
    vec![
        "pw-cli".into(),
        "create-node".into(),
        "adapter".into(),
        props,
    ]
}

/// The `pw-metadata` argv that makes the source the configured default.
pub fn default_source_argv(o: &Opts) -> Vec<String> {
    vec![
        "pw-metadata".into(),
        "0".into(),
        "default.configured.audio.source".into(),
        format!("{{ \"name\": \"{}\" }}", o.source),
        "Spa:String:JSON".into(),
    ]
}

/// The player argv: stdin into the source. `raw` says the input has no header, where `pw-play` has
/// `--raw`; without it the caller writes [`wav_header`] first.
pub fn play_argv(o: &Opts, raw: bool) -> Vec<String> {
    let mut v: Vec<String> = vec![
        "pw-play".into(),
        "--target".into(),
        o.source.clone(),
        "-P".into(),
        "{ node.name=selkie-in-feed media.role=Communication node.dont-reconnect=true }".into(),
        "--rate".into(),
        o.rate.to_string(),
        "--channels".into(),
        o.channels.to_string(),
        "--format".into(),
        "s16".into(),
        "--latency".into(),
        o.latency.clone(),
    ];
    if raw {
        v.push("--raw".into());
    }
    v.push("-".into());
    v
}

/// A WAV header for a stream whose length isn't known: S16LE PCM, sizes at their maximum, as a
/// recorder writes to a pipe.
pub fn wav_header(rate: u32, channels: u32) -> Vec<u8> {
    let ch = channels.clamp(1, u16::MAX as u32) as u16;
    let block = ch * 2;
    let mut h = Vec::with_capacity(44);
    h.extend_from_slice(b"RIFF");
    h.extend_from_slice(&u32::MAX.to_le_bytes());
    h.extend_from_slice(b"WAVE");
    h.extend_from_slice(b"fmt ");
    h.extend_from_slice(&16u32.to_le_bytes());
    h.extend_from_slice(&1u16.to_le_bytes());
    h.extend_from_slice(&ch.to_le_bytes());
    h.extend_from_slice(&rate.to_le_bytes());
    h.extend_from_slice(&(rate * block as u32).to_le_bytes());
    h.extend_from_slice(&block.to_le_bytes());
    h.extend_from_slice(&16u16.to_le_bytes());
    h.extend_from_slice(b"data");
    h.extend_from_slice(&u32::MAX.to_le_bytes());
    h
}

/// Whether this `pw-play` takes `--raw`.
fn has_raw() -> bool {
    let argv = ["sh".to_string(), "-c".into(), "pw-play --help 2>&1".into()];
    run_tool(&argv).is_ok_and(|h| h.contains("--raw"))
}

/// The source, and whether this run created it (and so removes it).
fn ensure_source(o: &Opts) -> Result<(u32, bool)> {
    let d = wait_for_pipewire("audio-in", o.timeout)?;
    if let Some(id) = node_id(&d, &o.source) {
        eprintln!("audio-in: reusing source {} ({id})", o.source);
        return Ok((id, false));
    }
    run_tool(&create_source_argv(o))?;
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(id) = node_id(&dump()?, &o.source) {
            eprintln!("audio-in: created source {} ({id})", o.source);
            return Ok((id, true));
        }
        if Instant::now() > deadline {
            return Err(Error::internal(format!(
                "source {} did not appear after pw-cli create-node",
                o.source
            )));
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

struct Cleanup {
    source: Option<u32>,
    player: Option<Child>,
}

impl Drop for Cleanup {
    fn drop(&mut self) {
        if let Some(mut c) = self.player.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
        if let Some(id) = self.source.take() {
            let _ = run_tool(&["pw-cli".into(), "destroy".into(), id.to_string()]);
        }
    }
}

/// Copies `input` to `to` until either side stops, after `header` if there is one. Returns whether
/// `input` ended (the host stopped sending) rather than the player going away.
pub fn feed(input: &mut dyn Read, to: &mut dyn Write, header: &[u8]) -> Result<bool> {
    if to.write_all(header).is_err() {
        return Ok(false);
    }
    let mut buf = vec![0u8; 16 * 1024];
    loop {
        let n = match input.read(&mut buf) {
            Ok(0) => return Ok(true),
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(Error::internal(format!("reading stdin: {e}"))),
        };
        if to.write_all(&buf[..n]).and_then(|_| to.flush()).is_err() {
            return Ok(false);
        }
    }
}

pub fn run(o: &Opts) -> Result<i32> {
    // A player that went away must end the run with an error from write, not kill us before cleanup.
    #[cfg(unix)]
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_IGN);
    }
    let (id, ours) = ensure_source(o)?;
    let mut cleanup = Cleanup {
        source: ours.then_some(id),
        player: None,
    };
    if let Err(e) = run_tool(&default_source_argv(o)) {
        eprintln!(
            "audio-in: warn: could not make {} the default source: {e}",
            o.source
        );
    }
    let raw = has_raw();
    let argv = play_argv(o, raw);
    let mut child = Command::new(&argv[0])
        .args(&argv[1..])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()
        .map_err(|e| Error::not_found(format!("pw-play: {e}")))?;
    let mut to = child
        .stdin
        .take()
        .ok_or_else(|| Error::internal("pw-play has no stdin"))?;
    cleanup.player = Some(child);
    eprintln!(
        "audio-in: feeding {} with s16le {} Hz x{}",
        o.source, o.rate, o.channels
    );
    let header = if raw {
        Vec::new()
    } else {
        wav_header(o.rate, o.channels)
    };
    let ended = feed(&mut std::io::stdin().lock(), &mut to, &header)?;
    drop(to);
    if ended {
        return Ok(0);
    }
    let status = cleanup
        .player
        .take()
        .map(|mut c| c.wait())
        .transpose()
        .map_err(|e| Error::internal(format!("pw-play: {e}")))?;
    Ok(status.and_then(|s| s.code()).unwrap_or(1))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_source_is_a_virtual_source_programs_can_record_from() {
        let o = Opts::default();
        let argv = create_source_argv(&o);
        assert_eq!(&argv[..3], ["pw-cli", "create-node", "adapter"]);
        assert!(argv[3].contains("media.class=Audio/Source/Virtual"));
        assert!(argv[3].contains("node.name=selkie-in"));
        assert!(argv[3].contains("audio.channels=1"));
        assert!(argv[3].contains("audio.position=[ MONO ]"));
        assert_eq!(
            default_source_argv(&o)[2..4],
            [
                "default.configured.audio.source".to_string(),
                "{ \"name\": \"selkie-in\" }".to_string()
            ]
        );
    }

    #[test]
    fn the_player_reads_stdin_into_the_source() {
        let o = Opts::default();
        let raw = play_argv(&o, true);
        assert_eq!(raw[0], "pw-play");
        assert_eq!(raw[1..3], ["--target".to_string(), "selkie-in".to_string()]);
        assert_eq!(raw[raw.len() - 2..], ["--raw".to_string(), "-".to_string()]);
        let wav = play_argv(&o, false);
        assert!(!wav.contains(&"--raw".to_string()));
        assert_eq!(wav.last().unwrap(), "-");
    }

    #[test]
    fn the_wav_header_is_one_the_recorders_strip_understands() {
        let h = wav_header(48_000, 1);
        assert_eq!(h.len(), 44);
        assert_eq!(&h[0..4], b"RIFF");
        assert_eq!(u16::from_le_bytes([h[22], h[23]]), 1);
        assert_eq!(u32::from_le_bytes(h[24..28].try_into().unwrap()), 48_000);
        assert_eq!(u32::from_le_bytes(h[28..32].try_into().unwrap()), 96_000);
        // audio-out's own parser finds where the PCM starts.
        let mut strip = crate::audio::WavStrip::new();
        let mut stream = h.clone();
        stream.extend_from_slice(&[1, 2, 3, 4]);
        assert_eq!(strip.push(&stream), vec![1, 2, 3, 4]);
    }

    #[test]
    fn feeding_stops_when_the_host_stops_or_the_player_goes() {
        let mut out = Vec::new();
        let ended = feed(&mut &[9u8, 8, 7][..], &mut out, b"HD").unwrap();
        assert!(ended);
        assert_eq!(out, b"HD\x09\x08\x07");

        struct Gone;
        impl Write for Gone {
            fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
                Err(std::io::ErrorKind::BrokenPipe.into())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        assert!(!feed(&mut &[1u8][..], &mut Gone, b"").unwrap());
    }
}
