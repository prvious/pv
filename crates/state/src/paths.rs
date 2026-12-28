use camino::{Utf8Path, Utf8PathBuf};
use sha2::{Digest, Sha256};

use crate::identity::is_ascii_word;
use crate::{Result, StateError};

// The same directories are created at setup, inspected by doctor and used to
// derive file paths. Keep the on-disk names explicit and in inspection order.
macro_rules! pv_layout {
    ($($directory:ident => $name:literal { $($file:ident => $relative:literal,)* })+) => {
        #[derive(Clone, Debug, Eq, PartialEq)]
        pub struct PvPaths {
            home: Utf8PathBuf,
            root: Utf8PathBuf,
            db: Utf8PathBuf,
            $($directory: Utf8PathBuf,)+
        }

        impl PvPaths {
            pub fn for_home(home: impl AsRef<Utf8Path>) -> Self {
                let home = home.as_ref().to_path_buf();
                let root = home.join(".pv");
                Self {
                    home,
                    db: root.join("pv.db"),
                    $($directory: root.join($name),)+
                    root,
                }
            }

            pub(crate) fn layout_directories(&self) -> impl Iterator<Item = (&'static str, &Utf8Path)> {
                [("root", self.root()), $(($name, self.$directory()),)+].into_iter()
            }

            $(
                pub fn $directory(&self) -> &Utf8Path {
                    &self.$directory
                }

                $(
                    pub fn $file(&self) -> Utf8PathBuf {
                        self.$directory.join($relative)
                    }
                )*
            )+
        }
    };
}

pv_layout! {
    bin => "bin" {
        app_releases_dir => "releases",
        active_pv_binary => "pv",
    }
    run => "run" {
        update_lock => "update.lock",
        jobs_lock => "jobs.lock",
        daemon_socket => "pv.sock",
        daemon_process_record => "daemon-process.json",
        gateway_admin_socket => "gateway-admin.sock",
        daemon_startup_error => "daemon-startup-error.json",
        gateway_runtime_metadata => "gateway.json",
    }
    logs => "logs" {
        daemon_log => "daemon.log",
        gateway_log => "gateway/gateway.log",
        gateway_supervisor_log => "gateway/supervisor.log",
        gateway_access_log => "gateway/access.log",
        gateway_error_log => "gateway/error.log",
    }
    downloads => "downloads" {}
    config => "config" {
        gateway_root_config => "gateway/Caddyfile",
        gateway_projects_config_dir => "gateway/projects",
        worker_scripts => "worker-scripts",
        php_runtime_overlays => "php-runtimes",
    }
    certificates => "certificates" {
        ca_certificate => "ca.pem",
        ca_intermediate_certificate => "intermediate.pem",
        ca_intermediate_key => "intermediate-key.pem",
        pending_ca_trust => "pending-trust",
        pending_ca_reconciliation => "pending-reconciliation",
    }
    composer => "composer" {}
    resources => "resources" {}
}

impl PvPaths {
    pub fn default_home() -> Result<Self> {
        let home = home::home_dir().ok_or(StateError::MissingHome)?;
        let home =
            Utf8PathBuf::from_path_buf(home).map_err(|path| StateError::NonUtf8Home { path })?;

        Ok(Self::for_home(home))
    }

    pub fn home(&self) -> &Utf8Path {
        &self.home
    }

    pub fn root(&self) -> &Utf8Path {
        &self.root
    }

    pub fn db(&self) -> &Utf8Path {
        &self.db
    }

    pub fn app_release_binary(&self, version: &str) -> Utf8PathBuf {
        self.app_releases_dir().join(version).join("pv")
    }

    pub fn app_release_helper(&self, version: &str) -> Utf8PathBuf {
        self.app_releases_dir().join(version).join("pv-helper")
    }

    pub fn helper_lifecycle_lock(&self) -> Utf8PathBuf {
        self.root.with_file_name(".pv-helper-lifecycle.lock")
    }

    pub fn runtime_lifecycle_lock(&self) -> Utf8PathBuf {
        self.root.with_file_name(".pv-runtime-lifecycle.lock")
    }

    pub fn worker_admin_socket(&self, php_runtime: &str) -> Utf8PathBuf {
        self.run()
            .join(format!("worker-admin-{}.sock", short_digest(php_runtime)))
    }

    /// The directories of per-runtime monitors and their reservations.
    pub fn monitors(&self) -> Utf8PathBuf {
        self.run().join("m")
    }

    /// The control socket and recovery record of the monitor that owns `subject`'s runtime. The
    /// short digest keeps the socket path within macOS's Unix socket limit.
    pub fn monitor_dir(&self, subject: &str) -> Utf8PathBuf {
        self.monitors().join(short_digest(subject))
    }

