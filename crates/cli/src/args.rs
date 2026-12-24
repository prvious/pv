use clap::{Parser, Subcommand};
use std::num::NonZeroU32;

use crate::shell::Shell;

#[derive(Debug, Parser)]
#[command(
    name = "pv",
    version,
    about = "Laravel-first local desired-state control plane",
    arg_required_else_help = true,
    disable_help_subcommand = true
)]
pub(crate) struct Cli {
    // Parsed so clap accepts the flag; `Presentation::detect` reads it from the
    // raw arguments because color must be known before parsing succeeds.
    #[arg(long, global = true, help = "Disable colored output")]
    pub(crate) no_color: bool,

    #[command(subcommand)]
    pub(crate) command: Command,
}

#[derive(Debug, Subcommand)]
pub(crate) enum Command {
    #[command(name = "env", about = "Print shell integration code")]
    Env(EnvArgs),

    #[command(name = "completions", about = "Generate shell completions")]
    Completions(CompletionsArgs),

    #[command(name = "setup", about = "Configure PV system integrations")]
    Setup(SetupArgs),

    #[command(name = "uninstall", about = "Uninstall PV safely")]
    Uninstall(UninstallArgs),

    #[command(name = "daemon:enable", about = "Enable the PV login daemon")]
    DaemonEnable,

    #[command(name = "daemon:disable", about = "Disable the PV login daemon")]
    DaemonDisable,

    #[command(name = "daemon:restart", about = "Restart the PV login daemon")]
    DaemonRestart,

    #[command(name = "daemon:run", about = "Run the internal PV daemon", hide = true)]
    DaemonRun,

    #[command(
        name = "monitor:run",
        about = "Run an internal PV runtime monitor",
        hide = true
    )]
    MonitorRun,

    #[command(
        name = "monitor:gate",
        about = "Start a runtime for an internal PV runtime monitor",
        hide = true
    )]
    MonitorGate,

    #[command(
        name = "shim:php",
        about = "Run the internal PV PHP shim",
        hide = true,
        disable_help_flag = true,
        disable_version_flag = true,
        trailing_var_arg = true
    )]
    ShimPhp(ShimArgs),

    #[command(
        name = "shim:composer",
        about = "Run the internal PV Composer shim",
        hide = true,
        disable_help_flag = true,
        disable_version_flag = true,
        trailing_var_arg = true
    )]
    ShimComposer(ShimArgs),

    #[command(name = "dns:status", about = "Show PV .test resolver status")]
    DnsStatus,

    #[command(name = "ca:status", about = "Show PV local CA trust status")]
    CaStatus,

    #[command(
        name = "ca:trust",
        about = "Trust PV local CA in the system trust store"
    )]
    CaTrust {
        /// Replace the local root and .test signing key, even when both are current.
        #[arg(long)]
        rotate: bool,
    },

    #[command(name = "ca:untrust", about = "Remove PV local CA trust")]
    CaUntrust,

    #[command(name = "link", about = "Link a Project")]
    Link(LinkArgs),

    #[command(
        name = "hooks:trust",
        about = "Approve Project hook commands without running them"
    )]
    HooksTrust,

    #[command(name = "init", about = "Initialize Project config")]
    Init(InitArgs),

    #[command(name = "unlink", about = "Unlink a Project")]
    Unlink(UnlinkArgs),

    #[command(name = "open", about = "Open a linked Project")]
    Open(OpenArgs),

    #[command(
        name = "project:env",
        about = "Print generated Project environment values"
    )]
    ProjectEnv(ProjectEnvArgs),

    #[command(name = "status", about = "Show whole-system PV status")]
    Status(StatusArgs),

    #[command(name = "logs", about = "Show PV logs")]
    Logs(LogsArgs),

    #[command(about = "Record PHP requests or profile one command with -- php …")]
    Profile(ProfileArgs),

    #[command(
        name = "profile:stop",
        about = "Stop a web recording in the current Project"
    )]
    ProfileStop(ProfileStopArgs),

    #[command(
        name = "profile:show",
        about = "Browse profiling history or inspect a recording"
    )]
    ProfileShow(ProfileShowArgs),

    #[command(name = "doctor", about = "Run read-only PV diagnostics")]
    Doctor(DoctorArgs),

    #[command(name = "jobs", about = "List recent daemon jobs")]
    Jobs(JobsArgs),

    #[command(
        name = "update",
        about = "Update PV or preview available updates with --check"
    )]
    Update(UpdateArgs),

    #[command(
        name = "internal:update-managed-resources",
        about = "Run the internal Managed Resource update continuation",
        hide = true
    )]
    InternalUpdateManagedResources,

    #[command(name = "list", about = "List linked Projects")]
    List(ListArgs),

    #[command(name = "php:use", about = "Set the PHP track")]
    PhpUse(PhpUseArgs),

    #[command(flatten)]
    Php(Php),

    #[command(name = "composer:install", about = "Install Composer track 2")]
    ComposerInstall,

    #[command(name = "composer:update", about = "Update Composer track 2")]
    ComposerUpdate,

    #[command(name = "composer:uninstall", about = "Uninstall Composer")]
    ComposerUninstall(ComposerUninstallArgs),

    #[command(flatten)]
    Mailpit(Mailpit),
    #[command(name = "mailpit:open", about = "Open the running Mailpit dashboard")]
    MailpitOpen,
    #[command(flatten)]
    Mail(Mail),
    #[command(name = "mail:open", about = "Open the running Mailpit dashboard")]
    MailOpen,
    #[command(flatten)]
    Redis(Redis),
    #[command(flatten)]
    Rustfs(Rustfs),
    #[command(name = "rustfs:open", about = "Open the running RustFS console")]
    RustfsOpen,
    #[command(flatten)]
    S3(S3),
    #[command(name = "s3:open", about = "Open the running RustFS console (S3 alias)")]
    S3Open,
    #[command(flatten)]
    Mysql(Mysql),
    #[command(flatten)]
    Postgres(Postgres),
    #[command(flatten)]
    Pg(Pg),
}

