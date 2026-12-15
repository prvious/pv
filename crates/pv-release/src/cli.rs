use anyhow::Context;
use camino::Utf8PathBuf;
use clap::{Parser, Subcommand};
use resources::ArtifactPlatform;
use std::io::{self, Write};

use crate::app::WriteAppReleaseRecordRequest;
use crate::app_publication::AppPublicationRequest;
use crate::files::digest_and_size;
use crate::publication::PublicationRequest;
use crate::recipe::BackingRecipeKind;
use crate::record::{PhpExtensionRecord, Provenance, ReleaseRecordJson, SourceInput};

#[derive(Debug, Parser)]
#[command(name = "pv-release")]
#[command(about = "PV internal artifact release tooling")]
struct Args {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    GenerateManifest {
        #[arg(long)]
        records: Utf8PathBuf,
        #[arg(long)]
        revocations: Utf8PathBuf,
        #[arg(long)]
        defaults: Option<Utf8PathBuf>,
        #[arg(long)]
        output: Utf8PathBuf,
        #[arg(long)]
        base_url: String,
    },
    GenerateAppManifest(AppOutput),
    GenerateAppInstaller(AppOutput),
    StagePublication {
        #[command(flatten)]
        request: PublicationRequest,
        #[arg(long = "required-native-platform", default_values = ["darwin-arm64", "darwin-amd64"], hide_default_value = true)]
        required_native_platforms: Vec<String>,
    },
    StageAppPublication(AppPublicationRequest),
    GenerateRecipeFixtures {
        #[arg(long)]
        php: Utf8PathBuf,
        #[arg(long)]
        composer: Utf8PathBuf,
        #[command(flatten)]
        backing: BackingRecipes,
        #[arg(long)]
        archives: Utf8PathBuf,
        #[arg(long)]
        records: Utf8PathBuf,
        #[arg(long)]
        pv_commit: String,
        #[arg(long)]
        build_run_id: String,
    },
    ValidateArchive {
        #[arg(long)]
        archive: Utf8PathBuf,
        #[arg(long)]
        record: Utf8PathBuf,
        #[arg(long)]
        smoke_hook: Option<Utf8PathBuf>,
    },
    WriteReleaseRecord(WriteReleaseRecord),
    WriteAppReleaseRecord(WriteAppReleaseRecordRequest),
    PrintRecipeEnv {
        #[arg(long)]
        php: Option<Utf8PathBuf>,
        #[arg(long)]
        composer: Option<Utf8PathBuf>,
        #[command(flatten)]
        backing: BackingRecipes,
        #[arg(long)]
        resource: String,
        #[arg(long)]
        track: String,
        #[arg(long)]
        platform: String,
    },
}

pub fn run() -> anyhow::Result<()> {
    let args = Args::parse();
    match args.command {
        Command::GenerateManifest {
            records,
            revocations,
            defaults,
            output,
            base_url,
        } => crate::manifest::generate_manifest_file_with_defaults(
            &records,
            &revocations,
            defaults.as_deref(),
            &output,
            &base_url,
        )
        .with_context(|| format!("failed to generate manifest at `{output}`")),
        Command::GenerateAppManifest(args) => {
            crate::app::generate_app_manifest_file(&args.records, &args.output, &args.base_url)
                .map_err(anyhow::Error::from)
        }
        Command::GenerateAppInstaller(args) => {
            crate::app::generate_app_installer_file(&args.records, &args.output, &args.base_url)
                .map_err(anyhow::Error::from)
        }
        Command::StagePublication {
            request,
            required_native_platforms,
        } => {
            let platforms = required_native_platforms
                .into_iter()
                .map(|value| {
                    ArtifactPlatform::new(&value)
                        .with_context(|| format!("invalid required native platform `{value}`"))
                })
                .collect::<anyhow::Result<Vec<_>>>()?;
            crate::publication::prepare_publication(&request, &platforms)
                .context("failed to stage publication")
        }
        Command::StageAppPublication(request) => {
            crate::app_publication::stage_app_publication(&request)
                .context("failed to stage app publication")
        }
        Command::GenerateRecipeFixtures {
            php,
            composer,
            backing,
            archives,
            records,
            pv_commit,
            build_run_id,
        } => crate::fixture::generate_recipe_fixtures_with_backing(
            &php,
            &composer,
            &backing.into_paths().collect::<Vec<_>>(),
            &archives,
            &records,
            &pv_commit,
            &build_run_id,
        )
        .with_context(|| format!("failed to generate recipe fixtures under `{records}`")),
        Command::ValidateArchive {
            archive,
            record,
            smoke_hook,
        } => crate::archive::validate_archive_for_record_file(
            &archive,
            &record,
            smoke_hook.as_deref(),
        )
        .with_context(|| format!("failed to validate archive `{archive}`")),
        Command::WriteReleaseRecord(request) => request.write(),
        Command::WriteAppReleaseRecord(request) => {
            crate::app::write_app_release_record(request).map_err(anyhow::Error::from)
        }
        Command::PrintRecipeEnv {
            php,
            composer,
            backing,
            resource,
            track,
            platform,
        } => {
            let env = print_recipe_env(php, composer, backing, &resource, &track, &platform)?;
            let mut stdout = io::stdout().lock();
            stdout
                .write_all(env.as_bytes())
                .context("failed to write recipe environment to stdout")
        }
    }
}

