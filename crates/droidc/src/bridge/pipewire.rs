//! A control-only native `PipeWire` client, so static builds need neither libpipewire nor pw-link.
//!
//! Protocol v3 uses native-endian words and eight-byte-aligned SPA PODs. We never bind media
//! objects or receive their shared-memory descriptors: ordinary socket reads discard ancillary
//! descriptors (the kernel closes them), and the capture process handles the media itself.

use std::collections::HashMap;
use std::ffi::OsString;
use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::time::{Duration, Instant};

const MAX_FRAME: usize = 1024 * 1024;
const MAX_GLOBALS: usize = 65_536;
const MAX_PROPERTIES: u32 = 1024;
const ASYNC: u32 = 1 << 30;
const NODE: &str = "PipeWire:Interface:Node";
const PORT: &str = "PipeWire:Interface:Port";
const LINK: &str = "PipeWire:Interface:Link";

/// The non-lingering link belongs to this client and disappears when its socket is closed.
#[derive(Debug)]
pub(super) struct Link {
    _stream: UnixStream,
}

impl Link {
    pub(super) fn connect(node: u32, capture: &str, timeout: Duration) -> io::Result<Self> {
        let endpoint = endpoint(|name| std::env::var_os(name))?;
        Self::connect_at(endpoint, node, capture, timeout)
    }

    fn connect_at(
        endpoint: PathBuf,
        node: u32,
        capture: &str,
        timeout: Duration,
    ) -> io::Result<Self> {
        let deadline = Instant::now()
            .checked_add(timeout)
            .ok_or_else(|| invalid("PipeWire timeout is too large"))?;
        remaining(deadline)?;
        let mut client = Client {
            stream: UnixStream::connect(endpoint)?,
            deadline,
            sequence: 0,
            graph: Graph::default(),
            bound: false,
        };
        client.send(0, 1, structure(&[int(3)]))?;
        client.send(
            1,
            2,
            structure(&[dictionary(&[
                ("application.name", "droidc bridge"),
                ("application.id", "droidc"),
                ("media.role", "Screen"),
            ])]),
        )?;
        client.send(0, 5, structure(&[int(3), int(2)]))?;
        let initial = client.sync()?;
        client.wait_done(initial)?;

        // Ports can appear after the initial registry snapshot, especially while pipewiresrc
        // negotiates its format. Only pick after a round trip has drained the current snapshot.
        let ports = loop {
            if let Some(ports) = client.graph.pair(node, capture)? {
                break ports;
            }
            client.event()?;
            if client.graph.pair(node, capture)?.is_some() {
                let seq = client.sync()?;
                client.wait_done(seq)?;
            }
        };
        let output_node = node.to_string();
        let output_port = ports.0.to_string();
        let input_node = ports.1.to_string();
        let input_port = ports.2.to_string();
        // Stop observing other applications once discovery is complete. This client only owns
        // a link afterwards; unrelated registry traffic must not fill its idle receive buffer.
        client.send(0, 7, structure(&[int(2)]))?;
        client.send(
            0,
            6,
            structure(&[
                string("link-factory"),
                string(LINK),
                int(3),
                dictionary(&[
                    ("link.output.node", &output_node),
                    ("link.output.port", &output_port),
                    ("link.input.node", &input_node),
                    ("link.input.port", &input_port),
                    ("object.linger", "false"),
                ]),
                int(3),
            ]),
        )?;
        let seq = client.sync()?;
        client.wait_done(seq)?;
        if !client.bound {
            return Err(invalid("PipeWire did not bind the created link"));
        }
        Ok(Self {
            _stream: client.stream,
        })
    }
}

fn endpoint(mut getenv: impl FnMut(&str) -> Option<OsString>) -> io::Result<PathBuf> {
    let remote = PathBuf::from(getenv("PIPEWIRE_REMOTE").unwrap_or_else(|| "pipewire-0".into()));
    if remote.is_absolute() {
        return Ok(remote);
    }
    let runtime = getenv("PIPEWIRE_RUNTIME_DIR")
        .or_else(|| getenv("XDG_RUNTIME_DIR"))
        .or_else(|| getenv("USERPROFILE"))
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                "PipeWire needs PIPEWIRE_RUNTIME_DIR, XDG_RUNTIME_DIR or USERPROFILE",
            )
        })?;
    Ok(PathBuf::from(runtime).join(remote))
}

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}

fn remaining(deadline: Instant) -> io::Result<Duration> {
    deadline
        .checked_duration_since(Instant::now())
        .filter(|duration| !duration.is_zero())
        .ok_or_else(|| io::Error::new(io::ErrorKind::TimedOut, "PipeWire link timed out"))
}

struct Client {
    stream: UnixStream,
    deadline: Instant,
    sequence: u32,
    graph: Graph,
    bound: bool,
}

