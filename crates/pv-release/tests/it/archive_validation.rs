use crate::{
    PHP_8_4_RECORD, REDIS_RECORD, digest_and_size, sha256, snapshot_settings, write_archive,
    write_archive_with_directories, write_executable, write_tar,
};
use anyhow::Result;
use camino::{Utf8Path, Utf8PathBuf};
use camino_tempfile::tempdir;
use insta::assert_debug_snapshot;
use pv_release::ReleaseError;
use pv_release::archive::{validate_archive, validate_archive_for_record_file};
use resources::testing::TarEntry;
use serde_json::{Value, json};
use tar::EntryType;

fn write_archive_record(archive: &Utf8Path, mut record: Value) -> Result<Utf8PathBuf> {
    let (sha256, size) = digest_and_size(&fs_err::read(archive)?);
    record["sha256"] = json!(sha256);
    record["size"] = json!(size);
    let path = archive.with_extension("json");
    fs_err::write(&path, serde_json::to_vec(&record)?)?;
    Ok(path)
}

#[test]
fn archive_validation_accepts_single_root_archive_and_computes_digest() -> Result<()> {
    let tempdir = tempdir()?;
    let _settings = snapshot_settings(tempdir.path()).bind_to_scope();
    let archive = tempdir.path().join("redis.tar.gz");
    write_archive(
        &archive,
        &[
            ("redis-7.2.5-pv1/LICENSE", b"license" as &[u8]),
            ("redis-7.2.5-pv1/NOTICE", b"notice" as &[u8]),
            ("redis-7.2.5-pv1/bin/redis-server", b"redis" as &[u8]),
        ],
    )?;

    let record = write_archive_record(&archive, serde_json::from_str(REDIS_RECORD)?)?;
    validate_archive_for_record_file(&archive, &record, None)?;

    let hook = tempdir.path().join("smoke.sh");
    let script = "#!/bin/sh\ntest -f \"$1/bin/redis-server\" || exit 43\n";
    write_executable(&hook, script)?;
    validate_archive_for_record_file(&archive, &record, Some(&hook))?;
    write_executable(&hook, &format!("{script}exit 42\n"))?;
    assert_debug_snapshot!(
        "archive_validation_runs_smoke_hook_against_extracted_archive_root",
        validate_archive_for_record_file(&archive, &record, Some(&hook)).unwrap_err()
    );

    let mut mismatched: Value = serde_json::from_slice(&fs_err::read(&record)?)?;
    let expected = "0".repeat(64);
    mismatched["sha256"] = json!(expected);
    fs_err::write(&record, serde_json::to_vec(&mismatched)?)?;
    assert_eq!(
        validate_archive_for_record_file(&archive, &record, None),
        Err(ReleaseError::ChecksumMismatch {
            path: archive.to_string(),
            expected,
            actual: sha256(&fs_err::read(&archive)?),
        })
    );

    Ok(())
}

#[test]
fn archive_validation_rejects_empty_multi_root_rootless_and_escape_entries() -> Result<()> {
    let tempdir = tempdir()?;
    let _settings = snapshot_settings(tempdir.path()).bind_to_scope();
    let empty = tempdir.path().join("empty.tar.gz");
    write_archive(&empty, &[])?;
    let multi_root = tempdir.path().join("multi-root.tar.gz");
    write_archive(&multi_root, &[("one/LICENSE", b""), ("two/LICENSE", b"")])?;
    let rootless = tempdir.path().join("rootless.tar.gz");
    write_archive(&rootless, &[("LICENSE", b"")])?;
    let mut errors = Vec::new();
    for path in [empty, multi_root, rootless] {
        errors.push(validate_archive(&path, &["LICENSE"], &[]).unwrap_err());
    }
    for (name, entry) in [
        ("escape", "root/../../outside"),
        ("current-dir", "root/./LICENSE"),
        ("absolute", "/root/LICENSE"),
        ("backslash", "root\\LICENSE"),
        ("empty-component", "root//LICENSE"),
    ] {
        let path = tempdir.path().join(format!("{name}.tar.gz"));
        write_tar(&path, [TarEntry::UncheckedPath(entry, 0o644, b"license")])?;
        errors.push(validate_archive(&path, &["LICENSE"], &[]).unwrap_err());
    }
    assert_debug_snapshot!(errors);

    Ok(())
}

#[test]
fn archive_validation_rejects_special_entries_and_missing_license_files() -> Result<()> {
    let tempdir = tempdir()?;
    let _settings = snapshot_settings(tempdir.path()).bind_to_scope();
    let mut errors = Vec::new();
    for (name, entry) in [
        (
            "symlink",
            TarEntry::Link(EntryType::Symlink, "root/link", "target"),
        ),
        (
            "hardlink",
            TarEntry::Link(EntryType::Link, "root/link", "target"),
        ),
        ("fifo", TarEntry::Fifo("root/fifo")),
    ] {
        let path = tempdir.path().join(format!("{name}.tar.gz"));
        write_tar(&path, [entry])?;
        errors.push(validate_archive(&path, &["LICENSE"], &[]).unwrap_err());
    }
    for (name, files, directories) in [
        ("missing-license", &["root/README.md"][..], &[][..]),
        ("missing-notice", &["root/LICENSE"], &[]),
        ("directory-license", &[], &["root/", "root/LICENSE/"]),
    ] {
        let path = tempdir.path().join(format!("{name}.tar.gz"));
        let files = files
            .iter()
            .map(|file| (*file, b"content".as_slice()))
            .collect::<Vec<_>>();
        write_archive_with_directories(&path, &files, directories)?;
        errors.push(validate_archive(&path, &["LICENSE"], &["NOTICE"]).unwrap_err());
    }
    assert_debug_snapshot!(errors);

    Ok(())
}

#[test]
fn archive_validation_rejects_advertised_php_extension_modules_that_are_not_files() -> Result<()> {
    let tempdir = tempdir()?;
    let _settings = snapshot_settings(tempdir.path()).bind_to_scope();
    let module = "php-8.4.20-pv1/lib/php/extensions/redis.so";
    let mut files: Vec<(&str, &[u8])> = vec![
        ("php-8.4.20-pv1/LICENSE", b"license"),
        ("php-8.4.20-pv1/NOTICE", b"notice"),
        ("php-8.4.20-pv1/bin/php", b"php"),
    ];
    let mut php: Value = serde_json::from_str(PHP_8_4_RECORD)?;
    php["php_extensions"] = json!([{
        "name": "redis", "load_kind": "extension", "path": "lib/php/extensions/redis.so",
    }]);
    let check = |name: &str, files: &[(&str, &[u8])], directories: &[&str]| -> Result<_> {
        let path = tempdir.path().join(format!("{name}.tar.gz"));
        write_archive_with_directories(&path, files, directories)?;
        let record = write_archive_record(&path, php.clone())?;
        Ok(validate_archive_for_record_file(&path, &record, None).unwrap_err())
    };
    assert_debug_snapshot!([
        check("missing-module", &files, &[])?,
        check("directory-module", &files, &[&format!("{module}/")])?,
    ]);

    files.push((module, b"redis"));
    let missing_metadata = check("missing-extension-metadata", &files, &[])?;
    files.push((
        "php-8.4.20-pv1/share/pv/php-extensions.json",
        br#"[{"name":"xdebug","load_kind":"zend_extension","path":"lib/php/extensions/xdebug.so"}]"#,
    ));
    assert_debug_snapshot!(
        "archive_validation_rejects_php_extension_records_without_matching_artifact_metadata",
        [
            missing_metadata,
            check("mismatched-extension-metadata", &files, &[])?,
        ]
    );
    Ok(())
}
