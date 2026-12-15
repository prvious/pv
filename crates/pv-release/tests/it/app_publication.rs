use crate::app_installer::assert_staged_installer;
use crate::{assert_command_success, run_pv_release, sha256, write_file};
use anyhow::{Context, Result};
use camino::{Utf8Path, Utf8PathBuf};
use camino_tempfile::tempdir;
use insta::{assert_debug_snapshot, assert_snapshot};
use resources::app_update::AppUpdateManifest;
use serde_json::json;
use std::process::Output;

const APP_PUBLICATION_BASE_URL: &str = "https://downloads.prvious.test";

#[derive(Debug)]
#[expect(
    dead_code,
    reason = "snapshot-only structure is read through derived Debug"
)]
struct CommandFailure {
    status_code: Option<i32>,
    stdout: String,
    stderr: String,
}

#[test]
fn stage_app_publication_writes_app_layout_and_upload_plan() -> Result<()> {
    let fixture = AppPublicationFixture::valid()?;
    fixture.write_managed_resource_sentinels()?;
    // A duplicate basename elsewhere must never win over the exact object key.
    write_file(
        &fixture
            .source_binaries
            .join("unrelated/pv/0.2.0/pv-darwin-arm64"),
        b"wrong duplicate arm64",
    )?;

    let output = fixture.run(None, &[])?;
    assert_command_success(&output, "stage-app-publication")?;
    let stage = &fixture.stage;
    for platform in ["darwin-arm64", "darwin-amd64"] {
        let file = format!("pv-{platform}.json");
        assert_eq!(
            fs_err::read(stage.join("pv/records/0.2.0/1.0.0").join(&file))?,
            fs_err::read(fixture.candidate_records.join(file))?,
        );
    }
    assert!(
        stage
            .join("pv/manifests/runs/987654321/install.sh")
            .is_file()
    );
    for (managed_resource_key, expected_content) in managed_resource_sentinels() {
        assert_eq!(
            fs_err::read_to_string(stage.join(managed_resource_key))?,
            expected_content
        );
    }

    let plan = fs_err::read_to_string(stage.join("publication-plan.json"))?;
    assert_snapshot!(plan.strip_suffix('\n').unwrap());
    assert_eq!(
        fs_err::read_to_string(stage.join("pv-app-manifest.json"))?,
        app_manifest_json("0.2.0")
    );
    assert_eq!(
        fs_err::read_to_string(stage.join("pv/manifests/runs/987654321/pv-app-manifest.json"))?,
        app_manifest_json("0.2.0")
    );
    assert_staged_installer(stage, APP_PUBLICATION_BASE_URL, "1.0.0")
}

#[test]
fn stage_app_publication_rejects_bad_app_object_keys_before_write() -> Result<()> {
    let mut failures = Vec::new();
    for (case, platform, object_key) in [
        (
            "managed resource object key",
            "darwin-amd64",
            "resources/pv/0.2.0/pv-darwin-amd64",
        ),
        (
            "duplicate object key",
            "darwin-amd64",
            "pv/0.2.0/pv-darwin-arm64",
        ),
        (
            "non-canonical object key",
            "darwin-arm64",
            "pv/0.2.0/not-the-darwin-arm64-binary",
        ),
    ] {
        let fixture = AppPublicationFixture::new()?;
        if platform == "darwin-amd64" {
            fixture.write_valid_inputs()?;
        } else {
            fixture.write_platform("amd64", DEFAULT_HELPER)?;
        }
        let binary = if platform == "darwin-amd64" {
            b"pv amd64"
        } else {
            b"pv arm64"
        };
        fixture.write_app_record(platform, object_key, binary, DEFAULT_HELPER)?;
        failures.push((case, fixture.rejection(None, &[])?));
    }
    assert_debug_snapshot!(failures);

    Ok(())
}

#[test]
fn stage_app_publication_rejects_record_from_different_source_run() -> Result<()> {
    let fixture = AppPublicationFixture::valid()?;
    fixture.rewrite_record_build_run_id("pv-darwin-amd64.json", "123456789")?;

    assert_debug_snapshot!(fixture.rejection(None, &[])?);
    Ok(())
}

#[test]
fn stage_app_publication_rejects_corrupt_source_files_before_write() -> Result<()> {
    let mut failures = Vec::new();

    for corrupted in [
        "pv/0.2.0/pv-darwin-amd64",
        "pv/0.2.0/pv-helper-1.0.0-darwin-amd64",
    ] {
        let fixture = AppPublicationFixture::valid()?;
        write_file(&fixture.source_binaries.join(corrupted), b"corrupt")?;
        failures.push((corrupted, fixture.rejection(None, &[])?));
    }

    assert_debug_snapshot!(failures);

    Ok(())
}

