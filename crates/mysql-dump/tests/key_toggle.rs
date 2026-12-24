use std::collections::BTreeMap;
use std::io::Cursor;

use mysql_dump::{preflight_dump, write_transformed};

#[test]
fn generated_key_changes_survive_replay() -> Result<(), Box<dyn std::error::Error>> {
    let targets = BTreeMap::from([
        ("admin".to_owned(), "project_admin".to_owned()),
        ("analytics".to_owned(), "project_analytics".to_owned()),
        ("Mixed-Name".to_owned(), "project_mixed".to_owned()),
    ]);
    for source in [
        include_str!("../../../it/fixtures/mysql-import/8.0.46/databases.sql"),
        include_str!("../../../it/fixtures/mysql-import/8.4.9/databases.sql"),
        include_str!("../../../it/fixtures/mysql-import/9.7.0/databases.sql"),
    ] {
        let plan = preflight_dump(source.as_bytes(), &mut Cursor::new(source), &targets, None)?;
        let mut output = Vec::new();
        write_transformed(Cursor::new(source), &mut output, plan.edits)?;
        let output = String::from_utf8(output)?;
        let toggles = |line: &&str| line.contains("DISABLE KEYS") || line.contains("ENABLE KEYS");
        let expected = source.lines().filter(toggles).collect::<Vec<_>>();
        assert_eq!(expected.len(), 8);
        assert_eq!(output.lines().filter(toggles).collect::<Vec<_>>(), expected);
    }
    Ok(())
}

#[test]
fn key_changes_commit_pending_rows_and_map_the_table() -> Result<(), Box<dyn std::error::Error>> {
    let targets = BTreeMap::from([("admin".to_owned(), "project_admin".to_owned())]);
    let source = "START TRANSACTION; INSERT INTO t VALUES (1); ALTER TABLE `admin`.`t` ENABLE KEYS; ROLLBACK;";
    let plan = preflight_dump(
        source.as_bytes(),
        &mut Cursor::new(source),
        &targets,
        Some("admin"),
    )?;
    let mut output = Vec::new();
    write_transformed(Cursor::new(source), &mut output, plan.edits)?;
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
            preflight_dump(
                source.as_bytes(),
                &mut Cursor::new(source),
                &targets,
                Some("admin")
            )
            .is_err(),
            "{source}"
        );
    }
    Ok(())
}