impl Client {
    fn send(&mut self, id: u32, opcode: u8, mut payload: Vec<u8>) -> io::Result<u32> {
        let sequence = self.sequence;
        self.sequence = (sequence + 1) & (ASYNC - 1);
        let size = u32::try_from(payload.len()).map_err(|_| invalid("PipeWire frame too large"))?;
        if payload.len() > MAX_FRAME {
            return Err(invalid("PipeWire frame too large"));
        }
        let mut frame = Vec::with_capacity(16 + payload.len());
        for word in [id, (u32::from(opcode) << 24) | size, sequence, 0] {
            frame.extend_from_slice(&word.to_ne_bytes());
        }
        frame.append(&mut payload);
        let mut bytes = frame.as_slice();
        while !bytes.is_empty() {
            self.stream
                .set_write_timeout(Some(remaining(self.deadline)?))?;
            match self.stream.write(bytes) {
                Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                Ok(size) => bytes = &bytes[size..],
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => return Err(error),
            }
        }
        Ok(sequence)
    }

    fn sync(&mut self) -> io::Result<u32> {
        let seq = self.sequence | ASYNC;
        self.send(0, 2, structure(&[int(0), int(seq)]))?;
        Ok(seq)
    }

    fn wait_done(&mut self, seq: u32) -> io::Result<()> {
        loop {
            if self.event()? == Some(seq) {
                return Ok(());
            }
        }
    }

    fn event(&mut self) -> io::Result<Option<u32>> {
        let (id, opcode, payload) = read_frame(&mut self.stream, self.deadline)?;
        self.dispatch(id, opcode, &payload).map_err(|error| {
            io::Error::new(
                error.kind(),
                format!("PipeWire event {id}/{opcode}: {error}"),
            )
        })
    }

    fn dispatch(&mut self, id: u32, opcode: u8, payload: &[u8]) -> io::Result<Option<u32>> {
        match (id, opcode) {
            (0, 1 | 2) => {
                let mut pod = Pod::structure(payload)?;
                let object = pod.int()?;
                let seq = pod.int()?;
                pod.end()?;
                if opcode == 2 {
                    self.send(0, 3, structure(&[int(object), int(seq)]))?;
                } else if object == 0 {
                    return Ok(Some(seq));
                }
            }
            (0, 3) => {
                let mut pod = Pod::structure(payload)?;
                let object = pod.int()?;
                let seq = pod.int()?;
                let result = i32::from_ne_bytes(pod.int()?.to_ne_bytes());
                let text = pod.string()?;
                return Err(io::Error::other(format!(
                    "PipeWire object {object} sequence {seq}: {text} ({result})"
                )));
            }
            (0, 4) => {
                let mut pod = Pod::structure(payload)?;
                if pod.int()? == 3 {
                    return Err(invalid("PipeWire removed the link"));
                }
            }
            (0, 5 | 8) => {
                let mut pod = Pod::structure(payload)?;
                let proxy = pod.int()?;
                let _global = pod.int()?;
                if proxy == 3 {
                    self.bound = true;
                }
            }
            (2, 0) => self.graph.global(payload)?,
            (2, 1) => {
                let mut pod = Pod::structure(payload)?;
                let id = pod.int()?;
                pod.end()?;
                self.graph.remove(id);
            }
            (3, 0) => {
                let mut pod = Pod::structure(payload)?;
                for _ in 0..5 {
                    pod.int()?;
                }
                pod.value(5)?; // SPA Long: change mask.
                let state = pod.int()?;
                let error = pod.optional_string()?.unwrap_or("link negotiation failed");
                if state == u32::from_ne_bytes((-2_i32).to_ne_bytes()) {
                    return Err(io::Error::other(format!("PipeWire link: {error}")));
                }
            }
            // Core/client information and unrelated interfaces are not needed for control.
            _ => {}
        }
        Ok(None)
    }
}

