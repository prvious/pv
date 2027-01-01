//! Lets a PHP worker's full OPcache empty itself after Projects left the worker.

use std::collections::BTreeSet;
use std::io;
use std::time::Duration;

use camino::{Utf8Path, Utf8PathBuf};
use platform::clock::{self, Limit};
use serde::Serialize;
use state::{PvPaths, fs};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpStream;

use crate::Result;
use crate::gateway_config::{DOCUMENT_ROOT_HEADER, GATEWAY_HEALTH_HOSTNAME};
use crate::served::ServedFolder;
use crate::supervisor::http_status_is_success;

/// How long a pass waits for a worker to forget departed Projects.
pub const FORGET_PROJECTS_TIMEOUT: Limit =
    Limit::new("forget departed Projects", Duration::from_secs(1));

const FORGET_PROJECTS_FILE: &str = "forget-projects.php";
const FORGET_PROJECTS_SCRIPT: &str = include_str!("forget-projects.php");

/// A Project's folder that a worker no longer serves, and the folders inside it that it still does.
/// Each ends in a slash, so `/code/app` doesn't include `/code/app2`.
#[derive(Debug, Serialize)]
pub(crate) struct DepartedProject {
    folder: String,
    keep: Vec<String>,
}

impl DepartedProject {
    pub(crate) fn new(folder: &Utf8Path, served: &BTreeSet<Utf8PathBuf>) -> Self {
        Self {
            folder: format!("{folder}/"),
            keep: served
                .iter()
                .filter(|served| served.starts_with(folder))
                .map(|served| format!("{served}/"))
                .collect(),
        }
    }
}

/// Runs PV's script in the worker on `port`, with the request the Gateway would send. The worker serves
/// the script only during this call. Another program could call it then, but that only makes PHP compile
/// some files again.
pub(crate) async fn forget_projects(
    paths: &PvPaths,
    port: u16,
    departed: &[DepartedProject],
) -> Result<()> {
    let directory = paths.worker_scripts();
    let script = directory.join(FORGET_PROJECTS_FILE);
    if !fs::sensitive_file_matches(&script, FORGET_PROJECTS_SCRIPT) {
        fs::write_sensitive_file(&script, FORGET_PROJECTS_SCRIPT)?;
    }
    let scripts = ServedFolder {
        port,
        root: directory.clone(),
        project: directory,
    };
    scripts.approve(paths)?;
    let exchange = clock::timeout(
        &FORGET_PROJECTS_TIMEOUT,
        run_script(port, &scripts.root, serde_json::to_string(departed)?),
    )
    .await;
    scripts.withdraw(paths)?;
    exchange.map_err(|_elapsed| io::Error::from(io::ErrorKind::TimedOut))??;
    Ok(())
}

async fn run_script(port: u16, directory: &Utf8Path, body: String) -> io::Result<()> {
    let request = format!(
        "POST /{FORGET_PROJECTS_FILE} HTTP/1.1\r\n\
         Host: {GATEWAY_HEALTH_HOSTNAME}\r\n\
         {DOCUMENT_ROOT_HEADER}: {directory}/\r\n\
         Content-Type: application/json\r\n\
         Content-Length: {}\r\n\
         Connection: close\r\n\r\n\
         {body}",
        body.len()
    );
    let mut stream = TcpStream::connect(("127.0.0.1", port)).await?;
    stream.write_all(request.as_bytes()).await?;
    let mut status = [0_u8; 12];
    stream.read_exact(&mut status).await?;
    if http_status_is_success(&status, status.len()) {
        Ok(())
    } else {
        Err(io::Error::other("the worker did not run PV's script"))
    }
}