#[test]
fn stage_app_publication_rejects_non_newer_stable_manifest_candidate() -> Result<()> {
    let fixture = AppPublicationFixture::valid()?;
    assert_debug_snapshot!(fixture.rejection(Some(&app_manifest_json("0.3.0")), &[])?);
    Ok(())
}

#[test]
fn stage_app_publication_rejects_candidate_older_than_current_stable_installer() -> Result<()> {
    let fixture = AppPublicationFixture::valid()?;
    let current_installer = fixture.root().join("current-install.sh");
    write_file(
        &current_installer,
        app_installer_script_with_version("0.3.0"),
    )?;

    assert_debug_snapshot!(fixture.rejection(
        None,
        &["--current-app-installer", current_installer.as_str()]
    )?);
    Ok(())
}

#[test]
fn stage_app_publication_rejects_existing_helper_version_with_changed_bytes() -> Result<()> {
    let fixture = AppPublicationFixture::valid()?;
    let current = app_manifest_json("0.1.0").replace(&sha256(b"pv helper"), &"a".repeat(64));
    assert_debug_snapshot!(fixture.rejection(Some(&current), &[])?);
    Ok(())
}

#[test]
fn stage_app_publication_rejects_helper_version_regression() -> Result<()> {
    let fixture = AppPublicationFixture::valid()?;
    let current =
        app_manifest_json("0.1.0").replace("\"version\": \"1.0.0\"", "\"version\": \"1.1.0\"");
    assert_debug_snapshot!(fixture.rejection(Some(&current), &[])?);
    Ok(())
}

#[test]
fn stage_app_publication_allows_same_version_current_stable_for_retry() -> Result<()> {
    let fixture = AppPublicationFixture::valid()?;
    let output = fixture.run(Some(&app_manifest_json("0.2.0")), &[])?;
    assert_command_success(&output, "same-version stable rerun")?;
    assert!(fixture.stage.join("publication-plan.json").exists());

    Ok(())
}

#[test]
fn stage_app_publication_publishes_new_helper_for_current_app() -> Result<()> {
    let fixture = AppPublicationFixture::new()?;
    fixture.write_pair(("1.1.0", 1, b"pv helper 1.1.0"))?;
    let output = fixture.run(Some(&app_manifest_json("0.2.0")), &[])?;
    assert_command_success(&output, "helper-only release")?;
    let manifest = fs_err::read_to_string(fixture.stage.join("pv-app-manifest.json"))?;
    let plan = fs_err::read_to_string(fixture.stage.join("publication-plan.json"))?;
    assert_snapshot!(format!("manifest:\n{manifest}plan:\n{plan}"));
    assert_staged_installer(&fixture.stage, APP_PUBLICATION_BASE_URL, "1.1.0")
}

