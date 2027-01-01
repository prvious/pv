use crate::app_installer::assert_staged_installer;
use crate::app_release_records::{Helper, app_record};
use crate::{assert_command_success, run_pv_release, sha256, write_file};
use anyhow::Result;
use camino::Utf8PathBuf;
use camino_tempfile::{Utf8TempDir, tempdir};
use insta::{assert_debug_snapshot, assert_snapshot};
use resources::testing::{FixtureArtifact, manifest_document, single_track};
use serde_json::{Value, json};
use std::process::Output;

const APP_PUBLICATION_BASE_URL: &str = "https://downloads.prvious.test";

#[test]
fn stage_app_publication_writes_app_layout_and_upload_plan() -> Result<()> {
    let fixture = AppPublicationFixture::valid()?;
    for (key, content) in managed_resource_sentinels() {
        write_file(&fixture.stage.join(key), content)?;
    }
    // A duplicate basename elsewhere must never win over the exact object key.
    write_file(
        &fixture
            .source_binaries
            .join("unrelated/pv/0.2.0/pv-darwin-arm64"),
        b"wrong duplicate arm64",
    )?;

    let output = fixture.run(None)?;
    assert_command_success(&output, "stage-app-publication")?;
    let stage = &fixture.stage;
    for platform in ["darwin-arm64", "darwin-amd64"] {
        let file = format!("pv-{platform}.json");
        assert_eq!(
            fs_err::read(stage.join("pv/records/0.2.0").join(&file))?,
            fs_err::read(fixture.candidate_records.join(file))?,
        );
    }
    for (managed_resource_key, expected_content) in managed_resource_sentinels() {
        assert_eq!(
            fs_err::read_to_string(stage.join(managed_resource_key))?,
            expected_content
        );
    }

    let plan = fs_err::read_to_string(stage.join("publication-plan.json"))?;
    assert_snapshot!(plan.strip_suffix('\n').unwrap());
    let manifest = app_manifest_json("0.2.0");
    let beta = stage.join(format!(
        "candidates/app/{}.json",
        sha256(manifest.as_bytes())
    ));
    assert_eq!(fs_err::read_to_string(&beta)?, manifest);
    let output = run_pv_release([
        "generate-channel-installer",
        "--beta",
        beta.as_str(),
        "--output",
        stage.join("install").as_str(),
    ])?;
    assert_command_success(&output, "generate-channel-installer")?;
    assert_staged_installer(stage)?;
    let stable = stage.join("stable.json");
    let catalog = stage.join("resources.json");
    let defaults = stage.join("defaults.toml");
    let withdrawals = stage.join("withdrawn.toml");
    write_file(&defaults, "composer = '2'\n")?;
    write_file(&withdrawals, "")?;
    let promote = |targets: &str, input: &str| {
        run_pv_release([
            "promote-candidate",
            "--kind",
            "app",
            "--manifest",
            input,
            "--stable-resources",
            catalog.as_str(),
            "--defaults",
            defaults.as_str(),
            "--withdrawals",
            withdrawals.as_str(),
            "--targets",
            targets,
            "--output",
            stable.as_str(),
        ])
    };
    let targets = "darwin-arm64,darwin-amd64";
    // A fresh stable install needs a published catalog usable by this app.
    assert!(!promote(targets, beta.as_str())?.status.success());
    let write_catalog = |minimum: &str| {
        let mut composer = FixtureArtifact::new("composer", "2.8.0-pv1", "any");
        composer.entry["minimum_pv_version"] = json!(minimum);
        let resources = manifest_document(&[single_track("composer", "2", &[&composer])]);
        write_file(&catalog, resources.to_string())
    };
    write_catalog("0.3.0")?;
    assert!(!promote(targets, beta.as_str())?.status.success());
    write_catalog("0.2.0")?;
    assert!(
        !promote("darwin-arm64,darwin-amd64,linux-arm64", beta.as_str())?
            .status
            .success()
    );
    assert!(!stable.exists());
    assert_command_success(&promote(targets, beta.as_str())?, "promote saved app")?;
    let mut expected: Value = serde_json::from_slice(&fs_err::read(&beta)?)?;
    expected["channel"] = json!("stable");
    assert_eq!(
        serde_json::from_slice::<Value>(&fs_err::read(&stable)?)?,
        expected
    );
    assert!(!promote(targets, stable.as_str())?.status.success());
    Ok(())
}

