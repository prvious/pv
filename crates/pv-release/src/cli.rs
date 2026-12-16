use anyhow::Context;
use camino::Utf8PathBuf;
use clap::{Parser, Subcommand};
use resources::{PvVersion, ReleaseChannel, TargetPlatform, app_update};
use std::io::{self, Write};

use crate::app::{AppOutput, WriteAppReleaseRecordRequest};
use crate::app_publication::AppPublicationRequest;
use crate::files::digest_and_size;
use crate::fixture::Fixtures;
use crate::manifest::ManifestRequest;
use crate::publication::PublicationRequest;
use crate::recipe::BackingRecipes;
use crate::record::{
    BuildProvenance, PhpExtensionRecord, Provenance, ReleaseRecordJson, SourceInput,
};

#[derive(Debug, Parser)]
#[command(name = "pv-release")]
#[command(about = "PV internal artifact release tooling")]
struct Args {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Clone, clap::ValueEnum)]
enum CandidateKind {
    App,
    Resources,
}

#[derive(Debug, Subcommand)]
enum Command {
    GenerateManifest(ManifestRequest),
    GenerateAppManifest(AppOutput),
    GenerateAppInstaller(AppOutput),
    GenerateChannelInstaller {
        #[arg(long)]
        beta: Utf8PathBuf,
        #[arg(long)]
        stable: Option<Utf8PathBuf>,
        #[arg(long)]
        output: Utf8PathBuf,
    },
    StagePublication(PublicationRequest),
    PromoteCandidate {
        #[arg(long)]
        kind: CandidateKind,
        #[arg(long)]
        manifest: Utf8PathBuf,
        #[arg(long)]
        stable_resources: Option<Utf8PathBuf>,
        #[arg(long, value_parser = app_update::parse_version)]
        app_version: Option<PvVersion>,
        #[arg(long)]
        output: Utf8PathBuf,
        #[arg(long, default_value = "release/artifacts/default-tracks.toml")]
        defaults: Utf8PathBuf,
        #[arg(long, default_value = "release/artifacts/withdrawn.toml")]
        withdrawals: Utf8PathBuf,
        #[arg(long, value_parser = app_update::parse_platform, value_delimiter = ',', required = true)]
        targets: Vec<TargetPlatform>,
    },
    StageAppPublication(AppPublicationRequest),
    GenerateRecipeFixtures(Fixtures),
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
        Command::GenerateManifest(request) => request
            .generate()
            .with_context(|| format!("failed to generate manifest at `{}`", request.output)),
        Command::GenerateAppManifest(output) => output.write_manifest().map_err(Into::into),
        Command::GenerateAppInstaller(output) => output.write_installer().map_err(Into::into),
        Command::GenerateChannelInstaller {
            beta,
            stable,
            output,
        } => crate::app::write_channel_installer(&beta, stable.as_deref(), &output)
            .map_err(Into::into),
        Command::StagePublication(request) => crate::publication::prepare_publication(&request)
            .context("failed to stage resource publication"),
        Command::PromoteCandidate {
            kind,
            manifest,
            stable_resources,
            app_version,
            output,
            defaults,
            withdrawals,
            targets,
        } => {
            let json = crate::files::read_to_string(&manifest)?;
            match kind {
                CandidateKind::App => {
                    let candidate = app_update::AppUpdateManifest::parse_strict_for_channel(
                        &json,
                        ReleaseChannel::Beta,
                    )?;
                    crate::app_publication::validate_app_targets(&candidate, &targets)?;
                    let catalog =
                        stable_resources.context("Promote stable resources before the app")?;
                    crate::publication::validate_resource_candidate(
                        &crate::files::read_to_string(&catalog)?,
                        ReleaseChannel::Stable,
                        candidate.version(),
                        &defaults,
                        &withdrawals,
                        &targets,
                    )
                    .with_context(|| {
                        format!("Stable resources must work with PV {}", candidate.version())
                    })?;
                }
                CandidateKind::Resources => crate::publication::validate_resource_candidate(
                    &json,
                    ReleaseChannel::Beta,
                    &app_version.context("Missing app version for the resource catalog")?,
                    &defaults,
                    &withdrawals,
                    &targets,
                )?,
            }
            // Preserve all tested fields, including provenance and per-build minimums.
            let mut candidate: serde_json::Value = serde_json::from_str(&json)?;
            candidate["channel"] = ReleaseChannel::Stable.as_str().into();
            crate::files::write(&output, &serde_json::to_string_pretty(&candidate)?)?;
            Ok(())
        }
        Command::StageAppPublication(request) => {
            crate::app_publication::stage_app_publication(&request)
                .context("failed to stage app publication")
        }
        Command::GenerateRecipeFixtures(fixtures) => fixtures.generate().with_context(|| {
            format!(
                "failed to generate recipe fixtures under `{}`",
                fixtures.records
            )
        }),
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
            crate::app::write_app_release_record(request).map_err(Into::into)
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
    #[command(flatten)]
    provenance: BuildProvenance,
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
                source_url: self.provenance.source_url,
                source_sha256: self.provenance.source_sha256,
                source_inputs: triples(&self.source_inputs)
                    .map(|[name, source_url, source_sha256]| SourceInput {
                        name,
                        source_url,
                        source_sha256,
                    })
                    .collect(),
                recipe: self.provenance.recipe,
                pv_commit: self.provenance.pv_commit,
                build_run_id: self.provenance.build_run_id,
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
    let mut backing = backing.paths();
    let (kind, path, env) = match (
        php.as_deref(),
        composer.as_deref(),
        backing.next(),
        backing.next(),
    ) {
        (Some(path), None, None, _) => {
            let env = crate::recipe::php_recipe_env(path, resource, track, platform);
            ("PHP recipe", path, env)
        }
        (None, Some(path), None, _) => {
            let env = crate::recipe::composer_recipe_env(path, resource, track, platform);
            ("Composer recipe", path, env)
        }
        (None, None, Some((kind, path)), None) => {
            let env = crate::recipe::backing_recipe_env(path, kind, resource, track, platform);
            (kind.label, path, env)
        }
        _ => anyhow::bail!("print-recipe-env requires exactly one recipe metadata path"),
    };
    env.with_context(|| format!("failed to print {kind} environment for `{path}`"))
}
