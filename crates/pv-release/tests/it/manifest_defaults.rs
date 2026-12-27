use crate::PHP_8_4_RECORD;
use crate::manifest_generation::generate_manifest;
use camino_tempfile::tempdir;
use insta::assert_debug_snapshot;

#[test]
fn manifest_generator_rejects_default_track_metadata_that_does_not_match_the_records() {
    let reject = |records: &[&str], defaults| {
        generate_manifest(tempdir().unwrap().path(), records, "", defaults).unwrap_err()
    };
    let php_8_3 = PHP_8_4_RECORD
        .replace("8.4.20", "8.3.31")
        .replace("8.4", "8.3");
    let missing_default = reject(&[&php_8_3, PHP_8_4_RECORD], None);
    let missing_track = reject(&[&php_8_3, PHP_8_4_RECORD], Some("php = '8.5'\n"));
    let missing_resource = reject(&[PHP_8_4_RECORD], Some("mysql = '8.0'\n"));
    assert_debug_snapshot!((missing_default, missing_track, missing_resource));
}
