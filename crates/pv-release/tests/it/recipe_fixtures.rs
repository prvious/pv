use anyhow::{Context, Result};
use camino::Utf8Path;
use camino_tempfile::tempdir;
use pv_release::record::load_release_records;
use resources::{ArtifactManifest, ArtifactPlatform};
use serde_json::{Value, json};
use std::collections::BTreeMap;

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
        "--defaults",
        artifacts.join("default-tracks.toml").as_str(),
        "--output",
        manifest.as_str(),
        "--base-url",
        "https://artifacts.example.test",
    ])?;
    assert_command_success(&manifest_output, "generate-manifest")?;
    let json = fs_err::read_to_string(&manifest)?;
    let catalog = ArtifactManifest::parse(&json)?;
    let mut platforms = BTreeMap::<_, Vec<_>>::new();
    for artifact in catalog.artifacts() {
        if artifact.platform() != ArtifactPlatform::Any {
            platforms
                .entry((artifact.resource_name(), artifact.track()))
                .or_default()
                .push(artifact.platform().as_str());
        }
    }
    let matrix: Vec<Value> =
        serde_json::from_slice(&fs_err::read(artifacts.join("../targets.json"))?)?;
    let mut targets: Vec<_> = matrix
        .iter()
        .map(|row| row["platform"].as_str().unwrap())
        .collect();
    targets.sort_unstable();
    for (track, platforms) in platforms {
        assert_eq!(platforms, targets, "{track:?}");
    }
    let targets = targets.join(",");
    let app_version = env!("CARGO_PKG_VERSION");

    let expected: Value = serde_json::from_str(&json)?;
    let mut candidate = expected.clone();
    candidate["channel"] = json!("beta");
    let beta = tempdir.path().join("beta.json");
    let stable = tempdir.path().join("stable.json");
    let promote = |candidate: &Value, app_version: &str| -> Result<_> {
        fs_err::write(&beta, candidate.to_string())?;
        run_pv_release([
            "promote-candidate",
            "--kind",
            "resources",
            "--app-version",
            app_version,
            "--manifest",
            beta.as_str(),
            "--targets",
            &targets,
            "--defaults",
            artifacts.join("default-tracks.toml").as_str(),
            "--withdrawals",
            tempdir.path().join("withdrawn.toml").as_str(),
            "--output",
            stable.as_str(),
        ])
    };
    fs_err::write(tempdir.path().join("withdrawn.toml"), "")?;
    assert_command_success(
        &promote(&candidate, app_version)?,
        "promote saved resources",
    )?;
    assert_eq!(
        serde_json::from_slice::<Value>(&fs_err::read(&stable)?)?,
        expected
    );

    // A build the promotion tool can install may still be too new for stable.
    let mut requires_new_app = candidate.clone();
    let composer = requires_new_app["resources"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|resource| resource["name"] == "composer")
        .unwrap();
    composer["tracks"][0]["artifacts"][0]["minimum_pv_version"] = json!("0.3.1");
    assert!(!promote(&requires_new_app, "0.3.0")?.status.success());

    // A standalone PHP and a server can each be available without a usable pair.
    let php = candidate["resources"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|resource| resource["name"] == "php")
        .unwrap();
    let default = php["default_track"].clone();
    let track = php["tracks"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|track| track["name"] == default)
        .unwrap();
    track["artifacts"][0]["upstream_version"] = json!("8.5.999");
    assert!(!promote(&candidate, app_version)?.status.success());
    assert_eq!(
        serde_json::from_slice::<Value>(&fs_err::read(&stable)?)?,
        expected
    );
    Ok(())
}
