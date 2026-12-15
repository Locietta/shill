//! Async pipe reading utilities for non-Unix platforms.
//!
//! Uses `spawn_blocking` internally for the I/O operation only,
//! not for the entire subshell execution.

use std::io::{self, Read};

pub(crate) struct AsyncPipeReader {
    inner: Option<std::io::PipeReader>,
}

impl AsyncPipeReader {
    pub(crate) fn new(fd: std::io::PipeReader) -> io::Result<Self> {
        Ok(Self { inner: Some(fd) })
    }

    /// Reads to the end; output that isn't UTF-8 is decoded, not an error
    /// ([`crate::text::decode_output`]).
    pub(crate) async fn read_to_string(&mut self) -> io::Result<String> {
        let Some(reader) = self.inner.take() else {
            return Ok(String::new());
        };

        tokio::task::spawn_blocking(move || {
            let mut bytes = Vec::new();
            { reader }.read_to_end(&mut bytes)?;
            // shill: zero-copy UTF-8 fast path.
            Ok(crate::text::decode_output_owned(bytes))
        })
        .await
        .map_err(io::Error::other)?
    }
}
