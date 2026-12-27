use std::collections::BTreeMap;

use state::{EnvContextValues, PvPaths};

use crate::managed_resources::{
    ManagedResourceRuntimeAdapter, ManagedResourceRuntimeContext, RESOURCE_HOST,
};
use crate::{ProcessSpec, ReadinessCheck, Result};

#[derive(Clone, Debug)]
pub(crate) struct MailpitRuntimeAdapter;

impl MailpitRuntimeAdapter {
    pub(crate) const NAME: &'static str = "mailpit";
}

impl ManagedResourceRuntimeAdapter for MailpitRuntimeAdapter {
    fn resource_name(&self) -> &'static str {
        Self::NAME
    }

    fn port_specs(&self) -> &[(&str, u16)] {
        &[("smtp", 1025), ("dashboard", 8025)]
    }

    fn build_process_spec(
        &self,
        paths: &PvPaths,
        context: &ManagedResourceRuntimeContext,
    ) -> Result<ProcessSpec> {
        let smtp = format!("{RESOURCE_HOST}:{}", context.required_port("smtp")?);
        let listen = format!("{RESOURCE_HOST}:{}", context.required_port("dashboard")?);
        state::fs::ensure_user_dir(&context.data_dir)?;
        context.json_process_spec(
            paths,
            [
                ("smtp", smtp.as_str().into()),
                ("listen", listen.as_str().into()),
            ],
            vec![
                "--smtp".to_string(),
                smtp,
                "--listen".to_string(),
                listen,
                "--database".to_string(),
                context.data_dir.join("mailpit.db").to_string(),
                "--disable-version-check".to_string(),
                // Tag mail with the SMTP username, and keep accepting mail sent without one.
                "--smtp-auth-accept-any".to_string(),
                "--smtp-auth-allow-insecure".to_string(),
                "--tags-username".to_string(),
            ],
        )
    }

    fn readiness(&self, context: &ManagedResourceRuntimeContext) -> Result<ReadinessCheck> {
        Ok(ReadinessCheck::Http {
            host: RESOURCE_HOST.to_string(),
            port: context.required_port("dashboard")?,
            path: "/".to_string(),
        })
    }

    fn resource_env(&self, context: &ManagedResourceRuntimeContext) -> Result<EnvContextValues> {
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