#[test]
fn stage_app_publication_validates_stable_manifest_continuity() -> Result<()> {
    struct Case<'a> {
        name: &'a str,
        write_inputs: WriteInputs,
        current_manifest: Option<&'a str>,
        extra_args: &'a [&'a str],
        retry_drop: Option<&'a str>,
    }

    let current = app_manifest_json("0.2.0");
    let older_current = app_manifest_json("0.1.0");
    let minimum_pv_changed = current.replace(
        "\"minimum_pv_version\": \"0.1.0\"",
        "\"minimum_pv_version\": \"0.1.1\"",
    );
    let base_url_changed = current.replace(APP_PUBLICATION_BASE_URL, "https://old.prvious.test");
    let arm64_only: WriteInputs = |fixture| fixture.write_platform("arm64", DEFAULT_HELPER);
    let cases = [
        Case {
            name: "drop flag for a platform absent from both manifests",
            write_inputs: arm64_only,
            current_manifest: Some(&older_current),
            extra_args: &[
                "--drop-platform",
                "darwin-amd64",
                "--drop-platform",
                "linux-amd64",
            ],
            retry_drop: None,
        },
        Case {
            name: "drop flag for a platform still published",
            write_inputs: AppPublicationFixture::write_valid_inputs,
            current_manifest: Some(&older_current),
            extra_args: &["--drop-platform", "darwin-arm64"],
            retry_drop: None,
        },
        Case {
            name: "drop flag for the first publication",
            write_inputs: arm64_only,
            current_manifest: None,
            extra_args: &["--drop-platform", "darwin-arm64"],
            retry_drop: None,
        },
        Case {
            name: "platform removed at the same version",
            write_inputs: arm64_only,
            current_manifest: Some(&current),
            extra_args: &[],
            retry_drop: Some("darwin-amd64"),
        },
        Case {
            name: "platform removed at a newer version",
            write_inputs: arm64_only,
            current_manifest: Some(&older_current),
            extra_args: &[],
            retry_drop: Some("darwin-amd64"),
        },
        Case {
            name: "minimum PV version changed",
            write_inputs: AppPublicationFixture::write_valid_inputs,
            current_manifest: Some(&minimum_pv_changed),
            extra_args: &[],
            retry_drop: None,
        },
        Case {
            name: "base URL changed",
            write_inputs: AppPublicationFixture::write_valid_inputs,
            current_manifest: Some(&base_url_changed),
            extra_args: &[],
            retry_drop: None,
        },
        Case {
            name: "app binary changed",
            write_inputs: |fixture| {
                fixture.write_valid_inputs()?;
                fixture.write_app_record(
                    "darwin-arm64",
                    "pv/0.2.0/pv-darwin-arm64",
                    b"changed pv arm64",
                    DEFAULT_HELPER,
                )
            },
            current_manifest: Some(&current),
            extra_args: &[],
            retry_drop: None,
        },
        Case {
            name: "helper protocol changed",
            write_inputs: |fixture| {
                for architecture in ["arm64", "amd64"] {
                    fixture.write_platform(
                        architecture,
                        (
                            "1.1.0",
                            2,
                            format!("pv helper 1.1.0 {architecture}").as_bytes(),
                        ),
                    )?;
                }
                Ok(())
            },
            current_manifest: Some(&current),
            extra_args: &[],
            retry_drop: None,
        },
    ];
    let mut failures = Vec::new();

    for case in cases {
        let fixture = AppPublicationFixture::new()?;
        (case.write_inputs)(&fixture)?;
        let failure = fixture
            .rejection(case.current_manifest, case.extra_args)
            .with_context(|| format!("case {}", case.name))?;
        failures.push((case.name, failure));
        if let Some(platform) = case.retry_drop {
            let mut args = case.extra_args.to_vec();
            args.extend(["--drop-platform", platform]);
            let output = fixture.run(case.current_manifest, &args)?;
            assert_command_success(&output, case.name)?;
            let manifest = AppUpdateManifest::parse(&fs_err::read_to_string(
                fixture.stage.join("pv-app-manifest.json"),
            )?)?;
            let platforms = manifest
                .assets()
                .iter()
                .map(|asset| asset.platform().as_str())
                .collect::<Vec<_>>();
            assert_eq!(platforms, ["darwin-arm64"]);
        }
    }

    assert_debug_snapshot!(failures);

    Ok(())
}

#[test]
fn stage_app_publication_rejects_empty_candidates_when_current_stable_is_provided() -> Result<()> {
    let fixture = AppPublicationFixture::new()?;
    assert_debug_snapshot!(fixture.rejection(Some(&app_manifest_json("0.2.0")), &[])?);
    Ok(())
}

/// Writes one test case's candidate records and binaries.
type WriteInputs = fn(&AppPublicationFixture) -> Result<()>;
type Helper<'a> = (&'a str, u32, &'a [u8]);
const DEFAULT_HELPER: Helper<'static> = ("1.0.0", 1, b"pv helper");

