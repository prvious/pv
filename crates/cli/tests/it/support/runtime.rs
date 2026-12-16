use std::time::Duration;

use anyhow::{Context, Result, ensure};
use camino::Utf8PathBuf;
use daemon::{ProcessSpec, block_on, supervisor};
use pv_fake::{EventKind, FakeSettings, Lifeline, Persona};
use state::{PvPaths, fs};

/// A private pipe can stop this runtime even if the test corrupts its ownership records.
pub struct RuntimeFixture {
    metadata_path: Utf8PathBuf,
    lifeline: Lifeline,
    pub pid: u32,
    pub descendant_pid: u32,
}

impl RuntimeFixture {
    pub fn start(paths: &PvPaths, spec: ProcessSpec) -> Result<Self> {
        let lifeline = Lifeline::new()?;
        let fake = lifeline.install(
            &spec.command,
            Persona::LongRunning,
            FakeSettings {
                descendant: true,
                ..Default::default()
            },
        )?;
        let (pid, descendant_pid) = block_on(async {
            let pid = supervisor::start(paths, &spec).await?.pid();
            let descendant_pid = fake
                .wait_for_event(Duration::from_secs(30), |event| match event.kind {
                    EventKind::DescendantSpawned { descendant_pid } => Some(descendant_pid),
                    _ => None,
                })
                .await
                .with_context(|| {
                    format!(
                        "waiting for descendant of {pid}, log at {}: {:?}",
                        spec.log_path,
                        fs::read_to_string(&spec.log_path)
                    )
                })?;
            Ok::<_, anyhow::Error>((pid, descendant_pid))
        })?;
        let owner = supervisor::adopt_recorded(paths, &spec.metadata_path)?
            .context("fixture did not publish ownership")?;
        ensure!(owner.pid() == pid, "fixture ownership changed");
        Ok(Self {
            metadata_path: spec.metadata_path,
            lifeline,
            pid,
            descendant_pid,
        })
    }

    pub fn cleanup(self) -> Result<()> {
        block_on(self.lifeline.close_and_wait(self.pid))
    }

    pub fn records_exist(&self) -> Result<bool> {
        Ok(fs::path_entry_exists(&self.metadata_path)?)
    }
}

pub fn write_foreign_gateway_record(paths: &PvPaths) -> Result<()> {
    let path = paths.monitor_dir("gateway").join("monitor.json");
    let mut record: serde_json::Value = serde_json::from_str(&fs::read_to_string(&path)?)?;
    record["version"] = serde_json::json!(2);
    Ok(fs::write_sensitive_file(
        &path,
        &serde_json::to_string(&record)?,
    )?)
}

pub fn gateway_spec(paths: &PvPaths) -> ProcessSpec {
    ProcessSpec {
        name: "gateway".to_owned(),
        command: paths.resources().join("caddy/2/fixture/bin/caddy"),
        arguments: Vec::new(),
        private_environment: Default::default(),
        config_path: paths.gateway_root_config(),
        config_fingerprint: None,
        log_path: paths.gateway_supervisor_log(),
        metadata_path: paths.gateway_runtime_metadata(),
        resource_name: "caddy".to_owned(),
        track: "2".to_owned(),
    }
}