#[derive(Debug, clap::Args)]
pub(crate) struct ProfileArgs {
    #[arg(long, value_name = "N", help = "Stop after N matching PHP requests")]
    pub next: Option<NonZeroU32>,
    #[arg(
        long,
        value_name = "METHOD /path",
        help = "Match the original method and path, ignoring the query"
    )]
    pub route: Option<String>,
    #[arg(long, value_parser = ["default", "all"], default_value = "default", help = "Collect wall time and memory, or every supported metric")]
    pub metrics: String,
    #[arg(long, help = "Return the recording ID as JSON when ready")]
    pub json: bool,
    #[arg(last = true, num_args = 1.., value_name = "php …", conflicts_with_all = ["next", "route", "json"], help = "Profile one PHP command, preserving its output and exit status")]
    pub command: Vec<String>,
}

#[derive(Debug, clap::Args)]
pub(crate) struct ProfileStopArgs {
    #[arg(help = "Recording ID (defaults to the active web recording)")]
    pub id: Option<String>,
    #[arg(long, help = "Print the recording status as JSON")]
    pub json: bool,
}

#[derive(Debug, clap::Args)]
pub(crate) struct ProfileShowArgs {
    #[arg(help = "Recording ID (defaults to the Project history)")]
    pub id: Option<String>,
    #[arg(
        long,
        requires = "id",
        help = "Wait until the recording and its pending requests finish"
    )]
    pub wait: bool,
    #[arg(long, help = "Print history or function analysis as JSON")]
    pub json: bool,
}

#[derive(Debug, clap::Args)]
pub(crate) struct EnvArgs {
    #[arg(long, value_enum, help = "Shell syntax to generate")]
    pub(crate) shell: Option<Shell>,
}

#[derive(Debug, clap::Args)]
pub(crate) struct CompletionsArgs {
    #[arg(value_enum, help = "Shell to generate completions for")]
    pub(crate) shell: Shell,
}

#[derive(Debug, clap::Args)]
pub(crate) struct SetupArgs {
    #[arg(long, help = "Select the stable or beta release channel")]
    pub(crate) channel: Option<state::ReleaseChannel>,

    #[arg(long, help = "Accept PV-owned setup confirmations")]
    pub(crate) yes: bool,

    #[arg(long, help = "Disable interactive prompts")]
    pub(crate) non_interactive: bool,

