use crate::files::{create_dir_all, filesystem_error, write};
use crate::record::{Provenance, ReleaseRecordJson, SourceInput};
use camino::{Utf8Path, Utf8PathBuf};
use flate2::Compression;
use flate2::write::GzEncoder;
use std::io::Write;
use tar::{Builder, Header};

use crate::recipe::{
    BackingRecipe, BackingRecipeKind, ComposerRecipe, PhpRecipe, PhpRecipeResource, RecipeArtifact,
    RecipeHeader,
};

const PUBLISHED_AT: &str = "2026-01-01T00:00:00Z";

pub fn generate_recipe_fixtures_with_backing(
    php: &Utf8Path,
    composer: &Utf8Path,
    backing_recipes: &[(BackingRecipeKind, Utf8PathBuf)],
    archives: &Utf8Path,
    records: &Utf8Path,
    pv_commit: &str,
    build_run_id: &str,
) -> crate::Result<()> {
    let php = PhpRecipe::load(php)?;
    let composer = ComposerRecipe::load(composer)?;

    let fixtures = Fixtures {
        archives,
        records,
        pv_commit,
        build_run_id,
    };
    for track in &php.tracks {
        for &platform in &php.header.platforms {
            let cli = php.artifact(PhpRecipeResource::Php, track, platform);
            let server = php.artifact(PhpRecipeResource::Frankenphp, track, platform);
            let sources = vec![source_input(&server), source_input(&cli)];
            fixtures.write(cli, &["bin/php"], Vec::new())?;
            fixtures.write(server, &["bin/frankenphp"], sources)?;
        }
    }
    fixtures.write(composer.artifact(), &["composer.phar"], Vec::new())?;

    for (kind, path) in backing_recipes {
        let recipe = BackingRecipe::load(path, *kind)?;
        let payloads = recipe
            .payload_paths
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>();
        for track in &recipe.tracks {
            for &platform in &recipe.header.platforms {
                fixtures.write(recipe.artifact(track, platform)?, &payloads, Vec::new())?;
            }
        }
    }

    Ok(())
}

fn source_input(artifact: &RecipeArtifact<'_>) -> SourceInput {
    SourceInput {
        name: artifact.resource.to_string(),
        source_url: artifact.source_url.to_string(),
        source_sha256: artifact.source_sha256.to_string(),
    }
}

struct Fixtures<'a> {
    archives: &'a Utf8Path,
    records: &'a Utf8Path,
    pv_commit: &'a str,
    build_run_id: &'a str,
}

impl Fixtures<'_> {
    fn write(
        &self,
        artifact: RecipeArtifact<'_>,
        payloads: &[&str],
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
            sha256: validation.sha256().to_string(),
            size: validation.size(),
            published_at: PUBLISHED_AT.to_string(),
            minimum_pv_version: header.minimum_pv_version.as_str().to_string(),
            license_files: header.license_files.clone(),
            notice_files: header.notice_files.clone(),
            php_extensions: Vec::new(),
            provenance: Provenance {
                source_url: artifact.source_url.to_string(),
                source_sha256: artifact.source_sha256.to_string(),
                source_inputs,
                recipe: recipe_provenance_path(&header.path),
                pv_commit: self.pv_commit.to_string(),
                build_run_id: self.build_run_id.to_string(),
            },
        };
        write(&record_path, &record.to_json(&record_path)?)?;
        crate::archive::validate_archive_for_record_file(&archive, &record_path, None)
    }
}

fn write_fixture_archive(
    archive: &Utf8Path,
    header: &RecipeHeader,
    payloads: &[&str],
    archive_root: &str,
) -> crate::Result<()> {
    if let Some(parent) = archive.parent() {
        create_dir_all(parent)?;
    }

    let file = create_file(archive)?;
    let encoder = GzEncoder::new(file, Compression::best());
    let mut builder = Builder::new(encoder);
    for license_file in &header.license_files {
        append_archive_file(
            archive,
            &mut builder,
            &format!("{archive_root}/{license_file}"),
            b"fixture license\n",
            0o644,
        )?;
    }
    for notice_file in &header.notice_files {
        append_archive_file(
            archive,
            &mut builder,
            &format!("{archive_root}/{notice_file}"),
            b"fixture notice\n",
            0o644,
        )?;
    }
    for payload_path in payloads {
        append_archive_file(
            archive,
            &mut builder,
            &format!("{archive_root}/{payload_path}"),
            b"fixture binary\n",
            if payload_path.starts_with("bin/") {
                0o755
            } else {
                0o644
            },
        )?;
    }
    let encoder = builder
        .into_inner()
        .map_err(|error| filesystem_error(archive, error))?;
    encoder
        .finish()
        .map_err(|error| filesystem_error(archive, error))?;

    Ok(())
}

fn append_archive_file<W: Write>(
    archive: &Utf8Path,
    builder: &mut Builder<W>,
    path: &str,
    content: &[u8],
    mode: u32,
) -> crate::Result<()> {
    let mut header = Header::new_gnu();
    header.set_size(content.len() as u64);
    header.set_mode(mode);
    header.set_uid(0);
    header.set_gid(0);
    header.set_mtime(0);
    header.set_cksum();
    builder
        .append_data(&mut header, path, content)
        .map_err(|error| filesystem_error(archive, error))
}

fn recipe_provenance_path(path: &Utf8Path) -> String {
    let release_root = Utf8Path::new("release").join("artifacts");
    if let Ok(path) = path.strip_prefix(&release_root) {
        return release_root.join(path).to_string();
    }

    let mut components = Vec::new();
    let mut found_release_root = false;
    for component in path.components() {
        if found_release_root {
            components.push(component.as_str());
            continue;
        }
        if component.as_str() == "release" {
            components.push(component.as_str());
            found_release_root = true;
        }
    }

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