struct AppPublicationFixture {
    tempdir: camino_tempfile::Utf8TempDir,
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
        fixture.write_valid_inputs()?;
        Ok(fixture)
    }

    fn root(&self) -> &Utf8Path {
        self.tempdir.path()
    }

    fn write_valid_inputs(&self) -> Result<()> {
        self.write_pair(DEFAULT_HELPER)
    }

    fn write_pair(&self, helper: Helper<'_>) -> Result<()> {
        for architecture in ["arm64", "amd64"] {
            self.write_platform(architecture, helper)?;
        }
        Ok(())
    }

    fn write_platform(&self, architecture: &str, helper: Helper<'_>) -> Result<()> {
        let platform = format!("darwin-{architecture}");
        self.write_app_record(
            &platform,
            &format!("pv/0.2.0/pv-{platform}"),
            format!("pv {architecture}").as_bytes(),
            helper,
        )
    }

    fn write_app_record(
        &self,
        platform: &str,
        object_key: &str,
        binary: &[u8],
        (helper_version, helper_protocol_version, helper_binary): Helper<'_>,
    ) -> Result<()> {
        let binary_path = self.source_binaries.join(object_key);
        write_file(&binary_path, binary)?;
        let binary_sha256 = sha256(binary);
        let size = binary.len();
        let helper_object_key = format!("pv/0.2.0/pv-helper-{helper_version}-{platform}");
        write_file(
            &self.source_binaries.join(&helper_object_key),
            helper_binary,
        )?;
        let record_name = object_key.rsplit('/').next().unwrap();
        let record = json!({
            "schema_version": 2,
            "channel": "stable",
            "version": "0.2.0",
            "minimum_pv_version": "0.1.0",
            "published_at": "2026-06-13T15:00:00Z",
            "platform": platform,
            "object_key": object_key,
            "sha256": binary_sha256,
            "size": size,
            "helper": {
                "version": helper_version,
                "protocol_version": helper_protocol_version,
                "object_key": helper_object_key,
                "sha256": sha256(helper_binary),
                "size": helper_binary.len(),
            },
            "provenance": {
                "source_url": "https://github.com/prvious/pv/actions/runs/987654321",
                "source_sha256": binary_sha256,
                "recipe": ".github/workflows/app-release.yml",
                "pv_commit": "0123456789abcdef0123456789abcdef01234567",
                "build_run_id": "987654321"
            }
        });
        let record_json = serde_json::to_string_pretty(&record)
            .context("failed to serialize app release record fixture")?;
        write_file(
            &self.candidate_records.join(format!("{record_name}.json")),
            format!("{record_json}\n"),
        )
    }

    fn rewrite_record_build_run_id(&self, record_name: &str, build_run_id: &str) -> Result<()> {
        let record_path = self.candidate_records.join(record_name);
        let record = fs_err::read_to_string(&record_path)?;
        write_file(
            &record_path,
            record.replace(
                "\"build_run_id\": \"987654321\"",
                &format!("\"build_run_id\": \"{build_run_id}\""),
            ),
        )
    }

    fn write_managed_resource_sentinels(&self) -> Result<()> {
        for (managed_resource_key, content) in managed_resource_sentinels() {
            write_file(&self.stage.join(managed_resource_key), content)?;
        }

        Ok(())
    }
    fn run(&self, manifest: Option<&str>, extra_args: &[&str]) -> Result<Output> {
        let mut args = vec![
            "stage-app-publication",
            "--source-binaries",
            self.source_binaries.as_str(),
            "--candidate-records",
            self.candidate_records.as_str(),
            "--stage",
            self.stage.as_str(),
            "--source-run-id",
            "987654321",
            "--base-url",
            APP_PUBLICATION_BASE_URL,
        ];
        let current = self.root().join("current-pv-app-manifest.json");
        if let Some(contents) = manifest {
            write_file(&current, contents)?;
            args.extend(["--current-app-manifest", current.as_str()]);
        }
        args.extend_from_slice(extra_args);
        run_pv_release(args)
    }

    fn rejection(&self, manifest: Option<&str>, extra_args: &[&str]) -> Result<CommandFailure> {
        let output = self.run(manifest, extra_args)?;
        assert!(!output.status.success(), "unexpected success: {output:?}");
        assert!(
            !self.stage.exists(),
            "wrote the stage before rejecting inputs"
        );
        Ok(CommandFailure {
            status_code: output.status.code(),
            stdout: normalize_output(&String::from_utf8_lossy(&output.stdout), self.root()),
            stderr: normalize_output(&String::from_utf8_lossy(&output.stderr), self.root()),
        })
    }
}

fn normalize_output(output: &str, root: &Utf8Path) -> String {
    output.replace(root.as_str(), "<tempdir>")
}

fn app_manifest_json(version: &str) -> String {
    format!(
        r#"{{
  "schema_version": 2,
  "channel": "stable",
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
        "version": "1.0.0",
        "protocol_version": 1,
        "url": "{APP_PUBLICATION_BASE_URL}/pv/{version}/pv-helper-1.0.0-darwin-amd64",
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
        "version": "1.0.0",
        "protocol_version": 1,
        "url": "{APP_PUBLICATION_BASE_URL}/pv/{version}/pv-helper-1.0.0-darwin-arm64",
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

fn app_installer_script_with_version(version: &str) -> String {
    format!("#!/usr/bin/env bash\nPV_VERSION='{version}'\n")
}

fn managed_resource_sentinels() -> [(&'static str, &'static str); 4] {
    [
        ("manifest.json", "managed resource manifest\n"),
        (
            "resources/redis/8.2/8.2.1-pv1/darwin-arm64/redis-8.2.1-pv1-darwin-arm64.tar.gz",
            "managed resource archive\n",
        ),
        (
            "records/resources/redis/8.2/8.2.1-pv1/darwin-arm64/redis-8.2.1-pv1-darwin-arm64.json",
            "managed resource record\n",
        ),
        (
            "revocations/resources/redis/8.2/8.2.1-pv1/darwin-arm64/redis-8.2.1-pv1-darwin-arm64.json",
            "managed resource revocation\n",
        ),
    ]
}
