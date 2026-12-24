mod common;

use std::collections::BTreeMap;

use common::replay;

#[test]
fn key_changes_commit_pending_rows_and_map_the_table() -> Result<(), Box<dyn std::error::Error>> {
    let targets = BTreeMap::from([("admin".to_owned(), "project_admin".to_owned())]);
    let source = "START TRANSACTION; INSERT INTO t VALUES (1); ALTER TABLE `admin`.`t` ENABLE KEYS; ROLLBACK;";
    let (_, output) = replay(source.as_bytes(), &targets, Some("admin"))?;
    assert_eq!(
        String::from_utf8(output)?,
        source.replace("`admin`", "`project_admin`")
    );

    for source in [
        "ALTER TABLE t DISABLE KEYS /* no terminator */",
        "ALTER TABLE t DISABLE KEYS, DROP COLUMN x;",
        "ALTER TABLE mysql.t ENABLE KEYS;",
        "DELIMITER $$\nALTER TABLE t DISABLE KEYS; USE admin$$",
    ] {
        assert!(
            replay(source.as_bytes(), &targets, Some("admin")).is_err(),
            "{source}"
        );
    }
    Ok(())
}
