use std::collections::BTreeMap;
use std::io::Cursor;

use mysql_dump::{
    BrokenCaller, PreflightError, RoutineKind, RoutineName, SkippedRoutine, preflight_dump,
    write_transformed,
};

#[test]
fn generated_multi_database_dump_is_fully_checked_before_rewrite()
-> Result<(), Box<dyn std::error::Error>> {
    let source = include_bytes!("../../../it/fixtures/mysql-import/8.4.9/databases.sql");
    let targets = BTreeMap::from([
        ("admin".to_owned(), "project_admin".to_owned()),
        ("analytics".to_owned(), "project_analytics".to_owned()),
        ("Mixed-Name".to_owned(), "project_mixed".to_owned()),
    ]);
    let plan = preflight_dump(
        Cursor::new(source),
        &mut Cursor::new(source),
        &targets,
        Some("admin"),
    )?;
    // Dynamic SQL cannot be checked, so the routine is left out on its own.
    assert_eq!(
        plan.skipped_routines,
        [SkippedRoutine {
            kind: RoutineKind::Procedure,
            routine: RoutineName {
                database: "admin".to_owned(),
                name: "dynamic_probe".to_owned(),
            },
            reason: "stored routine contains an unsupported or unsafe dynamic SQL statement"
                .to_owned(),
        }]
    );
    let mut output = Vec::new();
    write_transformed(Cursor::new(source), &mut output, plan.edits)?;
    let output = String::from_utf8(output)?;
    assert!(output.contains("USE `project_admin`"));
    assert!(output.contains("USE `project_analytics`"));
    assert!(!output.contains("CREATE DATABASE `admin`"));
    assert!(!output.contains("CREATE DEFINER=`root`@`localhost`"));
    assert!(!output.contains("PROCEDURE `dynamic_probe`"));
    Ok(())
}

#[test]
fn system_sections_are_removed_and_user_section_is_imported()
-> Result<(), Box<dyn std::error::Error>> {
    let source = include_bytes!("../../../it/fixtures/mysql-import/system-sections.sql");
    let targets = BTreeMap::from([("admin".to_owned(), "project_admin".to_owned())]);
    let plan = preflight_dump(
        Cursor::new(source),
        &mut Cursor::new(source),
        &targets,
        None,
    )?;
    assert_eq!(plan.skipped_system_databases.len(), 3);
    let mut output = Vec::new();
    write_transformed(Cursor::new(source), &mut output, plan.edits)?;
    let output = String::from_utf8(output)?;
    assert!(!output.contains("CREATE TABLE should_skip"));
    assert!(output.contains("CREATE TABLE users"));
    assert!(output.contains("USE `project_admin`"));
    Ok(())
}

#[test]
fn phpmyadmin_dump_with_transactions_is_preflighted() -> Result<(), Box<dyn std::error::Error>> {
    let source = include_bytes!("../../../it/fixtures/mysql-import/phpmyadmin.sql");
    let targets = BTreeMap::from([("admin".to_owned(), "project_admin".to_owned())]);
    let plan = preflight_dump(
        Cursor::new(source),
        &mut Cursor::new(source),
        &targets,
        Some("admin"),
    )?;
    let mut output = Vec::new();
    write_transformed(Cursor::new(source), &mut output, plan.edits)?;
    let output = String::from_utf8(output)?;
    assert!(output.contains("CREATE TABLE `project_admin`.`users`"));
    assert!(output.contains("COMMIT"));
    Ok(())
}

#[test]
fn server_effects_and_unsafe_targets_fail_complete_preflight() {
    let source = include_bytes!("../../../it/fixtures/mysql-import/hostile.sql");
    let targets = BTreeMap::from([("admin".to_owned(), "project_admin".to_owned())]);
    assert!(matches!(
        preflight_dump(
            Cursor::new(source),
            &mut Cursor::new(source),
            &targets,
            None,
        ),
        Err(PreflightError::Unsupported { .. })
    ));
    let invalid = BTreeMap::from([(
        "admin".to_owned(),
        "project_admin; DROP DATABASE mysql".to_owned(),
    )]);
    assert!(matches!(
        preflight_dump(
            Cursor::new(source),
            &mut Cursor::new(source),
            &invalid,
            None,
        ),
        Err(PreflightError::InvalidTarget { .. })
    ));
    let collision = BTreeMap::from([
        ("admin".to_owned(), "project_admin".to_owned()),
        ("other".to_owned(), "PROJECT_ADMIN".to_owned()),
    ]);
    assert!(matches!(
        preflight_dump(
            Cursor::new(source),
            &mut Cursor::new(source),
            &collision,
            None,
        ),
        Err(PreflightError::TargetCollision { .. })
    ));
}

