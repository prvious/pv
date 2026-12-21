use std::io::Write;

use camino::Utf8PathBuf;
use camino_tempfile::tempdir;
use flate2::Compression;
use flate2::write::GzEncoder;
use serde_json::json;

use super::*;

// Two calls to lookup, one calling back into the script. Deliberately put
// wall time second. The released writer can emit fractional negative bytes.
pub(super) const TRACE: &str = "[events]
0 1 0 0
1 1 8 1000
0 1 12 2000
0 0 10 4000
1 0 -2 5000
1 1 -2 6000
1 0 -4.5 7000
0 0 -5 8000
[functions]
/private/secret/index.php
lookup\x1b[2J
";

pub(super) fn fixture(directory: &Utf8Path, trace: &str) -> anyhow::Result<Utf8PathBuf> {
    let key = "spx-full-20261221_121100-192.168.1.72-22-1";
    let path = directory.join(format!("{key}.json"));
    let metadata = json!({
        "key": key, "exec_ts": 100, "host_name": "192.168.1.72", "process_pid": 22,
        "process_tid": 0, "process_pwd": "/private/secret", "cli": 0,
        "cli_command_line": "artisan secret", "http_request_uri": "/orders?secret=1",
        "http_method": "GET", "http_host": "shop.test", "custom_metadata_str": "secret",
        "wall_time_ms": 8, "peak_memory_usage": 1234, "called_function_count": 2,
        "call_count": 4, "recorded_call_count": 4, "enabled_metrics": ["zm", "wt"]
    });
    fs_err::write(&path, metadata.to_string())?;
    let mut gzip = GzEncoder::new(Vec::new(), Compression::fast());
    gzip.write_all(trace.as_bytes())?;
    fs_err::write(path.with_extension("txt.gz"), gzip.finish()?)?;
    Ok(path)
}

#[test]
fn redacted_analysis_counts_recursive_work_once_and_preserves_signed_metrics() -> anyhow::Result<()>
{
    let directory = tempdir()?;
    let path = fixture(directory.path(), TRACE)?;
    let summary = summary(&path)?;
    assert_eq!(summary.path, "/orders");
    assert_eq!(summary.wall_time_us, 8);
    assert_eq!(summary.memory_at_close_bytes, 1234);

    let report = serde_json::to_value(analysis(&path)?)?;
    assert_eq!(report, serde_json::to_value(read(&path)?.analysis)?);
    assert!(report.get("timing_warning").is_none());
    assert!(!report.to_string().contains("secret"));
    assert_eq!(report["metadata"]["host_name"], HIDDEN);
    assert_eq!(
        report["metadata"]["key"],
        "spx-full-20261221_121100-[redacted]-22-1"
    );
    assert_eq!(report["metadata"]["http_host"], "shop.test");
    let unrecorded = report["unrecorded_metrics"].as_array().unwrap();
    let unavailable = report["unavailable_metrics"].as_array().unwrap();
    assert_eq!(unrecorded.len() + unavailable.len(), 20);
    assert!(unrecorded.contains(&json!("ct")));
    assert_eq!(
        unavailable.contains(&json!("ior")),
        !cfg!(target_os = "linux")
    );
    assert_eq!(
        report["functions"],
        json!([
            {"id": 0, "name": "[path]/index.php", "calls": 2, "max_recursion": 1,
             "callers": {"1": 1}, "self_wall_percent": 62.5,
             "costs": [{"metric":"zm","inclusive":-5.0,"self_cost":5.5},
                       {"metric":"wt","inclusive":8000.0,"self_cost":5000.0}]},
            {"id": 1, "name": "lookup�[2J", "calls": 2, "max_recursion": 0,
             "callers": {"0": 2}, "self_wall_percent": 37.5,
             "costs": [{"metric":"zm","inclusive":-12.5,"self_cost":-10.5},
                       {"metric":"wt","inclusive":5000.0,"self_cost":3000.0}]}
        ])
    );
    Ok(())
}

#[test]
fn flags_a_negative_cpu_reading_even_if_cpu_recovers() -> anyhow::Result<()> {
    let directory = tempdir()?;
    let path = fixture(
        directory.path(),
        "[events]\n0 1 0 0 0\n1 1 1 500 -1\n1 0 1 600 0\n0 0 0 8000 1\n[functions]\nmain\nworker\n",
    )?;
    let mut metadata: Metadata = serde_json::from_slice(&fs_err::read(&path)?)?;
    metadata.enabled_metrics.push("ct".to_owned());
    metadata.call_count = 2;
    metadata.recorded_call_count = 2;
    fs_err::write(&path, serde_json::to_vec(&metadata)?)?;
    let report = serde_json::to_value(analysis(&path)?)?;
    assert!(report["timing_warning"].is_string());
    assert_eq!(report["metrics"][2]["minimum"], -1.);
    assert_eq!(report["metrics"][2]["last"], 1.);
    Ok(())
}

#[test]
fn rejects_incomplete_or_inconsistent_full_reports() -> anyhow::Result<()> {
    let directory = tempdir()?;
    for damaged in [
        TRACE.replace("1 0 -2", "0 0 -2"),
        TRACE.replace("1 1 8", "2 1 8"),
        TRACE.replace("12 2000", "12 NaN"),
        TRACE.replace("12 2000", "12 200"),
        TRACE.replace("12 2000", "12"),
        TRACE.replace("12 2000", "12 2000 7"),
        TRACE.replace("/private/secret/index.php\n", ""),
        TRACE.replace("[functions]", "[events]"),
    ] {
        assert!(analysis(&fixture(directory.path(), &damaged)?).is_err());
    }
    let path = fixture(directory.path(), TRACE)?;
    let original: serde_json::Value = serde_json::from_slice(&fs_err::read(&path)?)?;
    for (field, value) in [
        ("key", json!("spx-full-2")),
        ("enabled_metrics", json!(["wt", "wt", "zm"])),
        ("enabled_metrics", json!(["wt", "zm", "unknown"])),
        ("called_function_count", json!(MAX_FUNCTIONS + 1)),
    ] {
        let mut metadata = original.clone();
        metadata[field] = value;
        fs_err::write(&path, metadata.to_string())?;
        assert!(summary(&path).is_err());
    }
    fs_err::write(&path, original.to_string())?;
    let stream = path.with_extension("txt.gz");
    let bytes = fs_err::read(&stream)?;
    fs_err::write(stream, &bytes[..bytes.len() - 1])?;
    assert!(analysis(&path).is_err());
    Ok(())
}