    #[arg(long, help = "Skip shell profile integration")]
    pub(crate) no_path: bool,
}

#[derive(Debug, clap::Args)]
pub(crate) struct UninstallArgs {
    #[arg(long, help = "Remove PV-owned state under ~/.pv")]
    pub(crate) prune: bool,

    #[arg(long, help = "Skip prune confirmation")]
    pub(crate) force: bool,
}

#[derive(Debug, clap::Args)]
pub(crate) struct UpdateArgs {
    #[arg(
        long,
        conflicts_with = "check",
        help = "Switch this machine to stable or beta"
    )]
    pub(crate) channel: Option<state::ReleaseChannel>,

    #[arg(long, help = "Check for updates without applying them")]
    pub(crate) check: bool,

    #[arg(long, requires = "check", help = "Print update check output as JSON")]
    pub(crate) json: bool,
}

#[derive(Debug, clap::Args)]
pub(crate) struct ShimArgs {
    #[arg(
        value_name = "args",
        allow_hyphen_values = true,
        trailing_var_arg = true
    )]
    pub(crate) args: Vec<String>,
}

#[derive(Debug, clap::Args)]
pub(crate) struct PhpUseArgs {
    #[arg(value_name = "track", help = "PHP track to use")]
    pub(crate) track: String,

    #[arg(short = 'g', long, help = "Set the global PHP default")]
    pub(crate) global: bool,
}

#[derive(Debug, clap::Args)]
pub(crate) struct ComposerUninstallArgs {
    #[arg(long, help = "Remove PV-owned Composer home/cache")]
    pub(crate) prune: bool,

    #[arg(long, help = "Remove Composer even if in use")]
    pub(crate) force: bool,
}

#[derive(Debug, clap::Args)]
pub(crate) struct RestartTrackArgs {
    #[arg(value_name = "track", help = "Track to restart")]
    pub(crate) track: String,
}

pub(crate) enum ServiceAction {
    Install(Option<String>),
    Update,
    Restart(String),
    Uninstall {
        track: String,
        prune: bool,
        force: bool,
    },
    List(ListArgs),
}

// Keep aliases as first-class commands in help, validation errors and completions.
macro_rules! service_commands {
    ($name:ident, $prefix:literal, $label:literal, $restart:literal $(, $suffix:literal)?) => {
        #[derive(Debug, Subcommand)]
        pub(crate) enum $name {
            #[command(name = concat!($prefix, ":install"), about = concat!("Install a ", $label, " track" $(, $suffix)?))]
            Install {
                #[arg(value_name = "track", help = concat!($label, " track to install"))]
                track: Option<String>,
            },
            #[command(name = concat!($prefix, ":update"), about = concat!("Update installed ", $label, " tracks" $(, $suffix)?))]
            Update,
            #[command(name = concat!($prefix, ":restart"), about = concat!($restart $(, $suffix)?))]
            Restart(RestartTrackArgs),
            #[command(name = concat!($prefix, ":uninstall"), about = concat!("Uninstall a ", $label, " track" $(, $suffix)?))]
            Uninstall {
                #[arg(value_name = "track", help = concat!($label, " track to uninstall"))]
                track: String,
                #[arg(long, help = "Remove PV-owned runtime data for the track")]
                prune: bool,
                #[arg(long, help = "Remove the track even if Projects use it")]
                force: bool,
            },
            #[command(name = concat!($prefix, ":list"), about = concat!("List installed ", $label, " tracks" $(, $suffix)?))]
            List(ListArgs),
        }

        impl $name {
            pub(crate) fn blocks_update(&self) -> bool {
                !matches!(self, Self::List(_))
            }
        }

        impl From<$name> for ServiceAction {
            fn from(command: $name) -> Self {
                match command {
                    $name::Install { track } => Self::Install(track),
                    $name::Update => Self::Update,
                    $name::Restart(args) => Self::Restart(args.track),
                    $name::Uninstall { track, prune, force } => Self::Uninstall { track, prune, force },
                    $name::List(args) => Self::List(args),
                }
            }
        }
    };
}

