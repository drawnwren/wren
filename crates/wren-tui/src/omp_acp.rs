use std::io::{self, Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};

use serde::Deserialize;

const MAX_CONNECTIONS: usize = 32;
const MAX_EVENTS_PER_POLL: usize = 256;
const MAX_LINE_BYTES: usize = 64 * 1024;
const MAX_READ_BYTES_PER_POLL: usize = 1024 * 1024;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct OmpAcpBridgeEvent {
    #[serde(rename = "type")]
    pub kind: Box<str>,
    #[serde(default = "main_actor")]
    pub actor: Box<str>,
    pub session_id: Option<Box<str>>,
    pub session_file: Option<PathBuf>,
    pub cwd: Option<PathBuf>,
    pub tool_name: Option<Box<str>>,
    pub intent: Option<Box<str>>,
    pub summary: Option<Box<str>>,
    #[serde(default)]
    pub paths: Vec<PathBuf>,
    #[serde(default)]
    pub is_error: bool,
}

fn main_actor() -> Box<str> {
    "main".into()
}

struct BridgeConnection {
    stream: UnixStream,
    input: Vec<u8>,
}

pub(crate) struct OmpAcpObserver {
    listener: UnixListener,
    connections: Vec<BridgeConnection>,
    extension_path: PathBuf,
    socket_path: PathBuf,
    _directory: tempfile::TempDir,
}

impl OmpAcpObserver {
    pub(crate) fn start() -> io::Result<Self> {
        let directory = tempfile::Builder::new().prefix("wren-omp-acp-").tempdir()?;
        let extension_path = directory.path().join("observer.ts");
        let socket_path = directory.path().join("events.sock");
        let mut extension = std::fs::File::create(&extension_path)?;
        extension.write_all(include_bytes!("omp_acp_bridge.ts"))?;
        extension.flush()?;
        let listener = UnixListener::bind(&socket_path)?;
        listener.set_nonblocking(true)?;
        Ok(Self { listener, connections: Vec::new(), extension_path, socket_path, _directory: directory })
    }

    pub(crate) fn extension_path(&self) -> &Path {
        &self.extension_path
    }

    pub(crate) fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    pub(crate) fn poll(&mut self) -> io::Result<Vec<OmpAcpBridgeEvent>> {
        self.accept_connections()?;
        let mut events = Vec::new();
        let mut read_bytes = 0_usize;
        let mut index = 0_usize;
        while index < self.connections.len() && events.len() < MAX_EVENTS_PER_POLL && read_bytes < MAX_READ_BYTES_PER_POLL {
            let mut closed = false;
            loop {
                let mut buffer = [0_u8; 8192];
                match self.connections[index].stream.read(&mut buffer) {
                    Ok(0) => {
                        closed = true;
                        break;
                    }
                    Ok(read) => {
                        read_bytes = read_bytes.saturating_add(read);
                        self.connections[index].input.extend_from_slice(&buffer[..read]);
                        parse_complete_lines(&mut self.connections[index].input, &mut events);
                        if events.len() >= MAX_EVENTS_PER_POLL || read_bytes >= MAX_READ_BYTES_PER_POLL {
                            break;
                        }
                    }
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                    Err(error) => return Err(error),
                }
            }
            if closed {
                self.connections.swap_remove(index);
            } else {
                index = index.saturating_add(1);
            }
        }
        Ok(events)
    }

    fn accept_connections(&mut self) -> io::Result<()> {
        while self.connections.len() < MAX_CONNECTIONS {
            match self.listener.accept() {
                Ok((stream, _)) => {
                    stream.set_nonblocking(true)?;
                    self.connections.push(BridgeConnection { stream, input: Vec::with_capacity(8192) });
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }
}

fn parse_complete_lines(input: &mut Vec<u8>, events: &mut Vec<OmpAcpBridgeEvent>) {
    let mut consumed = 0_usize;
    while events.len() < MAX_EVENTS_PER_POLL {
        let Some(relative_end) = input[consumed..].iter().position(|byte| *byte == b'\n') else {
            break;
        };
        let end = consumed.saturating_add(relative_end);
        let line = &input[consumed..end];
        if line.len() <= MAX_LINE_BYTES
            && let Ok(event) = serde_json::from_slice(line)
        {
            events.push(event);
        }
        consumed = end.saturating_add(1);
    }
    if consumed != 0 {
        input.drain(..consumed);
    }
    if input.len() > MAX_LINE_BYTES {
        input.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn observer_accepts_root_and_subagent_events_without_unbounded_lines() {
        let mut observer = OmpAcpObserver::start().expect("observer");
        let mut root = UnixStream::connect(observer.socket_path()).expect("root connection");
        let mut subagent = UnixStream::connect(observer.socket_path()).expect("subagent connection");
        root.write_all(b"{\"type\":\"agent_start\",\"actor\":\"main\"}\n").expect("root event");
        subagent.write_all(b"{\"type\":\"tool_start\",\"actor\":\"reviewer\",\"toolName\":\"edit\",\"paths\":[\"src/lib.rs\"]}\n").expect("subagent event");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(1);
        let mut events = Vec::new();
        while events.len() < 2 && std::time::Instant::now() < deadline {
            events.extend(observer.poll().expect("poll"));
            std::thread::yield_now();
        }
        assert_eq!(events.len(), 2);
        assert!(events.iter().any(|event| event.actor.as_ref() == "main"));
        assert!(events.iter().any(|event| event.actor.as_ref() == "reviewer" && event.paths == [PathBuf::from("src/lib.rs")]));
    }
}
