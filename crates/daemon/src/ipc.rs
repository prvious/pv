use std::io;
#[cfg(unix)]
use std::io::ErrorKind;

#[cfg(windows)]
pub(crate) use platform::windows::pipe::Listener as LocalListener;
use state::PvPaths;
#[cfg(windows)]
pub(crate) use tokio::net::windows::named_pipe::{
    NamedPipeClient as LocalStream, NamedPipeServer as LocalPeer,
};
#[cfg(unix)]
pub(crate) use tokio::net::{
    UnixListener as LocalListener, UnixStream as LocalStream, UnixStream as LocalPeer,
};

#[cfg(unix)]
use crate::DaemonError;
use crate::Result;

pub(crate) async fn bind(paths: &PvPaths) -> Result<LocalListener> {
    #[cfg(unix)]
    prepare_endpoint(paths).await?;
    #[cfg(unix)]
    let listener = LocalListener::bind(paths.daemon_socket())?;
    #[cfg(windows)]
    let listener = LocalListener::bind(&paths.daemon_socket())?;
    Ok(listener)
}

pub(crate) async fn accept(listener: &mut LocalListener) -> io::Result<LocalPeer> {
    #[cfg(unix)]
    let (stream, _) = listener.accept().await?;
    #[cfg(windows)]
    let stream = listener.accept().await?;
    Ok(stream)
}

pub(crate) async fn connect(paths: &PvPaths) -> Result<LocalStream> {
    #[cfg(unix)]
    let stream = LocalStream::connect(paths.daemon_socket()).await?;
    #[cfg(windows)]
    let stream = platform::windows::pipe::connect(&paths.daemon_socket()).await?;
    Ok(stream)
}

#[cfg(unix)]
async fn prepare_endpoint(paths: &PvPaths) -> Result<()> {
    match LocalStream::connect(paths.daemon_socket()).await {
        Ok(_stream) => Err(DaemonError::SocketInUse {
            path: paths.daemon_socket().to_string(),
        }),
        Err(error)
            if matches!(
                error.kind(),
                ErrorKind::NotFound | ErrorKind::ConnectionRefused
            ) =>
        {
            remove_endpoint(paths)
        }
        Err(error) => Err(error.into()),
    }
}

#[cfg(unix)]
pub(crate) fn remove_endpoint(paths: &PvPaths) -> Result<()> {
    Ok(state::fs::remove_daemon_socket(paths)?)
}
