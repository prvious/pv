use crate::write_file;
use anyhow::Result;
use camino::Utf8Path;
use camino_tempfile::tempdir;
use insta::assert_snapshot;
use std::process::Command;

#[test]
fn publication_requires_an_exact_public_readback() -> Result<()> {
    let root = Utf8Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let mut outcomes = Vec::new();
    for (case, public) in [
        ("matching", Some("current")),
        ("stale", Some("old")),
        ("http error", None),
    ] {
        let temp = tempdir()?;
        write_file(&temp.path().join("candidate"), "current")?;
        if let Some(contents) = public {
            write_file(&temp.path().join("readback"), contents)?;
        }
        let summary = temp.path().join("summary");
        let output = Command::new("bash")
            .current_dir(&root)
            .args([
                "-euo",
                "pipefail",
                "-c",
                r#"
                source scripts/release/storage.sh
                aws() { return 0; }
                curl() { cat "$RUNNER_TEMP/readback" || return 22; }
                publish_entrypoint "$RUNNER_TEMP/candidate" channels/beta/app.json
            "#,
            ])
            .env("CLOUDFLARE_ACCOUNT_ID", "fixture")
            .env("RUNNER_TEMP", temp.path())
            .env("GITHUB_STEP_SUMMARY", &summary)
            .output()?;
        outcomes.push(format!(
            "{case}: success={}, summary={}",
            output.status.success(),
            summary.exists()
        ));
    }
    assert_snapshot!(outcomes.join("\n"), @"
    matching: success=true, summary=true
    stale: success=false, summary=false
    http error: success=false, summary=false
    ");
    Ok(())
}
