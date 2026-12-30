//! Synchronous `OutputSubscriber` for consuming `events.sock` broadcasts.

use std::io::BufReader;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::Duration;

use protocol::paths::{default_socket_dir, events_socket_path};
use protocol::{read_ndjson, OutputEvent};

use crate::ClientError;

/// Blocking stream reader for daemon `OutputEvent` broadcasts on `events.sock`.
pub struct OutputSubscriber {
    reader: BufReader<UnixStream>,
}

impl OutputSubscriber {
    pub fn connect_default() -> Result<Self, ClientError> {
        Self::connect_in_dir(default_socket_dir())
    }

    pub fn connect_in_dir(socket_dir: impl AsRef<Path>) -> Result<Self, ClientError> {
        Self::connect_path(events_socket_path(socket_dir.as_ref()))
    }

    pub fn connect_path(path: impl AsRef<Path>) -> Result<Self, ClientError> {
        let stream = UnixStream::connect(path)?;
        Ok(Self {
            reader: BufReader::new(stream),
        })
    }

    pub fn set_read_timeout(&self, timeout: Option<Duration>) -> Result<(), ClientError> {
        self.reader.get_ref().set_read_timeout(timeout)?;
        Ok(())
    }

    /// Reads the next `OutputEvent`, or returns `Ok(None)` when the daemon closes the stream.
    pub fn next_event(&mut self) -> Result<Option<OutputEvent>, ClientError> {
        Ok(read_ndjson(&mut self.reader)?)
    }
}

impl Iterator for OutputSubscriber {
    type Item = Result<OutputEvent, ClientError>;

    fn next(&mut self) -> Option<Self::Item> {
        match self.next_event() {
            Ok(Some(event)) => Some(Ok(event)),
            Ok(None) => None,
            Err(err) => Some(Err(err)),
        }
    }
}
