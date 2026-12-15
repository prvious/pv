use std::collections::BTreeMap;

use state::{EnvContextValues, PvPaths};

use crate::managed_resources::{
    ManagedResourceReadiness, ManagedResourceRuntimeAdapter, ManagedResourceRuntimeContext,
    RESOURCE_HOST,
};
use crate::{DaemonError, ProcessSpec, ReadinessCheck};

#[derive(Clone, Debug)]
pub(crate) struct MailpitRuntimeAdapter;

impl MailpitRuntimeAdapter {
    pub(crate) const NAME: &'static str = "mailpit";
}

impl ManagedResourceRuntimeAdapter for MailpitRuntimeAdapter {
    fn resource_name(&self) -> &'static str {
        Self::NAME
    }

    fn artifact_adapter(&self) -> Result<resources::RuntimeArtifactAdapter, DaemonError> {
        resources::mailpit_adapter().map_err(Into::into)
    }

    fn port_specs(&self) -> &[(&str, u16)] {
        &[("smtp", 1025), ("dashboard", 8025)]
    }

    fn build_process_spec(
        &self,
        paths: &PvPaths,
        context: &ManagedResourceRuntimeContext,
    ) -> Result<ProcessSpec, DaemonError> {
        let smtp_port = context.required_port("smtp")?;
        let dashboard_port = context.required_port("dashboard")?;
        let database_path = context.data_dir.join("mailpit.db");
        let config_path = paths.resource_runtime_config(&context.resource_name, &context.track);
        let config = serde_json::json!({
            "resource": context.resource_name,
            "track": context.track,
            "smtp": format!("{RESOURCE_HOST}:{smtp_port}"),
            "listen": format!("{RESOURCE_HOST}:{dashboard_port}"),
            "data_dir": context.data_dir.as_str(),
        });

        state::fs::ensure_user_dir(&context.data_dir)?;
        state::fs::write_sensitive_file(&config_path, &serde_json::to_string_pretty(&config)?)?;

        Ok(context.process_spec(
            paths,
            &self.artifact_adapter()?,
            config_path,
            vec![
                "--smtp".to_string(),
                format!("{RESOURCE_HOST}:{smtp_port}"),
                "--listen".to_string(),
                format!("{RESOURCE_HOST}:{dashboard_port}"),
                "--database".to_string(),
                database_path.to_string(),
                "--disable-version-check".to_string(),
            ],
        ))
    }

    fn readiness(
        &self,
        context: &ManagedResourceRuntimeContext,
    ) -> Result<ManagedResourceReadiness, DaemonError> {
        Ok(ReadinessCheck::Http {
            host: RESOURCE_HOST.to_string(),
            port: context.required_port("dashboard")?,
            path: "/".to_string(),
        }
        .into())
    }

    fn resource_env(
        &self,
        context: &ManagedResourceRuntimeContext,
    ) -> Result<EnvContextValues, DaemonError> {
        let smtp_port = context.required_port("smtp")?;
        let dashboard_port = context.required_port("dashboard")?;

        Ok(BTreeMap::from([
            ("smtp_host".to_string(), RESOURCE_HOST.to_string()),
            ("smtp_port".to_string(), smtp_port.to_string()),
            (
                "dashboard_url".to_string(),
                format!("http://{RESOURCE_HOST}:{dashboard_port}"),
            ),
        ]))
    }
}