service_commands!(
    Php,
    "php",
    "PHP",
    "Restart the Project-serving workers for a PHP track"
);
service_commands!(
    Mailpit,
    "mailpit",
    "Mailpit",
    "Restart a running Mailpit track"
);
service_commands!(Mail, "mail", "Mailpit", "Restart a running Mailpit track");
service_commands!(Redis, "redis", "Redis", "Restart a running Redis track");
service_commands!(Rustfs, "rustfs", "RustFS", "Restart a running RustFS track");
service_commands!(
    S3,
    "s3",
    "RustFS",
    "Restart a running RustFS track",
    " (S3 alias)"
);
service_commands!(Mysql, "mysql", "MySQL", "Restart a running MySQL track");
service_commands!(
    Postgres,
    "postgres",
    "Postgres",
    "Restart a Postgres track and apply its settings"
);
service_commands!(
    Pg,
    "pg",
    "Postgres",
    "Restart a Postgres track and apply its settings"
);

#[derive(Debug, clap::Args)]
pub(crate) struct LinkArgs {
    #[arg(value_name = "path", help = "Project path to link")]
    pub(crate) path: Option<String>,

    #[arg(long, value_name = "hostname", help = "Primary .test hostname")]
    pub(crate) hostname: Option<String>,

    #[arg(long, help = "Skip Project prepare and setup hooks")]
    pub(crate) skip_hooks: bool,
}

#[derive(Debug, clap::Args)]
pub(crate) struct InitArgs {
    #[arg(value_name = "path", help = "Project path to initialize")]
    pub(crate) path: Option<String>,

    #[arg(
        long,
        conflicts_with = "print",
        help = "Write detected config without prompting"
    )]
    pub(crate) yes: bool,

    #[arg(long, help = "Print generated Project config without writing")]
    pub(crate) print: bool,
}

#[derive(Debug, clap::Args)]
pub(crate) struct UnlinkArgs {
    #[arg(value_name = "project", help = "Project slug or hostname to unlink")]
    pub(crate) hostname: Option<String>,
}

#[derive(Debug, clap::Args)]
pub(crate) struct OpenArgs {
    #[arg(value_name = "project", help = "Project slug or hostname to open")]
    pub(crate) hostname: Option<String>,
}

#[derive(Debug, clap::Args)]
pub(crate) struct ProjectEnvArgs {
    #[arg(long, help = "Print generated Project environment values as JSON")]
    pub(crate) json: bool,

    #[arg(
        value_name = "project",
        help = "Project slug or hostname to render env for"
    )]
    pub(crate) hostname: Option<String>,
}

#[derive(Debug, clap::Args)]
pub(crate) struct StatusArgs {
    #[arg(long, help = "Print whole-system status as JSON")]
    pub(crate) json: bool,
}

#[derive(Debug, clap::Args)]
pub(crate) struct LogsArgs {
    #[arg(
        short = 'n',
        long = "lines",
        default_value_t = 100,
        allow_hyphen_values = true,
        help = "Number of recent lines to show"
    )]
    pub(crate) lines: i64,

    #[arg(
        short = 'f',
        long,
        help = "Stream new log lines after the initial tail"
    )]
    pub(crate) follow: bool,

    #[arg(long, help = "Include every PV-owned log stream")]
    pub(crate) all: bool,

    #[arg(long, help = "Show Gateway logs")]
    pub(crate) gateway: bool,

    #[arg(
        long,
        value_name = "php-track",
        help = "Show logs for a PHP worker track"
    )]
    pub(crate) worker: Option<String>,

    #[arg(long, value_name = "name", help = "Show logs for a Managed Resource")]
    pub(crate) resource: Option<String>,

    #[arg(
        long,
        value_name = "track",
        help = "Managed Resource track for --resource"
    )]
    pub(crate) track: Option<String>,
}

#[derive(Debug, clap::Args)]
pub(crate) struct DoctorArgs {
    #[arg(long, help = "Print diagnostics as JSON")]
    pub(crate) json: bool,
}

#[derive(Debug, clap::Args)]
pub(crate) struct JobsArgs {
    #[arg(long, help = "Print recent daemon jobs as JSON")]
    pub(crate) json: bool,
}

#[derive(Debug, clap::Args)]
pub(crate) struct ListArgs {
    #[arg(long, help = "Print command output as JSON")]
    pub(crate) json: bool,
}