#[derive(Debug, clap::Args)]
struct AppOutput {
    #[arg(long)]
    records: Utf8PathBuf,
    #[arg(long)]
    output: Utf8PathBuf,
    #[arg(long)]
    base_url: String,
}

#[derive(Debug, clap::Args)]
struct WriteReleaseRecord {
    #[arg(long)]
    record: Utf8PathBuf,
    #[arg(long)]
    archive: Utf8PathBuf,
    #[arg(long)]
    resource: String,
    #[arg(long)]
    track: String,
    #[arg(long)]
    upstream_version: String,
    #[arg(long)]
    pv_build_revision: String,
    #[arg(long)]
    platform: String,
    #[arg(long)]
    object_key: String,
    #[arg(long)]
    source_url: String,
    #[arg(long)]
    source_sha256: String,
    #[arg(long)]
    recipe: String,
    #[arg(long)]
    pv_commit: String,
    #[arg(long)]
    build_run_id: String,
    #[arg(long)]
    minimum_pv_version: String,
    #[arg(long)]
    published_at: String,
    #[arg(
        long = "license-file",
        default_value = "LICENSE",
        hide_default_value = true
    )]
    license_files: Vec<String>,
    #[arg(
        long = "notice-file",
        default_value = "NOTICE",
        hide_default_value = true
    )]
    notice_files: Vec<String>,
    #[arg(long = "php-extension", num_args = 3, value_names = ["NAME", "LOAD_KIND", "PATH"])]
    php_extensions: Vec<String>,
    #[arg(long = "source-input", num_args = 3, value_names = ["NAME", "URL", "SHA256"])]
    source_inputs: Vec<String>,
}

#[derive(Debug, clap::Args)]
struct BackingRecipes {
    #[arg(long)]
    redis: Option<Utf8PathBuf>,
    #[arg(long)]
    mysql: Option<Utf8PathBuf>,
    #[arg(long)]
    postgres: Option<Utf8PathBuf>,
    #[arg(long)]
    mailpit: Option<Utf8PathBuf>,
    #[arg(long)]
    caddy: Option<Utf8PathBuf>,
    #[arg(long)]
    rustfs: Option<Utf8PathBuf>,
}

impl BackingRecipes {
    fn into_paths(self) -> impl Iterator<Item = (BackingRecipeKind, Utf8PathBuf)> {
        [
            (BackingRecipeKind::Redis, self.redis),
            (BackingRecipeKind::Mysql, self.mysql),
            (BackingRecipeKind::Postgres, self.postgres),
            (BackingRecipeKind::Mailpit, self.mailpit),
            (BackingRecipeKind::Caddy, self.caddy),
            (BackingRecipeKind::Rustfs, self.rustfs),
        ]
        .into_iter()
        .filter_map(|(kind, path)| path.map(|path| (kind, path)))
    }
}

impl WriteReleaseRecord {
    fn write(self) -> anyhow::Result<()> {
        let context = format!("failed to write release record `{}`", self.record);
        let (sha256, size) = digest_and_size(&self.archive).with_context(|| context.clone())?;
        let metadata = ReleaseRecordJson {
            resource: self.resource,
            track: self.track,
            artifact_version: format!("{}-{}", self.upstream_version, self.pv_build_revision),
            upstream_version: self.upstream_version,
            pv_build_revision: self.pv_build_revision,
            platform: self.platform,
            object_key: self.object_key,
            sha256,
            size,
            published_at: self.published_at,
            minimum_pv_version: self.minimum_pv_version,
            license_files: self.license_files,
            notice_files: self.notice_files,
            php_extensions: triples(&self.php_extensions)
                .map(|[name, load_kind, path]| PhpExtensionRecord {
                    name,
                    load_kind,
                    path,
                })
                .collect(),
            provenance: Provenance {
                source_url: self.source_url,
                source_sha256: self.source_sha256,
                source_inputs: triples(&self.source_inputs)
                    .map(|[name, source_url, source_sha256]| SourceInput {
                        name,
                        source_url,
                        source_sha256,
                    })
                    .collect(),
                recipe: self.recipe,
                pv_commit: self.pv_commit,
                build_run_id: self.build_run_id,
            },
        };
        metadata.write(&self.record).context(context)
    }
}

fn triples(values: &[String]) -> impl Iterator<Item = [String; 3]> {
    let (chunks, remainder) = values.as_chunks::<3>();
    debug_assert!(
        remainder.is_empty(),
        "clap requires three values per occurrence"
    );
    chunks.iter().cloned()
}

fn print_recipe_env(
    php: Option<Utf8PathBuf>,
    composer: Option<Utf8PathBuf>,
    backing: BackingRecipes,
    resource: &str,
    track: &str,
    platform: &str,
) -> anyhow::Result<String> {
    let mut backing = backing.into_paths();
    let (kind, path, env) = match (php, composer, backing.next(), backing.next()) {
        (Some(path), None, None, _) => {
            let env = crate::recipe::php_recipe_env(&path, resource, track, platform);
            ("PHP recipe", path, env)
        }
        (None, Some(path), None, _) => {
            let env = crate::recipe::composer_recipe_env(&path, resource, track, platform);
            ("Composer recipe", path, env)
        }
        (None, None, Some((kind, path)), None) => {
            let env = crate::recipe::backing_recipe_env(&path, kind, resource, track, platform);
            (kind.recipe_kind(), path, env)
        }
        _ => anyhow::bail!("print-recipe-env requires exactly one recipe metadata path"),
    };
    env.with_context(|| format!("failed to print {kind} environment for `{path}`"))
}