#[test]
fn each_server_scoped_statement_fails_before_rewrite() {
    let targets = BTreeMap::from([("admin".to_owned(), "project_admin".to_owned())]);
    for source in [
        "CREATE USER intruder IDENTIFIED BY 'pw';",
        "GRANT ALL ON *.* TO intruder;",
        "SET GLOBAL general_log=ON;",
        "INSTALL PLUGIN audit SONAME 'audit.so';",
        "SELECT id INTO OUTFILE '/tmp/export' FROM users;",
        "CREATE TRIGGER t BEFORE INSERT ON users FOR EACH ROW BEGIN DECLARE n INT; SELECT id INTO OUTFILE '/tmp/export' FROM users; END;",
        "LOAD DATA INFILE '/tmp/import' INTO TABLE users;",
        "ALTER TABLE users DISCARD TABLESPACE;",
        "ALTER TABLE users IMPORT TABLESPACE;",
        "ALTER TABLE users ENGINE=FEDERATED;",
        "CREATE TABLE users (id INT) DATA DIRECTORY='/tmp';",
        "CREATE TEMPORARY TABLE users (id INT) ENGINE=FEDERATED CONNECTION='mysql://remote/db/t';",
        "INSERT INTO users VALUES (1) /*!50000 ON DUPLICATE KEY UPDATE id=LOAD_FILE('/tmp/x') */;",
        "UPDATE users SET id = 1 /*!90700 , name = LOAD_FILE('/tmp/x') */ WHERE id = 2;",
        "/*!80400 USE admin */;",
        "SET NAMES gbk;",
        "CHANGE MASTER TO MASTER_HOST='replica.example', MASTER_LOG_FILE='binlog.000002';",
    ] {
        assert!(
            matches!(
                preflight_dump(
                    Cursor::new(source.as_bytes()),
                    &mut Cursor::new(source.as_bytes()),
                    &targets,
                    Some("admin"),
                ),
                Err(PreflightError::Unsupported { .. })
            ),
            "{source}"
        );
    }
}

#[test]
fn database_creation_and_drop_are_owned_by_pv() -> Result<(), Box<dyn std::error::Error>> {
    let source = b"START TRANSACTION;\nCREATE DATABASE admin;\nUSE admin;\nCREATE TABLE users (id INT);\nDROP DATABASE admin;\nCOMMIT;\n";
    let targets = BTreeMap::from([("admin".to_owned(), "project_admin".to_owned())]);
    let plan = preflight_dump(
        Cursor::new(source),
        &mut Cursor::new(source),
        &targets,
        None,
    )?;
    let mut output = Vec::new();
    write_transformed(Cursor::new(source), &mut output, plan.edits)?;
    let output = String::from_utf8(output)?;
    assert!(output.starts_with("START TRANSACTION;"));
    assert!(output.contains("CREATE TABLE users"));
    assert!(!output.contains("CREATE DATABASE"));
    assert!(!output.contains("DROP DATABASE"));
    Ok(())
}