fn read_exact(stream: &mut UnixStream, mut bytes: &mut [u8], deadline: Instant) -> io::Result<()> {
    while !bytes.is_empty() {
        stream.set_read_timeout(Some(remaining(deadline)?))?;
        match stream.read(bytes) {
            Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
            Ok(size) => bytes = &mut bytes[size..],
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

fn read_frame(stream: &mut UnixStream, deadline: Instant) -> io::Result<(u32, u8, Vec<u8>)> {
    let mut header = [0; 16];
    read_exact(stream, &mut header, deadline)?;
    let id = word(&header[..4])?;
    let op_size = word(&header[4..8])?;
    let size = usize::try_from(op_size & 0x00ff_ffff).unwrap();
    if size > MAX_FRAME {
        return Err(invalid("PipeWire frame exceeds the size limit"));
    }
    if word(&header[12..16])? > 1024 {
        return Err(invalid("PipeWire frame has too many descriptors"));
    }
    let mut payload = vec![0; size];
    read_exact(stream, &mut payload, deadline)?;
    Ok((id, u8::try_from(op_size >> 24).unwrap(), payload))
}

#[derive(Default)]
struct Graph {
    nodes: HashMap<u32, String>,
    ports: HashMap<u32, Port>,
}

struct Port {
    node: u32,
    local: u32,
    output: bool,
}

impl Graph {
    fn global(&mut self, payload: &[u8]) -> io::Result<()> {
        let mut pod = Pod::structure(payload)?;
        let id = pod.int()?;
        let _permissions = pod.int()?;
        let kind = pod.string()?;
        let _version = pod.int()?;
        // Ignore unknown interfaces, including their interface-specific properties.
        if kind != NODE && kind != PORT {
            return Ok(());
        }
        let props = pod.dictionary()?;
        pod.end()?;
        if self.nodes.len() + self.ports.len() >= MAX_GLOBALS {
            return Err(invalid("PipeWire registry exceeds the size limit"));
        }
        if kind == NODE {
            self.nodes
                .insert(id, props.get("node.name").copied().unwrap_or("").to_owned());
        } else if let (Some(node), Some(port), Some(direction)) = (
            props.get("node.id"),
            props.get("port.id"),
            props.get("port.direction"),
        ) {
            let output = match *direction {
                "out" => true,
                "in" => false,
                _ => return Err(invalid("Invalid PipeWire port direction")),
            };
            self.ports.insert(
                id,
                Port {
                    node: node
                        .parse()
                        .map_err(|_| invalid("Invalid PipeWire node.id"))?,
                    local: port
                        .parse()
                        .map_err(|_| invalid("Invalid PipeWire port.id"))?,
                    output,
                },
            );
        }
        Ok(())
    }

    fn remove(&mut self, id: u32) {
        if self.nodes.remove(&id).is_some() {
            self.ports.retain(|_, port| port.node != id);
        }
        self.ports.remove(&id);
    }

    fn pair(&self, source: u32, capture: &str) -> io::Result<Option<(u32, u32, u32)>> {
        let mut inputs = self
            .nodes
            .iter()
            .filter_map(|(&id, name)| (name == capture).then_some(id));
        let Some(input) = inputs.next() else {
            return Ok(None);
        };
        if inputs.next().is_some() {
            return Err(invalid("Ambiguous PipeWire capture node name"));
        }
        if !self.nodes.contains_key(&source) {
            return Ok(None);
        }
        let select = |node, output| {
            let mut ports = self
                .ports
                .values()
                .filter(|port| port.node == node && port.output == output);
            let first = ports.next().map(|port| port.local);
            if ports.next().is_some() {
                return Err(invalid("Ambiguous PipeWire video ports"));
            }
            Ok(first)
        };
        match (select(source, true)?, select(input, false)?) {
            (Some(output), Some(port)) => Ok(Some((output, input, port))),
            _ => Ok(None),
        }
    }
}

fn word(bytes: &[u8]) -> io::Result<u32> {
    Ok(u32::from_ne_bytes(
        bytes
            .try_into()
            .map_err(|_| invalid("Truncated PipeWire word"))?,
    ))
}

/// A cursor into one struct, not a recursive parser: nesting and allocations are bounded.
struct Pod<'a> {
    bytes: &'a [u8],
}

impl<'a> Pod<'a> {
    fn structure(bytes: &'a [u8]) -> io::Result<Self> {
        let mut outer = Self { bytes };
        let inner = outer.value(14)?;
        // Newer native-v3 servers append a footer: Struct { [Id opcode, Struct payload]* }.
        // Its generation bookkeeping is only needed when binding registry objects by serial.
        if !outer.bytes.is_empty() {
            let mut footer = Self {
                bytes: outer.value(14)?,
            };
            while !footer.bytes.is_empty() {
                word(footer.value(3)?)?;
                footer.value(14)?;
            }
        }
        outer.end()?;
        Ok(Self { bytes: inner })
    }

    fn value(&mut self, kind: u32) -> io::Result<&'a [u8]> {
        let header = self
            .bytes
            .get(..8)
            .ok_or_else(|| invalid("Truncated PipeWire POD header"))?;
        let size = usize::try_from(word(&header[..4])?).unwrap();
        let actual = word(&header[4..])?;
        if actual != kind {
            return Err(invalid(format!(
                "Unexpected PipeWire POD type {actual}, expected {kind}"
            )));
        }
        let end = 8_usize
            .checked_add(size)
            .ok_or_else(|| invalid("PipeWire POD size overflow"))?;
        let padded = end
            .checked_add(7)
            .map(|size| size & !7)
            .ok_or_else(|| invalid("PipeWire POD padding overflow"))?;
        if padded > self.bytes.len() {
            return Err(invalid("Truncated PipeWire POD body"));
        }
        let value = &self.bytes[8..end];
        self.bytes = &self.bytes[padded..];
        Ok(value)
    }

    fn int(&mut self) -> io::Result<u32> {
        word(self.value(4)?)
    }

    fn string(&mut self) -> io::Result<&'a str> {
        self.optional_string()?
            .ok_or_else(|| invalid("Null PipeWire string"))
    }

    fn optional_string(&mut self) -> io::Result<Option<&'a str>> {
        if self
            .bytes
            .get(4..8)
            .is_some_and(|bytes| word(bytes).is_ok_and(|kind| kind == 1))
        {
            if !self.value(1)?.is_empty() {
                return Err(invalid("Invalid PipeWire null POD"));
            }
            return Ok(None);
        }
        let value = self.value(8)?;
        if value.is_empty() {
            return Ok(None);
        }
        let Some((&0, text)) = value.split_last() else {
            return Err(invalid("Unterminated PipeWire string"));
        };
        if text.contains(&0) {
            return Err(invalid("Embedded NUL in PipeWire string"));
        }
        std::str::from_utf8(text)
            .map(Some)
            .map_err(|_| invalid("Invalid UTF-8 in PipeWire string"))
    }

    fn dictionary(&mut self) -> io::Result<HashMap<&'a str, &'a str>> {
        let mut pod = Self {
            bytes: self.value(14)?,
        };
        let count = pod.int()?;
        if count > MAX_PROPERTIES {
            return Err(invalid("PipeWire dictionary exceeds the size limit"));
        }
        let mut props = HashMap::new();
        for _ in 0..count {
            let key = pod.string()?;
            let value = pod.string()?;
            if props.insert(key, value).is_some() {
                return Err(invalid("Duplicate PipeWire property"));
            }
        }
        pod.end()?;
        Ok(props)
    }

    fn end(self) -> io::Result<()> {
        if self.bytes.is_empty() {
            Ok(())
        } else {
            Err(invalid("Trailing PipeWire POD data"))
        }
    }
}

