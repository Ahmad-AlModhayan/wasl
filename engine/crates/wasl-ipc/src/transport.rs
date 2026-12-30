//! The socket: a Unix domain socket (0600, in a 0700 folder) or a Windows named pipe, carrying one
//! JSON value per line.

use crate::paths::Paths;
use crate::proto::Frame;
use serde::Serialize;
use serde::de::DeserializeOwned;
use std::io;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader, ReadHalf, WriteHalf};
use zeroize::Zeroize;

/// The longest line accepted: a request or a whole history page, never a file.
pub const MAX_LINE: usize = 32 << 20;

/// The longest line accepted before the handshake: a hello or a proof is under 200 bytes. A
/// process that opened the pipe has not proven it knows the token yet, so until then it must not
/// make the daemon buffer up to [`MAX_LINE`] (security review 2026-10).
pub const MAX_HANDSHAKE_LINE: usize = 4 << 10;

pub trait Duplex: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Duplex for T {}

pub type BoxStream = Box<dyn Duplex>;

pub struct LineReader {
    inner: BufReader<ReadHalf<BoxStream>>,
    buf: Vec<u8>,
    limit: usize,
}

/// What can be told of a request the daemon can't read: which answer the client waits for, and
/// the name it asked by.
#[derive(serde::Deserialize)]
pub(crate) struct Unread {
    pub id: u64,
    pub request: UnreadRequest,
    /// The language to answer in, itself perhaps one this daemon doesn't know.
    #[serde(default)]
    pub lang: serde_json::Value,
}

#[derive(serde::Deserialize)]
pub(crate) struct UnreadRequest {
    pub op: String,
}

pub struct LineWriter {
    inner: WriteHalf<BoxStream>,
}

pub fn split(stream: BoxStream) -> (LineReader, LineWriter) {
    let (r, w) = tokio::io::split(stream);
    (
        LineReader {
            inner: BufReader::new(r),
            buf: Vec::new(),
            limit: MAX_LINE,
        },
        LineWriter { inner: w },
    )
}

impl LineReader {
    /// Sets the longest line accepted from now on ([`MAX_LINE`] by default).
    pub fn set_limit(&mut self, limit: usize) {
        self.limit = limit;
    }

    /// The next value, or None at end of stream.
    ///
    /// A line can carry a vault passphrase (unlocking or creating a vault), so the line buffer is
    /// wiped once the value is parsed or refused, and never left behind when it grows (security
    /// review S4-5). The parsed value owns its own copy: [`crate::Passphrase`] wipes that one.
    pub async fn read<T: DeserializeOwned>(&mut self) -> io::Result<Option<T>> {
        let result = self.fill_line().await.and_then(|more| self.parse(more));
        self.buf.zeroize();
        result
    }

    /// [`LineReader::read`] for the daemon: a request it can't read, as a newer client sends one it
    /// doesn't know, still gives the id to answer, and the lines after it are read.
    pub(crate) async fn read_frame(&mut self) -> io::Result<Option<Result<Frame, Unread>>> {
        let result = self.fill_line().await.and_then(|more| {
            self.parse(more)
                .map(|frame| frame.map(Ok))
                .or_else(|e| match self.parse::<Unread>(more) {
                    Ok(Some(unread)) => Ok(Some(Err(unread))),
                    _ => Err(e),
                })
        });
        self.buf.zeroize();
        result
    }

    /// The line in the buffer as a value; None when the stream ended instead (`more` is false).
    fn parse<T: DeserializeOwned>(&self, more: bool) -> io::Result<Option<T>> {
        if !more {
            return Ok(None);
        }
        let line = self.buf.strip_suffix(b"\n").unwrap_or(&self.buf);
        serde_json::from_slice(line)
            .map(Some)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
    }

    /// Reads the next line into the buffer; false at the end of the stream.
    async fn fill_line(&mut self) -> io::Result<bool> {
        self.buf.clear();
        loop {
            let available = self.inner.fill_buf().await?;
            if available.is_empty() {
                return if self.buf.is_empty() {
                    Ok(false)
                } else {
                    Err(io::Error::new(io::ErrorKind::UnexpectedEof, "line cut short"))
                };
            }
            let (take, done) = match available.iter().position(|&b| b == b'\n') {
                Some(i) => (i + 1, true),
                None => (available.len(), false),
            };
            extend_wiping(&mut self.buf, &available[..take]);
            self.inner.consume(take);
            if self.buf.len() > self.limit {
                return Err(io::Error::new(io::ErrorKind::InvalidData, "message too long"));
            }
            if done {
                return Ok(true);
            }
        }
    }
}

impl LineWriter {
    pub async fn write<T: Serialize>(&mut self, value: &T) -> io::Result<()> {
        let mut line =
            serde_json::to_vec(value).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        line.push(b'\n');
        let sent = self.inner.write_all(&line).await;
        // What a client sends can carry a passphrase too (S4-5).
        line.zeroize();
        sent?;
        self.inner.flush().await
    }
}