#[test]
fn exporter_quirks_are_preflighted() -> Result<(), Box<dyn std::error::Error>> {
    // MariaDB's sandbox and `/*M!` lines, phpMyAdmin's autocommit and index
    // section, a one-character delimiter, BLOB bytes as mysqldump writes them
    // without --hex-blob, and a trigger that selects into a local variable.
    let source = b"/*M!999999\\- enable the sandbox mode */ \n\
/*M!100616 SET @OLD_NOTE_VERBOSITY=@@NOTE_VERBOSITY, NOTE_VERBOSITY=0 */;\n\
SET AUTOCOMMIT = 0;\n\
SET @@GLOBAL.GTID_PURGED=/*!80000 '+'*/ 'b062f2fa-2ad6-11ef-b5d1-0242ac110002:1-61';\n\
CHANGE MASTER TO MASTER_LOG_FILE='binlog.000002', MASTER_LOG_POS=3044;\n\
CREATE DATABASE admin CHAR SET utf8mb4;\n\
USE admin;\n\
CREATE TABLE t (id INT, b BLOB);\n\
INSERT INTO t VALUES (1,_binary '\xff\xfe\\'');\n\
UPDATE t SET b = _binary '\xc3' WHERE id = 1;\n\
ALTER TABLE t ADD PRIMARY KEY (id), ADD KEY k (b(10));\n\
DELIMITER $\n\
/*!50003 SET @saved_sql_mode = @@sql_mode */ $\n\
DELIMITER ;\n\
DELIMITER ;;\n\
/*!50003 CREATE*/ /*!50017 DEFINER=`app`@`localhost`*/ /*!50003 TRIGGER `t_bi` BEFORE INSERT ON `t` FOR EACH ROW \
guard: BEGIN DECLARE count INT; SELECT COUNT(*) INTO count FROM admin.t WHERE id = NEW.id FOR UPDATE; \
IF count > 0 THEN LEAVE guard; END IF; END */;;\n\
DELIMITER ;\n";
    let targets = BTreeMap::from([("admin".to_owned(), "project_admin".to_owned())]);
    let plan = preflight_dump(
        Cursor::new(source),
        &mut Cursor::new(source),
        &targets,
        None,
    )?;
    assert!(plan.skipped_replication);
    let mut output = Vec::new();
    write_transformed(Cursor::new(source), &mut output, plan.edits)?;
    let contains = |needle: &[u8]| output.windows(needle.len()).any(|window| window == needle);
    assert!(contains(b"USE project_admin;"));
    assert!(contains(b"_binary '\xff\xfe\\''"));
    assert!(contains(b"_binary '\xc3'"));
    assert!(contains(b"INTO count FROM project_admin.t"));
    assert!(!contains(b"NOTE_VERBOSITY"));
    assert!(!contains(b"GTID_PURGED") && !contains(b"CHANGE MASTER"));
    // Outside a string or comment, a raw byte could be SQL.
    let source = b"USE admin;\nUPDATE t SET b\xff = 1;\n";
    assert!(matches!(
        preflight_dump(
            Cursor::new(source),
            &mut Cursor::new(source),
            &targets,
            None
        ),
        Err(PreflightError::InvalidUtf8 { .. })
    ));
    Ok(())
}

#[test]
fn object_drops_are_rewritten_to_their_mapped_database() -> Result<(), Box<dyn std::error::Error>> {
    let targets = BTreeMap::from([("admin".to_owned(), "project_admin".to_owned())]);
    for (source, expected) in [
        (
            "USE admin; DROP TRIGGER IF EXISTS `admin`.`audit_trigger`;",
            "DROP TRIGGER IF EXISTS `project_admin`.`audit_trigger`",
        ),
        // An unqualified name could drop a server-wide loadable function.
        (
            "USE admin; /*!50003 DROP FUNCTION IF EXISTS `total` */;",
            "DROP FUNCTION IF EXISTS `project_admin`.`total`",
        ),
    ] {
        let plan = preflight_dump(
            Cursor::new(source),
            &mut Cursor::new(source),
            &targets,
            None,
        )?;
        let mut output = Vec::new();
        write_transformed(Cursor::new(source), &mut output, plan.edits)?;
        assert!(String::from_utf8(output)?.contains(expected), "{source}");
    }
    Ok(())
}

#[test]
fn large_literal_insert_streams_and_rejects_expressions() -> Result<(), Box<dyn std::error::Error>>
{
    let targets = BTreeMap::from([("admin".to_owned(), "project_admin".to_owned())]);
    let source = format!(
        "INSERT INTO `admin`.`events` VALUES (1, _binary '{}'),(2, NULL);",
        "a".repeat(9 * 1024 * 1024)
    );
    let plan = preflight_dump(
        Cursor::new(source.as_bytes()),
        &mut Cursor::new(source.as_bytes()),
        &targets,
        Some("admin"),
    )?;
    let mut output = Vec::new();
    write_transformed(Cursor::new(source.as_bytes()), &mut output, plan.edits)?;
    assert!(output.starts_with(b"INSERT INTO `project_admin`.`events` VALUES"));
    let unsafe_source = format!(
        "INSERT INTO `admin`.`events` VALUES (1, '{}'),(2, LOAD_FILE('/tmp/x'));",
        "a".repeat(9 * 1024 * 1024)
    );
    assert!(matches!(
        preflight_dump(
            Cursor::new(unsafe_source.as_bytes()),
            &mut Cursor::new(unsafe_source.as_bytes()),
            &targets,
            Some("admin"),
        ),
        Err(PreflightError::Unsupported { .. })
    ));
    Ok(())
}

