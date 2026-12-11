//! The client side of the pipe, for the ctl commands, the TUI and the GUI.

use std::{io, path::Path};

use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

use crate::{
    pipe,
    proto::{Request, Response},
};

pub struct Client {
    stream: BufReader<pipe::Stream>,
}

impl Client {
    /// Connects to the service that owns `dir` (see [`charon::platform::data_dir`]). Fails with `NotFound` or
    /// `ConnectionRefused` when none is running.
    pub async fn connect(dir: &Path) -> io::Result<Client> {
        Ok(Client { stream: BufReader::new(pipe::connect(&pipe::name(dir)).await?) })
    }

    pub async fn request(&mut self, request: &Request) -> io::Result<Response> {
        let mut line = serde_json::to_vec(request).map_err(io::Error::other)?;
        line.push(b'\n');
        self.stream.get_mut().write_all(&line).await?;
        self.next().await
    }

    /// The next line from the service: the response to a request, or after `subscribe` the next event.
    pub async fn next(&mut self) -> io::Result<Response> {
        let mut line = String::new();
        if self.stream.read_line(&mut line).await? == 0 {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "the service closed the connection"));
        }
        serde_json::from_str(&line).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
    }
}
