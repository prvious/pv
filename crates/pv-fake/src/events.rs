use std::io::Write;
use std::net::SocketAddr;

use anyhow::Result;
use camino::{Utf8Path, Utf8PathBuf};
use rustix::process::{getpgrp, getpid, getppid};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

use crate::Persona;

/// One line of a fake's event log.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Event {
    pub at: String,
    pub pid: i32,
    pub process_group: i32,
    pub parent_pid: Option<i32>,
    #[serde(flatten)]
    pub kind: EventKind,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum EventKind {
    Started {
        persona: Persona,
        argv: Vec<String>,
        lifeline_armed: bool,
        /// The descriptors from 3 up the fake inherited as sockets, like a Gateway's listeners.
        inherited_sockets: Vec<i32>,
    },
    TcpAccepted,
    TcpReady {
        address: SocketAddr,
    },
    Signal {
        signal: String,
    },
    LifelineFired,
    /// A pause began; the fake continues once `until` exists.
    Held {
        until: Utf8PathBuf,
    },
    DescendantSpawned {
        descendant_pid: i32,
    },
    /// Recorded by a descendant once its `descendant_resident_mib` of memory is resident.
    DescendantResident,
    /// Recorded by a descendant once its parent fake closes their pipe, on exit or by dying, just
    /// before the descendant exits too.
    ParentExited,
    Exit {
        code: u8,
    },
}

#[derive(Clone, Debug)]
pub(crate) struct EventLog {
    path: Utf8PathBuf,
}

impl EventLog {
    pub(crate) fn new(path: Utf8PathBuf) -> Self {
        Self { path }
    }

    pub(crate) fn record(&self, kind: EventKind) -> Result<()> {
        let event = Event {
            at: OffsetDateTime::now_utc().format(&Rfc3339)?,
            pid: getpid().as_raw_nonzero().get(),
            process_group: getpgrp().as_raw_nonzero().get(),
            parent_pid: getppid().map(|pid| pid.as_raw_nonzero().get()),
            kind,
        };
        append_record(&self.path, &event)
    }
}

pub(crate) fn append_record(path: &Utf8Path, record: &impl Serialize) -> Result<()> {
    let mut line = serde_json::to_string(record)?;
    line.push('\n');
    // A single append-mode write keeps each record on one whole line.
    state::fs::open_private_append_file(path)?.write_all(line.as_bytes())?;
    Ok(())
}

/// Ignore a trailing line the fake is still writing.
pub(crate) fn read_records<T: DeserializeOwned>(path: &Utf8Path) -> Result<Vec<T>> {
    state::fs::read_optional_to_string(path)?
        .unwrap_or_default()
        .split_inclusive('\n')
        .filter(|line| line.ends_with('\n'))
        .map(|line| Ok(serde_json::from_str(line)?))
        .collect()
}