#[test]
fn stage_app_publication_rejects_record_from_different_source_run() -> Result<()> {
    let fixture = AppPublicationFixture::valid()?;
    let path = fixture.candidate_records.join("pv-darwin-amd64.json");
    let mut record: serde_json::Value = serde_json::from_str(&fs_err::read_to_string(&path)?)?;
    record["provenance"]["build_run_id"] = json!("123456789");
    write_file(&path, record.to_string())?;

    assert_debug_snapshot!(fixture.rejection(None)?);
    Ok(())
}

#[test]
fn stage_app_publication_rejects_corrupt_source_files_before_write() -> Result<()> {
    let mut failures = Vec::new();

    for (corrupted, bytes) in [
        ("pv/0.2.0/pv-darwin-amd64", "pv amd65"),
        ("pv/0.2.0/pv-helper-darwin-amd64", "corrupt"),
    ] {
        let fixture = AppPublicationFixture::valid()?;
        write_file(&fixture.source_binaries.join(corrupted), bytes)?;
        failures.push((corrupted, fixture.rejection(None)?));
    }

    assert_debug_snapshot!(failures);

    Ok(())
}

#[test]
fn stage_app_publication_rejects_manifest_regressions() -> Result<()> {
    let fixture = AppPublicationFixture::valid()?;
    let reused = AppPublicationFixture::new()?;
    reused.write_pair(("0.1.1", 1, b"pv helper"))?;
    let incompatible = AppPublicationFixture::new()?;
    incompatible.write_pair(("0.2.0", 2, b"new helper"))?;
    let current = app_manifest_json("0.2.0");
    let older = app_manifest_json("0.1.1");
    let mut failures = Vec::new();
    for (case, publication, manifest) in [
        ("app downgrade", &fixture, app_manifest_json("0.3.0")),
        ("incompatible helper protocol", &incompatible, older.clone()),
        (
            "minimum PV version lowered",
            &fixture,
            older.replace(
                r#""minimum_pv_version": "0.1.0""#,
                r#""minimum_pv_version": "0.1.1""#,
            ),
        ),
        (
            "helper bytes changed",
            &reused,
            older.replace(&sha256(b"pv helper"), &"a".repeat(64)),
        ),
        (
            "helper size changed",
            &reused,
            older.replace(r#""size": 9"#, r#""size": 10"#),
        ),
        ("helper downgrade", &reused, app_manifest_json("0.1.2")),
        (
            "unpublished helper version",
            &reused,
            app_manifest_json("0.1.0"),
        ),
        (
            "minimum PV version changed",
            &fixture,
            current.replace(
                r#""minimum_pv_version": "0.1.0""#,
                r#""minimum_pv_version": "0.1.1""#,
            ),
        ),
    ] {
        failures.push((case, publication.rejection(Some(&manifest))?));
    }
    failures.push((
        "first release with an older helper",
        reused.rejection(None)?,
    ));
    assert_debug_snapshot!(failures);
    Ok(())
}

#[test]
fn stage_app_publication_allows_same_version_beta_for_retry() -> Result<()> {
    let fixture = AppPublicationFixture::valid()?;
    let output = fixture.run(Some(&app_manifest_json("0.2.0")))?;
    assert_command_success(&output, "same-version beta rerun")?;
    Ok(())
}

#[test]
fn stage_app_publication_can_add_a_target_while_reusing_an_existing_helper() -> Result<()> {
    let mut previous: Value = serde_json::from_str(&app_manifest_json("0.1.0"))?;
    previous["assets"]
        .as_array_mut()
        .unwrap()
        .retain(|asset| asset["platform"] == "darwin-amd64");
    let fixture = AppPublicationFixture::new()?;
    fixture.write_platform("amd64", ("0.1.0", 1, b"pv helper"))?;
    let arm_helper = b"arm helper";
    fixture.write_platform("arm64", ("0.2.0", 1, arm_helper))?;
    let output = fixture.run(Some(&previous.to_string()))?;
    assert_command_success(&output, "add arm64 and reuse amd64")?;
    let plan: Value =
        serde_json::from_slice(&fs_err::read(fixture.stage.join("publication-plan.json"))?)?;
    let manifest = fixture
        .stage
        .join(plan["versioned_manifest"].as_str().unwrap());
    let published: Value = serde_json::from_slice(&fs_err::read(manifest)?)?;
    let mut expected: Value = serde_json::from_str(&app_manifest_json("0.2.0"))?;
    expected["assets"][0]["helper"]["version"] = json!("0.1.0");
    expected["assets"][1]["helper"]["sha256"] = json!(sha256(arm_helper));
    expected["assets"][1]["helper"]["size"] = json!(arm_helper.len());
    assert_eq!(published, expected);
    for (target, bytes) in [("amd64", b"pv helper".as_slice()), ("arm64", arm_helper)] {
        let path = fixture
            .stage
            .join(format!("pv/0.2.0/pv-helper-darwin-{target}"));
        assert_eq!(fs_err::read(path)?, bytes);
    }
    Ok(())
}

#[test]
fn app_release_requires_all_targets_and_a_new_version_for_helper_changes() -> Result<()> {
    let current = app_manifest_json("0.2.0");
    let older = app_manifest_json("0.1.0");
    let single = AppPublicationFixture::new()?;
    single.write_platform("arm64", DEFAULT_HELPER)?;
    let changed = AppPublicationFixture::new()?;
    changed.write_pair(("0.2.0", 1, b"new helper"))?;
    assert_debug_snapshot!((single.rejection(None)?, changed.rejection(Some(&current))?));
    // The build and its expected targets both come from the same checked-in matrix.
    let omitted = single.run_with_targets(Some(&older), &["--targets", "darwin-arm64"])?;
    assert!(!omitted.status.success());
    assert!(!single.stage.join("publication-plan.json").exists());
    let approved = single.run_with_targets(
        Some(&older),
        &[
            "--targets",
            "darwin-arm64",
            "--drop-platform",
            "darwin-amd64",
        ],
    )?;
    assert_command_success(
        &approved,
        "explicitly retire one previously published platform",
    )?;
    let output = changed.run(Some(&older))?;
    assert_command_success(&output, "ship changed helper in the next app release")?;
    Ok(())
}

const DEFAULT_HELPER: Helper<'static> = ("0.2.0", 1, b"pv helper");

pub(super) fn rejected_publication(records: &[Value]) -> Result<String> {
    let fixture = AppPublicationFixture::new()?;
    for (index, record) in records.iter().enumerate() {
        write_file(
            &fixture.candidate_records.join(format!("{index}.json")),
            record.to_string(),
        )?;
    }
    fixture.rejection(None)
}

struct AppPublicationFixture {
    tempdir: Utf8TempDir,
    source_binaries: Utf8PathBuf,
    candidate_records: Utf8PathBuf,
    stage: Utf8PathBuf,
}

impl AppPublicationFixture {
    fn new() -> Result<Self> {
        let tempdir = tempdir()?;
        let source_binaries = tempdir.path().join("source-binaries");
        let candidate_records = tempdir.path().join("candidate-records");
        let stage = tempdir.path().join("stage");

        fs_err::create_dir_all(&source_binaries)?;
        fs_err::create_dir_all(&candidate_records)?;

        Ok(Self {
            tempdir,
            source_binaries,
            candidate_records,
            stage,
        })
    }

    fn valid() -> Result<Self> {
        let fixture = Self::new()?;
        fixture.write_pair(DEFAULT_HELPER)?;
        Ok(fixture)
    }

    fn write_pair(&self, helper: Helper<'_>) -> Result<()> {
        for architecture in ["arm64", "amd64"] {
            self.write_platform(architecture, helper)?;
        }
        Ok(())
    }

    fn write_platform(&self, architecture: &str, helper: Helper<'_>) -> Result<()> {
        let platform = format!("darwin-{architecture}");
        let binary = format!("pv {architecture}");
        let record = app_record("0.2.0", &platform, binary.as_bytes(), helper);
        let key = record["object_key"].as_str().unwrap();
        write_file(&self.source_binaries.join(key), binary)?;
        let helper_key = record["helper"]["object_key"].as_str().unwrap();
        write_file(&self.source_binaries.join(helper_key), helper.2)?;
        write_file(
            &self.candidate_records.join(format!("pv-{platform}.json")),
            record.to_string(),
        )
    }

    fn run(&self, manifest: Option<&str>) -> Result<Output> {
        self.run_with_targets(manifest, &["--targets", "darwin-arm64,darwin-amd64"])
    }

    fn run_with_targets(&self, manifest: Option<&str>, targets: &[&str]) -> Result<Output> {
        let mut args = vec![
            "stage-app-publication",
            "--source-binaries",
            self.source_binaries.as_str(),
            "--candidate-records",
            self.candidate_records.as_str(),
            "--stage",
            self.stage.as_str(),
            "--run-id",
            "987654321",
            "--base-url",
            APP_PUBLICATION_BASE_URL,
        ];
        args.extend_from_slice(targets);
        let current = self.tempdir.path().join("current-pv-app-manifest.json");
        if let Some(contents) = manifest {
            write_file(&current, contents)?;
            args.extend(["--current-app-manifest", current.as_str()]);
        }
        run_pv_release(args)
    }

    fn rejection(&self, manifest: Option<&str>) -> Result<String> {
        let output = self.run(manifest)?;
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        assert!(output.stdout.is_empty(), "{output:?}");
        assert!(
            !self.stage.exists(),
            "wrote the stage before rejecting inputs"
        );
        Ok(String::from_utf8(output.stderr)?.replace(self.tempdir.path().as_str(), "<tempdir>"))
    }
}

pub(super) fn app_manifest_json(version: &str) -> String {
    format!(
        r#"{{
  "schema_version": 2,
  "channel": "beta",
  "version": "{version}",
  "minimum_pv_version": "0.1.0",
  "published_at": "2026-06-13T15:00:00Z",
  "assets": [
    {{
      "platform": "darwin-amd64",
      "url": "{APP_PUBLICATION_BASE_URL}/pv/{version}/pv-darwin-amd64",
      "sha256": "{}",
      "size": 8,
      "helper": {{
        "version": "{version}",
        "protocol_version": 1,
        "url": "{APP_PUBLICATION_BASE_URL}/pv/{version}/pv-helper-darwin-amd64",
        "sha256": "{}",
        "size": 9
      }}
    }},
    {{
      "platform": "darwin-arm64",
      "url": "{APP_PUBLICATION_BASE_URL}/pv/{version}/pv-darwin-arm64",
      "sha256": "{}",
      "size": 8,
      "helper": {{
        "version": "{version}",
        "protocol_version": 1,
        "url": "{APP_PUBLICATION_BASE_URL}/pv/{version}/pv-helper-darwin-arm64",
        "sha256": "{}",
        "size": 9
      }}
    }}
  ]
}}"#,
        sha256(b"pv amd64"),
        sha256(b"pv helper"),
        sha256(b"pv arm64"),
        sha256(b"pv helper"),
    )
}

fn managed_resource_sentinels() -> [(&'static str, &'static str); 3] {
    [
        (
            "channels/beta/resources.json",
            "managed resource manifest\n",
        ),
        (
            "resources/redis/8.2/8.2.1-pv1/darwin-arm64/redis-8.2.1-pv1-darwin-arm64.tar.gz",
            "managed resource archive\n",
        ),
        (
            "records/resources/redis/8.2/8.2.1-pv1/darwin-arm64/redis-8.2.1-pv1-darwin-arm64.json",
            "managed resource record\n",
        ),
    ]
}
