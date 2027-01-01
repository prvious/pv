//! Test controls and records for the Gateway personas, kept next to the runtime config. Tests
//! steer a running fake through `fake-admin-control.json` and inspect what it received through the
//! `fake-admin-*` records.

use std::collections::VecDeque;
use std::io::Write;

use anyhow::{Context, Result, anyhow};
use camino::{Utf8Path, Utf8PathBuf};
use hyper::{Method, StatusCode};
use rustix::fs::{FlockOperation, flock};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::events::{append_record, read_records};
use crate::write_fixture;

const CONTROL_FILE: &str = "fake-admin-control.json";
const CONTROL_LOCK_FILE: &str = "fake-admin-control.lock";
const REQUESTS_FILE: &str = "fake-admin-requests.jsonl";
const CURRENT_CONFIG_FILE: &str = "fake-admin-current.bin";
const VALIDATOR_SPAWNS_FILE: &str = "fake-validator-spawns.log";

/// A load consumes one status. Only an accepted load consumes an apply decision.
#[derive(Debug, Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct Control {
    load_statuses: VecDeque<u16>,
    apply_load: VecDeque<bool>,
    /// Close the HTTP listener on its next connection and keep the process running.
    pub(crate) stop_service: bool,
    /// Return Caddy's internal TLS alert until a forced load retries certificate issuance.
    pub(crate) certificate_pending: bool,
    /// Reply to POST /stop with this status and keep serving.
    pub(crate) stop_status: Option<u16>,
    /// Reply to requests for a PHP file with this status.
    pub(crate) php_status: Option<u16>,
    /// Never reply to requests for a PHP file.
    pub(crate) php_hangs: bool,
}

/// Writes a Gateway fake's test controls next to `config_path`, rejecting keys the fake doesn't
/// know. Keys and values follow `fake-admin-control.json`, e.g. `{"load_statuses": [422]}`.
pub fn write_gateway_control(config_path: &Utf8Path, control: Value) -> Result<()> {
    let control: Control =
        serde_json::from_value(control).context("invalid Gateway fake control")?;
    let records = Records::beside(config_path)?;

    records.with_control_lock(|| records.write_control(&control))
}

#[derive(Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct GatewayRequest {
    pub method: String,
    pub path: String,
    pub status: u16,
    pub body: String,
}

/// Keep the load and its contents together, even across runtime replacements.
pub fn gateway_requests(config_path: &Utf8Path) -> Result<Vec<GatewayRequest>> {
    read_records(&config_path.with_file_name(REQUESTS_FILE))
}

/// The control file and records in one runtime config's directory.
#[derive(Debug)]
pub(crate) struct Records {
    directory: Utf8PathBuf,
}

impl Records {
    pub(crate) fn beside(config_path: &Utf8Path) -> Result<Self> {
        let directory = config_path
            .parent()
            .ok_or_else(|| anyhow!("{config_path} has no parent directory"))?;

        Ok(Self {
            directory: directory.to_owned(),
        })
    }

    pub(crate) fn read_control(&self) -> Result<Control> {
        let path = self.directory.join(CONTROL_FILE);
        let Some(json) = state::fs::read_optional_to_string(&path)? else {
            return Ok(Control::default());
        };
        serde_json::from_str(&json).with_context(|| format!("parsing {path}"))
    }

    /// Consume the response under the same lock the test takes to change it.
    pub(crate) fn take_load(&self, adapted: bool, forced: bool) -> Result<(StatusCode, bool)> {
        self.with_control_lock(|| {
            let mut control = self.read_control()?;
            let next = control.load_statuses.pop_front();
            let status = if adapted {
                StatusCode::from_u16(next.unwrap_or(200))?
            } else {
                StatusCode::BAD_REQUEST
            };
            let apply = if status.is_success() {
                control.apply_load.pop_front()
            } else {
                None
            };
            let issued =
                control.certificate_pending && forced && apply.unwrap_or(status.is_success());
            if issued {
                control.certificate_pending = false;
            }
            if next.is_some() || apply.is_some() || issued {
                self.write_control(&control)?;
            }
            Ok((status, apply.unwrap_or(status.is_success())))
        })
    }

    fn with_control_lock<R>(&self, locked: impl FnOnce() -> Result<R>) -> Result<R> {
        let lock = state::fs::open_private_append_file(&self.directory.join(CONTROL_LOCK_FILE))?;
        flock(&lock, FlockOperation::LockExclusive)?;

        locked()
    }

    fn write_control(&self, control: &Control) -> Result<()> {
        write_fixture(
            &self.directory.join(CONTROL_FILE),
            &serde_json::to_string(control)?,
        )
    }

    pub(crate) fn request(
        &self,
        method: &Method,
        path: &str,
        status: u16,
        body: &str,
    ) -> Result<()> {
        append_record(
            &self.directory.join(REQUESTS_FILE),
            &GatewayRequest {
                method: method.to_string(),
                path: path.to_owned(),
                status,
                body: body.to_owned(),
            },
        )
    }

    /// Records the config the runtime serves: the initial config at startup, then each applied
    /// load.
    pub(crate) fn current(&self, config: &str) -> Result<()> {
        write_fixture(&self.directory.join(CURRENT_CONFIG_FILE), config)
    }
}

/// Appends a validated config's path to `fake-validator-spawns.log` next to it.
pub(crate) fn record_validation(config_path: &Utf8Path) -> Result<()> {
    let records = Records::beside(config_path)?;
    state::fs::open_private_append_file(&records.directory.join(VALIDATOR_SPAWNS_FILE))?
        .write_all(format!("{config_path}\n").as_bytes())?;

    Ok(())
}