fn value(kind: u32, bytes: &[u8]) -> Vec<u8> {
    let mut pod = Vec::with_capacity(8 + bytes.len() + 7);
    pod.extend_from_slice(&u32::try_from(bytes.len()).unwrap().to_ne_bytes());
    pod.extend_from_slice(&kind.to_ne_bytes());
    pod.extend_from_slice(bytes);
    pod.resize((pod.len() + 7) & !7, 0);
    pod
}

fn int(number: u32) -> Vec<u8> {
    value(4, &number.to_ne_bytes())
}

fn string(text: &str) -> Vec<u8> {
    let mut bytes = text.as_bytes().to_vec();
    bytes.push(0);
    value(8, &bytes)
}

fn structure(fields: &[Vec<u8>]) -> Vec<u8> {
    value(14, &fields.concat())
}

fn dictionary(props: &[(&str, &str)]) -> Vec<u8> {
    let mut fields = vec![int(u32::try_from(props.len()).unwrap())];
    for (key, value) in props {
        fields.push(string(key));
        fields.push(string(value));
    }
    structure(&fields)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixListener;
    use std::process::{Child, Command, Stdio};
    use std::thread;

    const TIMEOUT: Duration = Duration::from_secs(5);

    fn directory() -> tempfile::TempDir {
        tempfile::Builder::new().prefix("pw-").tempdir().unwrap()
    }

    fn server(stream: UnixStream) -> Client {
        Client {
            stream,
            deadline: Instant::now() + TIMEOUT,
            sequence: 0,
            graph: Graph::default(),
            bound: false,
        }
    }

    fn receive(server: &mut Client, expected_id: u32, expected_opcode: u8) -> Vec<u8> {
        let (id, opcode, payload) = read_frame(&mut server.stream, server.deadline).unwrap();
        assert_eq!((id, opcode), (expected_id, expected_opcode));
        payload
    }

    fn done(server: &mut Client) {
        let payload = receive(server, 0, 2);
        let mut pod = Pod::structure(&payload).unwrap();
        assert_eq!(pod.int().unwrap(), 0);
        let seq = pod.int().unwrap();
        assert_ne!(seq & ASYNC, 0);
        pod.end().unwrap();
        server.send(0, 1, structure(&[int(0), int(seq)])).unwrap();
    }

    fn handshake(server: &mut Client) {
        let hello = receive(server, 0, 1);
        let mut pod = Pod::structure(&hello).unwrap();
        assert_eq!(pod.int().unwrap(), 3);
        pod.end().unwrap();
        let props = receive(server, 1, 2);
        let mut pod = Pod::structure(&props).unwrap();
        assert_eq!(
            pod.dictionary().unwrap().get("application.name"),
            Some(&"droidc bridge")
        );
        pod.end().unwrap();
        let registry = receive(server, 0, 5);
        let mut pod = Pod::structure(&registry).unwrap();
        assert_eq!(pod.int().unwrap(), 3);
        assert_eq!(pod.int().unwrap(), 2);
        pod.end().unwrap();
    }

    fn global(server: &mut Client, id: u32, kind: &str, props: &[(&str, &str)]) {
        server
            .send(
                2,
                0,
                structure(&[
                    int(id),
                    int(u32::MAX),
                    string(kind),
                    int(3),
                    dictionary(props),
                ]),
            )
            .unwrap();
    }

    fn nodes(server: &mut Client) {
        // A numeric source ID works even when the producer did not publish node.name.
        global(server, 42, NODE, &[]);
        global(server, 43, NODE, &[("node.name", "capture")]);
    }

    fn ports(server: &mut Client) {
        global(
            server,
            100,
            PORT,
            &[
                ("node.id", "42"),
                ("port.id", "7"),
                ("port.direction", "out"),
            ],
        );
        global(
            server,
            101,
            PORT,
            &[
                ("node.id", "43"),
                ("port.id", "9"),
                ("port.direction", "in"),
            ],
        );
    }

    fn creation(server: &mut Client) {
        let destroy = receive(server, 0, 7);
        assert_eq!(Pod::structure(&destroy).unwrap().int().unwrap(), 2);
        let create = receive(server, 0, 6);
        let mut pod = Pod::structure(&create).unwrap();
        assert_eq!(pod.string().unwrap(), "link-factory");
        assert_eq!(pod.string().unwrap(), LINK);
        assert_eq!(pod.int().unwrap(), 3);
        let props = pod.dictionary().unwrap();
        assert_eq!(props.len(), 5);
        assert_eq!(props["link.output.node"], "42");
        assert_eq!(props["link.output.port"], "7");
        assert_eq!(props["link.input.node"], "43");
        assert_eq!(props["link.input.port"], "9");
        assert_eq!(props["object.linger"], "false");
        assert_eq!(pod.int().unwrap(), 3);
        pod.end().unwrap();
    }

    fn link_info(server: &mut Client, state: i32, error: Vec<u8>) {
        server
            .send(
                3,
                0,
                structure(&[
                    int(200),
                    int(42),
                    int(7),
                    int(43),
                    int(9),
                    value(5, &0_u64.to_ne_bytes()),
                    int(u32::from_ne_bytes(state.to_ne_bytes())),
                    error,
                    value(1, &[]),
                    dictionary(&[]),
                ]),
            )
            .unwrap();
    }

    fn mock(
        action: impl FnOnce(&mut Client) + Send + 'static,
    ) -> (tempfile::TempDir, PathBuf, thread::JoinHandle<()>) {
        let dir = directory();
        let path = dir.path().join("socket");
        let listener = UnixListener::bind(&path).unwrap();
        let handle = thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            action(&mut server(stream));
        });
        (dir, path, handle)
    }

    #[test]
    fn creates_exact_ports_handles_ping_and_owns_link_until_drop() {
        let (_dir, path, handle) = mock(|server| {
            handshake(server);
            nodes(server);
            ports(server);
            server
                .send(0, 1, structure(&[int(0), int(ASYNC | 0x63)]))
                .unwrap();
            server
                .send(0, 1, structure(&[int(2), int(ASYNC | 3)]))
                .unwrap();
            // Unrelated interface properties need not have the Node/Port schema.
            server
                .send(
                    2,
                    0,
                    structure(&[int(500), int(0), string("Unknown"), int(99)]),
                )
                .unwrap();
            server.send(0, 2, structure(&[int(0), int(123)])).unwrap();
            done(server);
            let pong = receive(server, 0, 3);
            let mut pod = Pod::structure(&pong).unwrap();
            assert_eq!(pod.int().unwrap(), 0);
            assert_eq!(pod.int().unwrap(), 123);
            creation(server);
            server.send(0, 5, structure(&[int(3), int(200)])).unwrap();
            link_info(server, 3, value(1, &[]));
            done(server);
            let mut byte = [0];
            server
                .stream
                .set_read_timeout(Some(Duration::from_millis(100)))
                .unwrap();
            assert!(matches!(
                server.stream.read(&mut byte).unwrap_err().kind(),
                io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
            ));
            server.stream.set_read_timeout(Some(TIMEOUT)).unwrap();
            assert_eq!(server.stream.read(&mut byte).unwrap(), 0);
        });
        let link = Link::connect_at(path, 42, "capture", TIMEOUT).unwrap();
        thread::sleep(Duration::from_millis(200));
        drop(link);
        handle.join().unwrap();
    }

    #[test]
    fn waits_for_delayed_ports_and_removes_stale_ports() {
        let (_dir, path, handle) = mock(|server| {
            handshake(server);
            nodes(server);
            global(
                server,
                99,
                PORT,
                &[
                    ("node.id", "42"),
                    ("port.id", "3"),
                    ("port.direction", "out"),
                ],
            );
            server.send(2, 1, structure(&[int(99)])).unwrap();
            done(server);
            thread::sleep(Duration::from_millis(20));
            ports(server);
            done(server);
            creation(server);
            server.send(0, 5, structure(&[int(3), int(200)])).unwrap();
            done(server);
        });
        Link::connect_at(path, 42, "capture", TIMEOUT).unwrap();
        handle.join().unwrap();
    }

    #[test]
    fn removes_nodes_and_all_their_ports() {
        let mut client = server(UnixStream::pair().unwrap().0);
        client.graph.nodes.insert(42, String::new());
        client.graph.nodes.insert(43, "capture".into());
        client.graph.ports.insert(
            100,
            Port {
                node: 42,
                local: 7,
                output: true,
            },
        );
        client.graph.remove(42);
        assert!(client.graph.ports.is_empty());
        assert!(client.graph.pair(42, "capture").unwrap().is_none());
    }

    #[test]
    fn reports_core_and_negotiation_errors() {
        for core in [true, false] {
            let (_dir, path, handle) = mock(move |server| {
                handshake(server);
                nodes(server);
                ports(server);
                done(server);
                creation(server);
                if core {
                    server
                        .send(
                            0,
                            3,
                            structure(&[int(3), int(6), int(u32::MAX), string("denied by server")]),
                        )
                        .unwrap();
                } else {
                    link_info(server, -2, string("denied by server"));
                }
                // The client writes its sync request right after the create request. Consume it
                // before dropping the socket; otherwise the write can race the close and fail
                // with EPIPE/ECONNRESET, masking the error under test.
                receive(server, 0, 2);
            });
            let error = Link::connect_at(path, 42, "capture", TIMEOUT).unwrap_err();
            assert!(error.to_string().contains("denied by server"), "{error}");
            handle.join().unwrap();
        }
    }

    #[test]
    fn does_not_accept_unbound_or_removed_link() {
        for removed in [true, false] {
            let (_dir, path, handle) = mock(move |server| {
                handshake(server);
                nodes(server);
                ports(server);
                done(server);
                creation(server);
                if removed {
                    server.send(0, 4, structure(&[int(3)])).unwrap();
                } else {
                    done(server);
                }
            });
            let error = Link::connect_at(path, 42, "capture", TIMEOUT).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidData);
            handle.join().unwrap();
        }
    }

    #[test]
    fn refuses_ambiguous_nodes_and_ports() {
        for duplicate_node in [true, false] {
            let (_dir, path, handle) = mock(move |server| {
                handshake(server);
                nodes(server);
                ports(server);
                if duplicate_node {
                    global(server, 44, NODE, &[("node.name", "capture")]);
                } else {
                    global(
                        server,
                        102,
                        PORT,
                        &[
                            ("node.id", "42"),
                            ("port.id", "8"),
                            ("port.direction", "out"),
                        ],
                    );
                }
                done(server);
            });
            let error = Link::connect_at(path, 42, "capture", TIMEOUT).unwrap_err();
            assert!(error.to_string().contains("Ambiguous"), "{error}");
            handle.join().unwrap();
        }
    }

    #[test]
    fn bounds_wait_for_missing_ports_and_zero_timeout() {
        let (_dir, path, handle) = mock(|server| {
            handshake(server);
            nodes(server);
            done(server);
            thread::sleep(Duration::from_millis(300));
        });
        let start = Instant::now();
        let error =
            Link::connect_at(path.clone(), 42, "capture", Duration::from_millis(100)).unwrap_err();
        assert!(matches!(
            error.kind(),
            io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
        ));
        assert!(start.elapsed() < Duration::from_secs(1));
        assert_eq!(
            Link::connect_at(path, 42, "capture", Duration::ZERO)
                .unwrap_err()
                .kind(),
            io::ErrorKind::TimedOut
        );
        handle.join().unwrap();
    }

    #[test]
    fn endpoint_uses_native_runtime_precedence_and_absolute_remote() {
        for (vars, expected) in [
            (
                vec![
                    ("PIPEWIRE_RUNTIME_DIR", "/pw"),
                    ("XDG_RUNTIME_DIR", "/xdg"),
                    ("USERPROFILE", "/profile"),
                ],
                "/pw/pipewire-0",
            ),
            (
                vec![("XDG_RUNTIME_DIR", "/xdg"), ("USERPROFILE", "/profile")],
                "/xdg/pipewire-0",
            ),
            (vec![("USERPROFILE", "/profile")], "/profile/pipewire-0"),
            (
                vec![("PIPEWIRE_REMOTE", "/absolute/custom")],
                "/absolute/custom",
            ),
            (
                vec![("PIPEWIRE_REMOTE", "custom"), ("XDG_RUNTIME_DIR", "/xdg")],
                "/xdg/custom",
            ),
        ] {
            assert_eq!(
                endpoint(|name| vars
                    .iter()
                    .find(|(key, _)| *key == name)
                    .map(|(_, v)| v.into()))
                .unwrap(),
                PathBuf::from(expected)
            );
        }
        assert_eq!(
            endpoint(|_| None).unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
    }

    #[test]
    fn pod_rejects_malformed_values_and_bounded_dictionaries() {
        for bytes in [
            vec![],
            vec![0; 7],
            value(4, &0_u32.to_ne_bytes()),
            {
                let mut pod = structure(&[int(0)]);
                pod[..4].copy_from_slice(&u32::MAX.to_ne_bytes());
                pod
            },
            {
                let mut pod = structure(&[int(0)]);
                pod.pop();
                pod
            },
            {
                let mut pod = structure(&[]);
                pod.extend_from_slice(&int(0));
                pod
            },
        ] {
            assert!(Pod::structure(&bytes).is_err());
        }
        for bytes in [
            value(8, b"unterminated"),
            value(8, b"embedded\0nul\0"),
            value(8, &[0xff, 0]),
            value(8, &[]),
        ] {
            assert!(Pod { bytes: &bytes }.string().is_err());
        }
        for bytes in [
            structure(&[int(MAX_PROPERTIES + 1)]),
            dictionary(&[("duplicate", "one"), ("duplicate", "two")]),
            structure(&[int(1)]),
        ] {
            assert!(Pod { bytes: &bytes }.dictionary().is_err());
        }
        assert!(Pod { bytes: &int(1) }.value(8).is_err());
        assert!(Pod {
            bytes: &value(4, &[0])
        }
        .int()
        .is_err());
        assert_eq!(
            Pod {
                bytes: &string("hello")
            }
            .string()
            .unwrap(),
            "hello"
        );
    }

    #[test]
    fn pod_accepts_standard_footer_but_rejects_malformed_footer() {
        let footer = structure(&[
            value(3, &0_u32.to_ne_bytes()),
            structure(&[value(5, &16_u64.to_ne_bytes())]),
        ]);
        let mut bytes = structure(&[int(0), int(ASYNC)]);
        bytes.extend_from_slice(&footer);
        let mut pod = Pod::structure(&bytes).unwrap();
        assert_eq!(pod.int().unwrap(), 0);
        assert_eq!(pod.int().unwrap(), ASYNC);
        pod.end().unwrap();
        for footer in [
            structure(&[int(0), structure(&[])]),
            structure(&[value(3, &[0])]),
            structure(&[value(3, &0_u32.to_ne_bytes()), int(0)]),
        ] {
            let mut bytes = structure(&[]);
            bytes.extend_from_slice(&footer);
            assert!(Pod::structure(&bytes).is_err());
        }
    }

    #[test]
    fn send_bounds_payload_size_and_blocked_writes() {
        let (stream, _peer) = UnixStream::pair().unwrap();
        let mut client = server(stream);
        assert_eq!(
            client
                .send(0, 1, vec![0; MAX_FRAME + 1])
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidData
        );
        let start = Instant::now();
        client.deadline = start + Duration::from_millis(100);
        let error = client.send(0, 1, vec![0; MAX_FRAME]).unwrap_err();
        assert!(matches!(
            error.kind(),
            io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
        ));
        assert!(start.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn wire_uses_spa_struct_14_and_native_endian_v3_header() {
        let (stream, mut peer) = UnixStream::pair().unwrap();
        server(stream).send(0, 1, structure(&[int(3)])).unwrap();
        let mut bytes = [0; 40];
        peer.read_exact(&mut bytes).unwrap();
        let words: Vec<_> = bytes
            .as_chunks::<4>()
            .0
            .iter()
            .map(|word| u32::from_ne_bytes(*word))
            .collect();
        assert_eq!(words, [0, (1 << 24) | 0x18, 0, 0, 16, 14, 4, 4, 3, 0]);
    }

    #[test]
    fn framing_rejects_oversize_truncation_and_partial_reads_are_deadline_bounded() {
        for mode in 0..4 {
            let (mut reader, mut writer) = UnixStream::pair().unwrap();
            let handle = thread::spawn(move || match mode {
                0 | 1 => {
                    let size = if mode == 0 {
                        u32::try_from(MAX_FRAME).unwrap() + 1
                    } else {
                        8
                    };
                    let fds = if mode == 1 { 1025 } else { 0 };
                    for word in [0_u32, size, 0, fds] {
                        writer.write_all(&word.to_ne_bytes()).unwrap();
                    }
                }
                2 => writer.write_all(&[0; 7]).unwrap(),
                _ => {
                    for _ in 0..5 {
                        if writer.write_all(&[0]).is_err() {
                            break;
                        }
                        thread::sleep(Duration::from_millis(50));
                    }
                }
            });
            let start = Instant::now();
            let error = read_frame(&mut reader, start + Duration::from_millis(100)).unwrap_err();
            if mode <= 1 {
                assert_eq!(error.kind(), io::ErrorKind::InvalidData);
            } else if mode == 2 {
                assert_eq!(error.kind(), io::ErrorKind::UnexpectedEof);
            } else {
                assert!(start.elapsed() < Duration::from_millis(200));
            }
            drop(reader);
            handle.join().unwrap();
        }
    }

    struct Process(Child);

    impl Drop for Process {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    fn available(program: &str, args: &[&str]) -> bool {
        Command::new(program)
            .args(args)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
    }

    struct Environment(Vec<(&'static str, Option<OsString>)>);

    impl Environment {
        fn set(vars: &[(&'static str, &std::ffi::OsStr)]) -> Self {
            let saved = vars
                .iter()
                .map(|(name, value)| {
                    let previous = std::env::var_os(name);
                    std::env::set_var(name, value);
                    (*name, previous)
                })
                .collect();
            Self(saved)
        }
    }

    impl Drop for Environment {
        fn drop(&mut self) {
            for (name, value) in &self.0 {
                if let Some(value) = value {
                    std::env::set_var(name, value);
                } else {
                    std::env::remove_var(name);
                }
            }
        }
    }

    fn snapshot() -> serde_json::Value {
        let output = Command::new("pw-dump").output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice(&output.stdout).unwrap()
    }

    fn has_link(snapshot: &serde_json::Value, node: u32) -> bool {
        snapshot
            .as_array()
            .unwrap()
            .iter()
            .any(|object| object["type"] == LINK && object["info"]["output-node-id"] == node)
    }

    #[test]
    fn fallback_failure_preserves_capture_diagnostics() {
        use std::os::unix::fs::PermissionsExt;

        let _lock = crate::supervise::CHILD_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (dir, path, handle) = mock(|server| {
            handshake(server);
            done(server);
            thread::sleep(Duration::from_millis(150));
            server
                .send(
                    0,
                    3,
                    structure(&[int(0), int(0), int(u32::MAX), string("link rejected")]),
                )
                .unwrap();
        });
        let gst = dir.path().join("gst");
        std::fs::write(
            &gst,
            "#!/bin/sh\nsleep 0.02\necho 'capture negotiation diagnostic' >&2\nexec sleep 10\n",
        )
        .unwrap();
        std::fs::set_permissions(&gst, std::fs::Permissions::from_mode(0o755)).unwrap();
        let _env = Environment::set(&[("PIPEWIRE_REMOTE", path.as_os_str())]);
        let missing = dir.path().join("missing-pw-link");
        let error = super::super::spawn_capture_with(
            42,
            &[],
            &[],
            Stdio::null(),
            gst.to_str().unwrap(),
            missing.to_str().unwrap(),
        )
        .unwrap_err();
        assert!(error.message.contains("link rejected"), "{error}");
        assert!(
            error.message.contains("capture negotiation diagnostic"),
            "{error}"
        );
        handle.join().unwrap();
    }

    fn live_server(dir: &std::path::Path) -> (Process, Process, u32) {
        let endpoint = dir.join("pipewire-0");
        let config = dir.join("pipewire.conf");
        std::fs::write(
            &config,
            "context.properties = { core.daemon = true core.name = pipewire-0 }\n\
             context.spa-libs = { support.* = support/libspa-support }\n\
             context.modules = [\n\
               { name = libpipewire-module-protocol-native }\n\
               { name = libpipewire-module-client-node }\n\
               { name = libpipewire-module-link-factory }\n\
               { name = libpipewire-module-metadata }\n\
               { name = libpipewire-module-access args = { access.force = unrestricted } }\n\
             ]\n",
        )
        .unwrap();
        let daemon_log = std::fs::File::create(dir.join("daemon.log")).unwrap();
        let mut daemon = Process(
            Command::new("pipewire")
                .arg("-c")
                .arg(&config)
                .stdout(Stdio::null())
                .stderr(daemon_log)
                .spawn()
                .unwrap(),
        );
        let deadline = Instant::now() + TIMEOUT;
        while UnixStream::connect(&endpoint).is_err() {
            assert!(daemon.0.try_wait().unwrap().is_none(), "PipeWire exited");
            assert!(Instant::now() < deadline, "PipeWire socket did not appear");
            thread::sleep(Duration::from_millis(20));
        }
        let producer_log = std::fs::File::create(dir.join("producer.log")).unwrap();
        let mut producer = Process(
            Command::new("gst-launch-1.0")
                .args([
                    "-q",
                    "videotestsrc",
                    "is-live=true",
                    "pattern=red",
                    "!",
                    "video/x-raw,format=BGRx,width=32,height=24,framerate=10/1",
                    "!",
                    "pipewiresink",
                    "mode=provide",
                    "stream-properties=props,node.name=droidc-test-video,media.class=Stream/Output/Video",
                ])
                .stdout(Stdio::null())
                .stderr(producer_log)
                .spawn()
                .unwrap(),
        );
        let node = loop {
            assert!(
                producer.0.try_wait().unwrap().is_none(),
                "video producer exited: {}",
                std::fs::read_to_string(dir.join("producer.log")).unwrap()
            );
            if let Some(node) = snapshot().as_array().unwrap().iter().find(|object| {
                object["type"] == NODE
                    && object["info"]["props"]["node.name"] == "droidc-test-video"
            }) {
                assert_eq!(node["info"]["props"]["media.class"], "Stream/Output/Video");
                break u32::try_from(node["id"].as_u64().unwrap()).unwrap();
            }
            assert!(
                Instant::now() < deadline,
                "video producer node did not appear"
            );
            thread::sleep(Duration::from_millis(20));
        };
        (daemon, producer, node)
    }

    #[test]
    fn live_video_fallback_delivers_frame_and_wait_removes_link() {
        let _lock = crate::supervise::CHILD_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !available("pipewire", &["--version"])
            || !available("pw-dump", &["--version"])
            || !available("gst-inspect-1.0", &["pipewiresrc"])
            || !available("gst-inspect-1.0", &["pipewiresink"])
            || !available("gst-inspect-1.0", &["videotestsrc"])
        {
            eprintln!("skip: live video link needs PipeWire and GStreamer PipeWire/base plugins");
            return;
        }
        let dir = directory();
        let endpoint = dir.path().join("pipewire-0");
        let _env = Environment::set(&[
            ("PIPEWIRE_RUNTIME_DIR", dir.path().as_os_str()),
            ("PIPEWIRE_REMOTE", endpoint.as_os_str()),
        ]);
        let (_daemon, _producer, node) = live_server(dir.path());
        let tail = [
            "video/x-raw,format=BGRx,width=32,height=24",
            "!",
            "fdsink",
            "fd=1",
        ]
        .map(String::from);
        let missing = dir.path().join("deliberately-missing-pw-link");
        let mut capture = super::super::spawn_capture_with(
            node,
            &[],
            &tail,
            Stdio::piped(),
            "gst-launch-1.0",
            missing.to_str().unwrap(),
        )
        .unwrap_or_else(|error| {
            panic!(
                "{error}; daemon: {}; producer: {}",
                std::fs::read_to_string(dir.path().join("daemon.log")).unwrap(),
                std::fs::read_to_string(dir.path().join("producer.log")).unwrap()
            )
        });
        assert!(capture.link.is_some());
        let mut output = capture.child.stdout.take().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let reader = thread::spawn(move || {
            let mut frame = vec![0; 32 * 24 * 4];
            let result = output.read_exact(&mut frame).map(|()| frame);
            let _ = tx.send(result);
            // Drain until termination so the capture cannot stall on its stdout pipe.
            let _ = io::copy(&mut output, &mut io::sink());
        });
        let frame = rx.recv_timeout(TIMEOUT);
        let linked = has_link(&snapshot(), node);
        capture.kill().unwrap();
        capture.wait().unwrap();
        assert!(capture.link.is_none());
        reader.join().unwrap();
        let frame = frame.expect("no video frame received").unwrap();
        assert!(linked, "native link was not registered");
        assert!(
            frame
                .as_chunks::<4>()
                .0
                .iter()
                .all(|pixel| pixel[..3] == [0, 0, 255]),
            "expected a solid red BGRx frame"
        );
        let cleanup_deadline = Instant::now() + TIMEOUT;
        while has_link(&snapshot(), node) {
            assert!(
                Instant::now() < cleanup_deadline,
                "link lingered after capture.wait()"
            );
            thread::sleep(Duration::from_millis(20));
        }
    }
}