/// Appends `data`, wiping the old allocation when `buf` has to move to a bigger one (a plain
/// `extend` would free it with its bytes still in it).
fn extend_wiping(buf: &mut Vec<u8>, data: &[u8]) {
    if buf.capacity() - buf.len() < data.len() {
        let mut bigger = Vec::with_capacity((buf.len() + data.len()).max(buf.capacity() * 2));
        bigger.extend_from_slice(buf);
        buf.zeroize();
        *buf = bigger;
    }
    buf.extend_from_slice(data);
}

/// Connects to the daemon of `paths`.
pub async fn connect(paths: &Paths) -> io::Result<BoxStream> {
    #[cfg(unix)]
    {
        let s = tokio::net::UnixStream::connect(paths.socket()).await?;
        Ok(Box::new(s))
    }
    #[cfg(windows)]
    {
        use tokio::net::windows::named_pipe::ClientOptions;
        let name = paths.pipe_name();
        loop {
            match ClientOptions::new().open(&name) {
                Ok(c) => return Ok(Box::new(c)),
                // All instances busy: the daemon makes a new one at once.
                Err(e) if e.raw_os_error() == Some(231) => {
                    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                }
                Err(e) => return Err(e),
            }
        }
    }
}

/// Makes one instance of the daemon's pipe, with the options and name given, under an access rule.
/// `wasld` passes `wasl_vfs_windows::pipe::create`: the calls it needs are `unsafe`, which this
/// crate forbids.
#[cfg(windows)]
pub type MakePipe = fn(
    &tokio::net::windows::named_pipe::ServerOptions,
    &str,
) -> io::Result<tokio::net::windows::named_pipe::NamedPipeServer>;

/// The daemon's end.
pub struct Listener {
    #[cfg(unix)]
    inner: tokio::net::UnixListener,
    #[cfg(windows)]
    name: String,
    #[cfg(windows)]
    make: MakePipe,
    /// The instance waiting for the next client. There always is one, so the name is never free
    /// for another process to take.
    #[cfg(windows)]
    next: tokio::net::windows::named_pipe::NamedPipeServer,
}

#[cfg(windows)]
fn pipe_options() -> tokio::net::windows::named_pipe::ServerOptions {
    let mut o = tokio::net::windows::named_pipe::ServerOptions::new();
    o.reject_remote_clients(true);
    o
}

impl Listener {
    /// Binds the socket. Fails if another daemon of this user already listens. On Windows the
    /// pipe has Windows' default access rule (other users may open it for reading): `wasld` uses
    /// [`Listener::bind_with`].
    pub fn bind(paths: &Paths) -> io::Result<Listener> {
        #[cfg(windows)]
        {
            Self::bind_with(paths, |options, name| options.create(name))
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            paths.ensure()?;
            let path = paths.socket();
            if path.exists() {
                // A live daemon answers; a dead one left its socket behind.
                if std::os::unix::net::UnixStream::connect(&path).is_ok() {
                    return Err(io::Error::new(
                        io::ErrorKind::AddrInUse,
                        "wasld is already running",
                    ));
                }
                std::fs::remove_file(&path)?;
            }
            let inner = tokio::net::UnixListener::bind(&path)?;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
            Ok(Listener { inner })
        }
    }

    /// [`Listener::bind`] with every instance of the pipe made by `make`.
    #[cfg(windows)]
    pub fn bind_with(paths: &Paths, make: MakePipe) -> io::Result<Listener> {
        paths.ensure()?;
        let name = paths.pipe_name();
        // The first instance must be ours: if the name exists, someone else holds it, and their
        // access rule would apply to every instance added to it.
        let first = make(pipe_options().first_pipe_instance(true), &name).map_err(|e| {
            // Access denied, or "all pipe instances are busy" when the holder allows only one.
            if e.kind() == io::ErrorKind::PermissionDenied || e.raw_os_error() == Some(231) {
                io::Error::new(io::ErrorKind::AddrInUse, "wasld is already running")
            } else {
                e
            }
        })?;
        Ok(Listener {
            name,
            make,
            next: first,
        })
    }

    pub async fn accept(&mut self) -> io::Result<BoxStream> {
        #[cfg(unix)]
        {
            let (s, _) = self.inner.accept().await?;
            Ok(Box::new(s))
        }
        #[cfg(windows)]
        {
            // The next instance exists before this one is given away. If it can't be made, this
            // one stays and the caller tries again.
            let next = (self.make)(&pipe_options(), &self.name)?;
            let server = std::mem::replace(&mut self.next, next);
            server.connect().await?;
            Ok(Box::new(server))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::extend_wiping;

    #[test]
    fn growing_the_line_buffer_keeps_its_bytes_in_order() {
        let mut buf = Vec::with_capacity(2);
        for part in [&b"ab"[..], b"cde", b"", b"fghijklmnop"] {
            extend_wiping(&mut buf, part);
        }
        assert_eq!(b"abcdefghijklmnop".to_vec(), buf);
    }
}