#[test]
fn statements_need_a_current_database() {
    // Without USE or a header, MySQL would stop at `staging` after creating the
    // first table, partway through the import.
    let targets = BTreeMap::from([
        ("admin".to_owned(), "project_admin".to_owned()),
        ("analytics".to_owned(), "project_analytics".to_owned()),
    ]);
    for source in [
        "CREATE TABLE admin.users (id INT);",
        "INSERT INTO admin.users SELECT id FROM staging;",
    ] {
        assert!(
            matches!(
                preflight_dump(
                    Cursor::new(source.as_bytes()),
                    &mut Cursor::new(source.as_bytes()),
                    &targets,
                    None,
                ),
                Err(PreflightError::MissingDatabase { .. })
            ),
            "{source}"
        );
    }
}

#[test]
fn every_database_without_an_allocation_is_reported_together() {
    let source = b"USE admin;\nCREATE TABLE t (id INT);\nUSE reports;\nCREATE TABLE r (id INT);\nINSERT INTO archive.r SELECT * FROM r;\n";
    let targets = BTreeMap::from([("admin".to_owned(), "project_admin".to_owned())]);
    assert!(matches!(
        preflight_dump(Cursor::new(source), &mut Cursor::new(source), &targets, None),
        Err(PreflightError::UnmappedDatabases { databases }) if databases == ["archive", "reports"]
    ));
}

#[test]
fn callers_of_skipped_routines_are_reported() -> Result<(), Box<dyn std::error::Error>> {
    let targets = BTreeMap::from([("admin".to_owned(), "project_admin".to_owned())]);
    // MySQL creates the trigger without checking what it calls, so it imports
    // and fails when it runs; the trigger comes before the routine in dumps.
    let source = b"USE admin;\nCREATE TABLE users (id INT);\nDELIMITER ;;\nCREATE TRIGGER audit AFTER INSERT ON users FOR EACH ROW CALL refresh() ;;\nCREATE PROCEDURE refresh() BEGIN PREPARE s FROM @sql; EXECUTE s; END ;;\nDELIMITER ;\n";
    let plan = preflight_dump(
        Cursor::new(source),
        &mut Cursor::new(source),
        &targets,
        None,
    )?;
    let name = |name: &str| RoutineName {
        database: "admin".to_owned(),
        name: name.to_owned(),
    };
    assert_eq!(
        plan.broken_callers,
        [BrokenCaller {
            kind: "trigger",
            object: name("audit"),
            calls: name("refresh"),
        }]
    );
    // MySQL refuses to create a view whose function is missing.
    let source = b"USE admin;\nDELIMITER ;;\nCREATE FUNCTION secret() RETURNS TEXT READS SQL DATA RETURN LOAD_FILE('/etc/passwd') ;;\nDELIMITER ;\nCREATE VIEW leaked AS SELECT secret() AS s;\n";
    assert!(matches!(
        preflight_dump(Cursor::new(source), &mut Cursor::new(source), &targets, None),
        Err(PreflightError::ViewCallsSkippedRoutine { view, routine, .. })
            if view == name("leaked") && routine == name("secret")
    ));
    Ok(())
}

#[test]
fn system_section_with_mapped_user_statement_fails_preflight() {
    let source = b"USE mysql; CREATE TABLE `admin`.`users` (id INT);";
    let targets = BTreeMap::from([("admin".to_owned(), "project_admin".to_owned())]);
    assert!(matches!(
        preflight_dump(Cursor::new(source), &mut Cursor::new(source), &targets, None),
        Err(PreflightError::MixedSystemSection { database, .. }) if database == "admin"
    ));
}
