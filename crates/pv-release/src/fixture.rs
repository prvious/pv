use crate::files::{create_dir_all, filesystem_error, write};
use crate::record::{Provenance, ReleaseRecordJson, SourceInput};
use camino::{Utf8Path, Utf8PathBuf};
use flate2::Compression;
use flate2::write::GzEncoder;
use tar::{Builder, Header};

use crate::recipe::{
    BackingRecipe, BackingRecipes, ComposerRecipe, PhpRecipe, PhpRecipeResource, RecipeArtifact,
    RecipeHeader,
};

const PUBLISHED_AT: &str = "2026-01-01T00:00:00Z";

#[derive(Debug, clap::Args)]
pub(crate) struct Fixtures {
    #[arg(long)]
    php: Utf8PathBuf,
    #[arg(long)]
    composer: Utf8PathBuf,
    #[command(flatten)]
    backing: BackingRecipes,
    #[arg(long)]
    archives: Utf8PathBuf,
    #[arg(long)]
    pub(crate) records: Utf8PathBuf,
    #[arg(long)]
    pv_commit: String,
    #[arg(long)]
    build_run_id: String,
}

impl Fixtures {
    pub(crate) fn generate(&self) -> crate::Result<()> {
        let php = PhpRecipe::load(&self.php)?;
        let composer = ComposerRecipe::load(&self.composer)?;
        for track in &php.tracks {
            for &platform in &php.header.platforms {
                let cli = php.artifact(PhpRecipeResource::Php, track, platform);
                let server = php.artifact(PhpRecipeResource::Frankenphp, track, platform);
                let sources = vec![source_input(&server), source_input(&cli)];
                self.write(cli, &["bin/php"], Vec::new())?;
                self.write(server, &["bin/frankenphp"], sources)?;
            }
        }
        self.write(composer.artifact(), &["composer.phar"], Vec::new())?;

        for (kind, path) in self.backing.paths() {
            let recipe = BackingRecipe::load(path, kind)?;
            for track in &recipe.tracks {
                for &platform in &recipe.header.platforms {
                    self.write(
                        recipe.artifact(track, platform),
                        &recipe.payload_paths,
                        Vec::new(),
                    )?;
                }
            }
        }

        Ok(())
    }

    fn write(
        &self,
        artifact: RecipeArtifact<'_>,
        payloads: &[impl AsRef<str>],
        source_inputs: Vec<SourceInput>,
    ) -> crate::Result<()> {
        let header = artifact.header;
        let resource = artifact.resource;
        let track = artifact.track;
        let platform = artifact.platform.as_str();
        let artifact_version = artifact.version();
        let basename = format!("{resource}-{artifact_version}-{platform}");
        let key = format!("resources/{resource}/{track}/{artifact_version}/{platform}/{basename}");
        let object_key = format!("{key}.tar.gz");
        let archive = self.archives.join(&object_key);
        let record_path = self.records.join(format!("{key}.json"));
        write_fixture_archive(&archive, header, payloads, &basename)?;
        let validation = crate::archive::validate_archive(
            &archive,
            &header.license_files,
            &header.notice_files,
        )?;
        let record = ReleaseRecordJson {
            resource: resource.to_string(),
            track: track.to_string(),
            upstream_version: artifact.upstream_version,
            pv_build_revision: header.pv_build_revision.clone(),
            artifact_version,
            platform: platform.to_string(),
            object_key,
            sha256: validation.sha256,
            size: validation.size,
            published_at: PUBLISHED_AT.to_string(),
            minimum_pv_version: header.minimum_pv_version.as_str().to_string(),
            license_files: header.license_files.clone(),
            notice_files: header.notice_files.clone(),
            php_extensions: Vec::new(),
            provenance: Provenance {
                source_url: artifact.source.url.clone(),
                source_sha256: artifact.source.sha256.as_str().to_string(),
                source_inputs,
                recipe: recipe_provenance_path(&header.path),
                pv_commit: self.pv_commit.clone(),
                build_run_id: self.build_run_id.clone(),
            },
        };
        write(&record_path, &record.to_json(&record_path)?)?;
        crate::archive::validate_archive_for_record_file(&archive, &record_path, None)
    }
}

fn source_input(artifact: &RecipeArtifact<'_>) -> SourceInput {
    SourceInput {
        name: artifact.resource.to_string(),
        source_url: artifact.source.url.clone(),
        source_sha256: artifact.source.sha256.as_str().to_string(),
    }
}

fn write_fixture_archive(
    archive: &Utf8Path,
    header: &RecipeHeader,
    payloads: &[impl AsRef<str>],
    archive_root: &str,
) -> crate::Result<()> {
    if let Some(parent) = archive.parent() {
        create_dir_all(parent)?;
    }

    let encoder = GzEncoder::new(create_file(archive)?, Compression::best());
    let mut builder = Builder::new(encoder);
    let mut append = |path: &str, content: &[u8], mode| {
        let mut entry = Header::new_gnu();
        entry.set_size(content.len() as u64);
        entry.set_mode(mode);
        entry.set_uid(0);
        entry.set_gid(0);
        entry.set_mtime(0);
        entry.set_cksum();
        builder
            .append_data(&mut entry, format!("{archive_root}/{path}"), content)
            .map_err(|error| filesystem_error(archive, error))
    };
    for path in &header.license_files {
        append(path, b"fixture license\n", 0o644)?;
    }
    for path in &header.notice_files {
        append(path, b"fixture notice\n", 0o644)?;
    }
    for path in payloads {
        let path = path.as_ref();
        let mode = if path.starts_with("bin/") {
            0o755
        } else {
            0o644
        };
        append(path, b"fixture binary\n", mode)?;
    }
    builder
        .into_inner()
        .and_then(GzEncoder::finish)
        .map(drop)
        .map_err(|error| filesystem_error(archive, error))
}

fn recipe_provenance_path(path: &Utf8Path) -> String {
    let release_root = Utf8Path::new("release/artifacts");
    if let Ok(path) = path.strip_prefix(release_root) {
        return release_root.join(path).to_string();
    }

    let components = path
        .iter()
        .skip_while(|&part| part != "release")
        .collect::<Vec<_>>();
    if components.get(1).copied() == Some("artifacts") {
        components.join("/")
    } else {
        path.to_string()
    }
}

#[expect(
    clippy::disallowed_types,
    reason = "PV release tooling owns direct archive fixture file creation"
)]
fn create_file(path: &Utf8Path) -> crate::Result<std::fs::File> {
    std::fs::File::create(path).map_err(|error| filesystem_error(path, error))
}
