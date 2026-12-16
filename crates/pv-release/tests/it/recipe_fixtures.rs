use anyhow::{Context, Result};
use camino::Utf8Path;
use camino_tempfile::tempdir;
use pv_release::record::load_release_records;
use resources::ArtifactManifest;

use crate::{assert_command_success, run_pv_release};

#[test]
fn recipe_fixture_generation_validates_archives_records_and_manifest() -> Result<()> {
    let artifacts = Utf8Path::new(env!("CARGO_MANIFEST_DIR")).join("../../release/artifacts");
    let recipes = artifacts.join("recipes");
    let tempdir = tempdir()?;
    let archives = tempdir.path().join("archives");
    let records = tempdir.path().join("records");
    let manifest = tempdir.path().join("manifest.json");

    let fixture_output = run_pv_release([
        "generate-recipe-fixtures",
        "--php",
        recipes.join("php/tracks.toml").as_str(),
        "--composer",
        recipes.join("composer/composer.toml").as_str(),
        "--redis",
        recipes.join("redis/recipe.toml").as_str(),
        "--mysql",
        recipes.join("mysql/recipe.toml").as_str(),
        "--postgres",
        recipes.join("postgres/recipe.toml").as_str(),
        "--mailpit",
        recipes.join("mailpit/recipe.toml").as_str(),
        "--caddy",
        recipes.join("caddy/recipe.toml").as_str(),
        "--rustfs",
        recipes.join("rustfs/recipe.toml").as_str(),
        "--archives",
        archives.as_str(),
        "--records",
        records.as_str(),
        "--pv-commit",
        "0123456789abcdef0123456789abcdef01234567",
        "--build-run-id",
        "local-test",
    ])?;
    assert_command_success(&fixture_output, "generate-recipe-fixtures")?;

    // Every archive unpacks into one folder named after its published file.
    for record in load_release_records(&records)? {
        let archive = archives.join(record.object_key());
        let validation = record.verify_archive(&archive)?;
        let archive_name = archive
            .file_name()
            .and_then(|name| name.strip_suffix(".tar.gz"))
            .context("archive object key must end with .tar.gz")?;
        assert_eq!(validation.root(), archive_name);
    }

    let manifest_output = run_pv_release([
        "generate-manifest",
        "--records",
        records.as_str(),
        "--revocations",
        artifacts.join("revocations").as_str(),
        "--defaults",
        artifacts.join("default-tracks.toml").as_str(),
        "--output",
        manifest.as_str(),
        "--base-url",
        "https://artifacts.example.test",
    ])?;
    assert_command_success(&manifest_output, "generate-manifest")?;
    ArtifactManifest::parse(&fs_err::read_to_string(&manifest)?)?;

    Ok(())
}