    /// The reservation for `subject`'s monitor. It sits beside the monitor's directory, so removing
    /// that directory for a replacement never unlinks a lock another process still holds.
    pub fn monitor_lock(&self, subject: &str) -> Utf8PathBuf {
        self.monitors()
            .join(format!("{}.lock", short_digest(subject)))
    }

    /// The file every process of `subject`'s Postgres keeps locked while it runs. It is no `.lock`,
    /// which the monitor reservations use.
    pub fn postgres_process_lock(&self, subject: &str) -> Utf8PathBuf {
        self.monitors()
            .join(format!("{}.processes", short_digest(subject)))
    }

    pub fn project_hook_log(&self, project_id: &str) -> Utf8PathBuf {
        self.logs().join(format!("hooks/project-{project_id}.log"))
    }

    pub fn worktree_hook_log(&self, source_project_id: &str, worktree_id: &str) -> Utf8PathBuf {
        self.logs().join(format!(
            "hooks/worktree-{source_project_id}-{worktree_id}.log"
        ))
    }

    /// A daemon hook subject's log. Terminal runs may have no file at this path.
    pub fn hook_log_for_scope(&self, scope: &str) -> Option<Utf8PathBuf> {
        match scope.split(':').collect::<Vec<_>>().as_slice() {
            ["project", project] if is_ascii_word(project) => Some(self.project_hook_log(project)),
            ["worktree", source, worktree] if is_ascii_word(source) && is_ascii_word(worktree) => {
                Some(self.worktree_hook_log(source, worktree))
            }
            _ => None,
        }
    }

    pub fn daemon_registration_stdout_log(&self) -> Utf8PathBuf {
        self.logs().join(if cfg!(target_os = "linux") {
            "systemd.out.log"
        } else {
            "launchd.out.log"
        })
    }

    pub fn daemon_registration_stderr_log(&self) -> Utf8PathBuf {
        self.logs().join(if cfg!(target_os = "linux") {
            "systemd.err.log"
        } else {
            "launchd.err.log"
        })
    }

    /// PV creates it with the first marker. It is not under `config`, where old names that look like
    /// interrupted work are deleted, because the markers' paths contain the names of the user's folders.
    pub fn served(&self) -> Utf8PathBuf {
        self.root.join("served")
    }

    /// Marks the folders that the PHP worker on `port` may serve.
    pub fn worker_served_dir(&self, port: u16) -> Utf8PathBuf {
        self.served().join(port.to_string())
    }

    pub fn worker_config_dir(&self, php_runtime: &str) -> Utf8PathBuf {
        self.config().join(format!("workers/php-{php_runtime}"))
    }

    pub fn worker_root_config(&self, php_runtime: &str) -> Utf8PathBuf {
        self.worker_config_dir(php_runtime).join("Caddyfile")
    }

    pub fn worker_projects_config_dir(&self, php_runtime: &str) -> Utf8PathBuf {
        self.worker_config_dir(php_runtime).join("projects")
    }

    pub fn resource_runtime_config(&self, resource_name: &str, track: &str) -> Utf8PathBuf {
        self.config()
            .join(format!("resources/{resource_name}/{track}.json"))
    }

    pub fn project_tls_dir(&self, project_id: &str) -> Utf8PathBuf {
        self.certificates().join("projects").join(project_id)
    }

    pub fn project_tls_certificate(&self, project_id: &str) -> Utf8PathBuf {
        self.project_tls_dir(project_id).join("tls.crt")
    }

    pub fn project_tls_private_key(&self, project_id: &str) -> Utf8PathBuf {
        self.project_tls_dir(project_id).join("tls.key")
    }

    pub fn worker_log(&self, php_runtime: &str) -> Utf8PathBuf {
        self.logs().join(format!("workers/php-{php_runtime}.log"))
    }

    pub fn resource_log(&self, resource_name: &str, track: &str) -> Utf8PathBuf {
        self.logs()
            .join(format!("resources/{resource_name}/{track}.log"))
    }

    pub fn worker_runtime_metadata(&self, php_runtime: &str) -> Utf8PathBuf {
        self.run().join(format!("workers/php-{php_runtime}.json"))
    }

    pub fn resource_runtime_metadata(&self, resource_name: &str, track: &str) -> Utf8PathBuf {
        self.run()
            .join(format!("resources/{resource_name}/{track}.json"))
    }

    /// Holds a track's releases, data and settings.
    pub fn resource_track_dir(&self, resource_name: &str, track: &str) -> Utf8PathBuf {
        self.resources().join(resource_name).join(track)
    }

    pub fn resource_data_dir(&self, resource_name: &str, track: &str) -> Utf8PathBuf {
        self.resource_track_dir(resource_name, track).join("data")
    }
}

/// The first 12 hex digits of `value`'s SHA-256: short enough for socket paths, and unique across
/// the few runtimes one PV home runs.
fn short_digest(value: &str) -> String {
    let digest = format!("{:x}", Sha256::digest(value.as_bytes()));

    digest[..12].to_owned()
}
