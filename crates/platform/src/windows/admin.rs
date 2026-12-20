//! Winsock AF_UNIX streams for Caddy's private HTTP admin API.
use std::io;
use std::os::windows::io::AsRawSocket;
use std::path::Path;
use std::pin::Pin;
use std::ptr::{from_mut, null, null_mut};
use std::task::{Context, Poll};

use async_io::Async;
use socket2::{Domain, SockAddr, Socket, Type};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio_util::compat::FuturesAsyncReadCompatExt;

use windows_sys::Win32::Networking::WinSock::{
    SIO_AF_UNIX_GETPEERPID, SOCKET_ERROR, WSAGetLastError, WSAIoctl,
};

pub struct UnixStream(Async<Socket>);

impl UnixStream {
    /// Ask Winsock for the process on this connection before sending /stop.
    pub fn peer_pid(&self) -> io::Result<u32> {
        let mut pid = 0u32;
        let mut size = 0;
        // SAFETY: The socket stays open. Synchronous WSAIoctl writes one
        // ULONG and its size into the two local variables during this call.
        let result = unsafe {
            WSAIoctl(
                self.0.get_ref().as_raw_socket() as usize,
                SIO_AF_UNIX_GETPEERPID,
                null(),
                0,
                from_mut(&mut pid).cast(),
                size_of::<u32>() as u32,
                &mut size,
                null_mut(),
                None,
            )
        };
        if result == SOCKET_ERROR {
            // SAFETY: Read the last Winsock error immediately on the calling thread.
            return Err(io::Error::from_raw_os_error(unsafe { WSAGetLastError() }));
        }
        // Winsock can leave the byte count at zero on a successful call.
        // The zero-initialized output must contain an actual process ID.
        if pid == 0 {
            return Err(io::Error::other("missing AF_UNIX peer PID"));
        }
        Ok(pid)
    }

    pub async fn connect(path: &Path) -> io::Result<Self> {
        let address = SockAddr::unix(path)?;
        let socket = Async::new(Socket::new(Domain::UNIX, Type::STREAM, None)?)?;
        match socket.get_ref().connect(&address) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                socket.writable().await?;
                if let Some(error) = socket.get_ref().take_error()? {
                    return Err(error);
                }
            }
            Err(error) => return Err(error),
        }
        Ok(Self(socket))
    }
}

impl AsyncRead for UnixStream {
    fn poll_read(
        self: Pin<&mut Self>,
        context: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut (&self.0).compat()).poll_read(context, buffer)
    }
}

impl AsyncWrite for UnixStream {
    fn poll_write(
        self: Pin<&mut Self>,
        context: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut (&self.0).compat()).poll_write(context, bytes)
    }

    fn poll_flush(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut (&self.0).compat()).poll_flush(context)
    }

    fn poll_shutdown(self: Pin<&mut Self>, _context: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(self.0.get_ref().shutdown(std::net::Shutdown::Write))
    }
}
