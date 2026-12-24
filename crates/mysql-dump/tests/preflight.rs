use std::collections::BTreeMap;
use std::io::Cursor;

use mysql_dump::{
    BrokenCaller, PreflightError, ReaderError, RoutineKind, RoutineName, SkippedRoutine,
    preflight_dump, preflight_dump_with_insert_patches, source_database_header, write_transformed,
    write_transformed_with_insert_patches,
};

#[test]
fn generated_database_names_are_quoted() -> Result<(), Box<dyn std::error::Error>> {
    let source = b"USE admin; INSERT INTO admin.items VALUES (1);";
    let targets = BTreeMap::from([("admin".to_owned(), "current_user".to_owned())]);
    let plan = preflight_dump(source.as_slice(), &mut Cursor::new(source), &targets, None)?;
    let mut output = Vec::new();
    write_transformed(source.as_slice(), &mut output, plan.edits)?;
    assert_eq!(
        output,
        b"USE `current_user`; INSERT INTO `current_user`.items VALUES (1);"
    );
    Ok(())
}

#[test]
fn literal_insert_patches_replay_in_source_order() -> Result<(), Box<dyn std::error::Error>> {
    let source = b"USE admin; CREATE TABLE admin.items (id INT);
INSERT INTO admin.items VALUES (1);
DROP PROCEDURE IF EXISTS admin.old_refresh;
INSERT INTO admin.items VALUES (2);
INSERT INTO items VALUES (3);
";
    let targets = BTreeMap::from([("admin".to_owned(), "current_user".to_owned())]);
    let mut inserts = Vec::new();
    let plan = preflight_dump_with_insert_patches(
        source.as_slice(),
        &mut Cursor::new(source),
        &targets,
        None,
        &mut inserts,
    )?;
    // USE, CREATE TABLE and the retained procedure drop are still planned
    // in memory. Each qualified INSERT's patch went to the separate stream.
    assert_eq!(plan.edits.len(), 3);
    let mut output = Vec::new();
    write_transformed_with_insert_patches(
        source.as_slice(),
        &mut output,
        inserts.as_slice(),
        plan.edits.clone(),
    )?;
    assert_eq!(
        output,
        b"USE `current_user`; CREATE TABLE `current_user`.items (id INT);
INSERT INTO `current_user`.items VALUES (1);
DROP PROCEDURE IF EXISTS `current_user`.old_refresh;
INSERT INTO `current_user`.items VALUES (2);
INSERT INTO items VALUES (3);
"
    );
    // A partial record or a missing completion marker cannot fall through
    // to copying the rest of the source without its patches.
    let boundary = inserts[..inserts.len() - 1]
        .iter()
        .rposition(|byte| *byte == b'\n')
        .unwrap()
        + 1;
    for length in [inserts.len() - 2, boundary] {
        let mut incomplete = Vec::new();
        let result = write_transformed_with_insert_patches(
            source.as_slice(),
            &mut incomplete,
            &inserts[..length],
            plan.edits.clone(),
        );
        assert!(result.is_err());
        assert!(output.starts_with(&incomplete));
        assert!(incomplete.len() < output.len());
    }
    Ok(())
}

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
    assert!(output.contains("DEFINER=CURRENT_USER"));
    assert!(plan.creates_function_or_trigger);
    assert!(!output.contains("`dynamic_probe`"));
    assert_eq!(
        output.lines().count(),
        std::str::from_utf8(source)?.lines().count()
    );
    Ok(())
}

#[test]
fn system_sections_are_removed_and_user_section_is_imported()
-> Result<(), Box<dyn std::error::Error>> {
    let source = include_bytes!("../../../it/fixtures/mysql-import/system-sections.sql");
    let targets = BTreeMap::from([("admin".to_owned(), "project_admin".to_owned())]);
    let header = source_database_header(source.as_slice())?;
    let plan = preflight_dump(
        Cursor::new(source),
        &mut Cursor::new(source),
        &targets,
        header.as_deref(),
    )?;
    assert_eq!(plan.skipped_system_databases.len(), 4);
    let mut output = Vec::new();
    write_transformed(Cursor::new(source), &mut output, plan.edits)?;
    let output = String::from_utf8(output)?;
    assert_eq!(
        output
            .lines()
            .filter(|line| !line.trim().is_empty())
            .collect::<Vec<_>>(),
        [
            "-- Host: localhost    Database: mysql",
            "/*!50503 SET NAMES utf8mb4 */;",
            "/*!40101 SET @OLD_SQL_MODE=@@SQL_MODE, SQL_MODE='NO_AUTO_VALUE_ON_ZERO' */;",
            "USE `project_admin`;",
            "CREATE TABLE users (id integer AUTO_INCREMENT PRIMARY KEY);",
            "START TRANSACTION;",
            "INSERT INTO users VALUES (0);",
            "COMMIT;",
            "/*!40101 SET SQL_MODE=@OLD_SQL_MODE */;",
        ]
    );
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
fn refuse_unfinished_transactions_and_table_locks() {
    let targets = BTreeMap::from([("admin".to_owned(), "project_admin".to_owned())]);
    for (source, accepted) in [
        ("START TRANSACTION; INSERT INTO t VALUES (1);", false),
        ("SET autocommit=0; UPDATE t SET a=1;", false),
        (
            "SET @old_auto=0; SET @old_auto=1, autocommit=@old_auto; INSERT INTO t VALUES (1);",
            false,
        ),
        (
            "SET @old_auto=1; SET @old_auto=0, autocommit=@old_auto; INSERT INTO t VALUES (1);",
            true,
        ),
        (
            "SET autocommit=0, @old_auto=@@autocommit; SET autocommit=@old_auto; INSERT INTO t VALUES (1);",
            true,
        ),
        // A write can run a trigger or a stored function in this session.
        (
            "CREATE TRIGGER tr BEFORE INSERT ON t FOR EACH ROW SET @old_auto=0; SET @old_auto=1; INSERT INTO t VALUES (1); SET autocommit=@old_auto; INSERT INTO t VALUES (2);",
            false,
        ),
        (
            "CREATE TRIGGER tr BEFORE UPDATE ON t FOR EACH ROW SET @`Old_Auto`:=0; SET @old_auto=1; UPDATE t SET a=2; SET @saved_copy=@old_auto; SET autocommit=@saved_copy;",
            false,
        ),
        (
            "CREATE PROCEDURE change_setting() SET @old_auto=0; CREATE TRIGGER tr AFTER INSERT ON t FOR EACH ROW CALL change_setting(); SET @old_auto=1; INSERT INTO t VALUES (1); SET autocommit=@old_auto; INSERT INTO t VALUES (2);",
            false,
        ),
        (
            "CREATE TRIGGER tr BEFORE DELETE ON t FOR EACH ROW SET @old_mode='NO_BACKSLASH_ESCAPES'; DELETE FROM t; SET sql_mode=IFNULL(@old_mode,'');",
            false,
        ),
        (
            "CREATE TRIGGER tr AFTER INSERT ON t FOR EACH ROW SET @@session.completion_type=1; START TRANSACTION; INSERT INTO t VALUES (1); COMMIT; INSERT INTO t VALUES (2);",
            false,
        ),
        (
            "CREATE TRIGGER tr AFTER INSERT ON t FOR EACH ROW SET completion_type=2; START TRANSACTION; INSERT INTO t VALUES (1); COMMIT AND NO CHAIN; INSERT INTO t VALUES (2);",
            false,
        ),
        (
            "CREATE TRIGGER tr AFTER INSERT ON t FOR EACH ROW SET completion_type=1; START TRANSACTION; INSERT INTO t VALUES (1); COMMIT AND NO CHAIN; INSERT INTO t VALUES (2);",
            true,
        ),
        (
            "CREATE TRIGGER tr AFTER INSERT ON t FOR EACH ROW SET completion_type=1; START TRANSACTION; INSERT INTO t VALUES (1); ROLLBACK NO RELEASE; INSERT INTO t VALUES (2);",
            false,
        ),
        (
            "CREATE PROCEDURE read_mode() SELECT @OLD_SQL_MODE; SET @old_sql_mode=@@sql_mode; INSERT INTO t VALUES (1); SET sql_mode=@old_sql_mode;",
            true,
        ),
        (
            "CREATE TRIGGER tr BEFORE INSERT ON t FOR EACH ROW CALL change_setting(@old_auto); SET @old_auto=1; INSERT INTO t VALUES (1); SET autocommit=@old_auto;",
            false,
        ),
        (
            "CREATE TRIGGER tr AFTER INSERT ON t FOR EACH ROW SET @other=0; SET @old_auto=@@autocommit, autocommit=0; INSERT INTO t VALUES (1); SET autocommit=@old_auto;",
            true,
        ),
        (
            "CREATE TRIGGER tr BEFORE INSERT ON t FOR EACH ROW SET @old_auto=0; INSERT INTO t VALUES (1); SET @old_auto=1; SET autocommit=@old_auto; INSERT INTO t VALUES (2);",
            true,
        ),
        (
            "SET @old_auto=1; INSERT INTO t VALUES (1); CREATE TRIGGER tr BEFORE INSERT ON t FOR EACH ROW SET @old_auto=0; SET autocommit=@old_auto;",
            true,
        ),
        ("START TRANSACTION; DELETE FROM t; SET autocommit=1;", false),
        (
            "SET autocommit=0; INSERT INTO t VALUES (1); COMMIT; INSERT INTO t VALUES (2);",
            false,
        ),
        (
            "START TRANSACTION; INSERT INTO t VALUES (1); CREATE TEMPORARY TABLE tmp (id INT);",
            false,
        ),
        (
            "START TRANSACTION; INSERT INTO t VALUES (1); UNLOCK TABLES;",
            false,
        ),
        ("START TRANSACTION; INSERT INTO t VALUES (1); COMMIT;", true),
        (
            "START TRANSACTION; INSERT INTO t VALUES (1); /*!40101 COMMIT */;",
            true,
        ),
        (
            "START TRANSACTION; INSERT INTO t VALUES (1); /*!80400 COMMIT */;",
            false,
        ),
        (
            "SET autocommit=0; INSERT INTO t VALUES (1); /*!80400 SET autocommit=1 */;",
            false,
        ),
        (
            "START TRANSACTION; INSERT INTO t VALUES (1); /*!80400 CREATE TABLE u (id INT) */;",
            false,
        ),
        (
            "START TRANSACTION; INSERT INTO t VALUES (1); DROP PROCEDURE IF EXISTS obsolete;",
            true,
        ),
        (
            "START TRANSACTION; DROP PROCEDURE IF EXISTS obsolete; INSERT INTO t VALUES (1);",
            true,
        ),
        (
            "SET autocommit=0; DROP PROCEDURE IF EXISTS obsolete; INSERT INTO t VALUES (1);",
            false,
        ),
        (
            "START TRANSACTION; INSERT INTO t VALUES (1); DROP PROCEDURE IF EXISTS refresh;\nDELIMITER ;;\nCREATE PROCEDURE refresh() BEGIN PREPARE s FROM @sql; EXECUTE s; END ;;\nDELIMITER ;\n",
            false,
        ),
        ("START TRANSACTION; UPDATE t SET a=1; ROLLBACK;", true),
        // Omitting a database marker must not let a later ROLLBACK undo
        // rows that MySQL would have committed, including in autocommit mode.
        (
            "START TRANSACTION; INSERT INTO t VALUES (1); CREATE DATABASE IF NOT EXISTS admin; ROLLBACK;",
            false,
        ),
        (
            "START TRANSACTION; CREATE DATABASE admin; INSERT INTO t VALUES (1); ROLLBACK;",
            false,
        ),
        (
            "SET autocommit=0; INSERT INTO t VALUES (1); DROP DATABASE old; ROLLBACK;",
            false,
        ),
        (
            "SET autocommit=0; INSERT INTO t VALUES (1); DROP DATABASE old; INSERT INTO t VALUES (2); ROLLBACK;",
            false,
        ),
        (
            "START TRANSACTION; INSERT INTO t VALUES (1); DROP PROCEDURE IF EXISTS refresh; ROLLBACK;\nDELIMITER ;;\nCREATE PROCEDURE refresh() BEGIN PREPARE s FROM @sql; EXECUTE s; END ;;\n",
            false,
        ),
        (
            "START TRANSACTION; INSERT INTO t VALUES (1); DROP PROCEDURE IF EXISTS refresh; ROLLBACK;",
            true,
        ),
        // A retained DROP can cover the same writes as an omitted commit.
        // With autocommit off, a later insert starts a new transaction.
        (
            "START TRANSACTION; INSERT INTO t VALUES (1); DROP PROCEDURE IF EXISTS refresh; CREATE DATABASE IF NOT EXISTS admin; ROLLBACK;",
            true,
        ),
        (
            "START TRANSACTION; INSERT INTO t VALUES (1); CREATE DATABASE IF NOT EXISTS admin; DROP PROCEDURE IF EXISTS refresh; ROLLBACK;",
            true,
        ),
        (
            "SET autocommit=0; INSERT INTO t VALUES (1); DROP PROCEDURE IF EXISTS refresh; CREATE DATABASE IF NOT EXISTS admin; INSERT INTO t VALUES (2); ROLLBACK;",
            true,
        ),
        (
            "SET autocommit=0; INSERT INTO t VALUES (1); DROP PROCEDURE IF EXISTS refresh; INSERT INTO t VALUES (2); CREATE DATABASE IF NOT EXISTS admin; ROLLBACK;",
            false,
        ),
        // A version-gated DROP stays conditional. It can be replayed as-is,
        // but cannot replace a commit that every supported server would run.
        (
            "START TRANSACTION; INSERT INTO t VALUES (1); /*!80400 DROP PROCEDURE IF EXISTS refresh */; ROLLBACK;",
            true,
        ),
        (
            "START TRANSACTION; INSERT INTO t VALUES (1); CREATE DATABASE IF NOT EXISTS admin; /*!80400 DROP PROCEDURE IF EXISTS refresh */; ROLLBACK;",
            false,
        ),
        (
            "START TRANSACTION; INSERT INTO t VALUES (1); USE mysql; CREATE TABLE x (id INT); USE admin; ROLLBACK;",
            false,
        ),
        (
            "START TRANSACTION; INSERT INTO t VALUES (1); USE mysql; /*! FLUSH PRIVILEGES */; USE admin; ROLLBACK;",
            false,
        ),
        (
            "START TRANSACTION; INSERT INTO t VALUES (1); CHANGE REPLICATION SOURCE TO SOURCE_LOG_FILE='binlog.000002', SOURCE_LOG_POS=7; ROLLBACK;",
            false,
        ),
        (
            "START TRANSACTION; INSERT INTO t VALUES (1); USE mysql; /* comment */; USE admin; ROLLBACK;",
            true,
        ),
        (
            "START TRANSACTION; INSERT INTO t VALUES (1); USE mysql; SELECT COUNT(*) FROM time_zone; USE admin; ROLLBACK;",
            true,
        ),
        // A system query can change a later restore even before the first row.
        (
            "SET autocommit=0; SET @saved_autocommit=0; USE mysql; SELECT 1 INTO @saved_autocommit; USE admin; INSERT INTO t VALUES (1); SET autocommit=@saved_autocommit; ROLLBACK;",
            false,
        ),
        (
            "SET @saved_autocommit=0; USE mysql; SELECT 1 INTO /* name */ @`saved_autocommit`; USE admin; SET autocommit=@saved_autocommit;",
            false,
        ),
        (
            "SET @saved_autocommit=0; USE mysql; SELECT @saved_autocommit := 1; USE admin; SET autocommit=@saved_autocommit;",
            false,
        ),
        (
            "SET @saved_autocommit=0; USE mysql; SELECT @saved_autocommit, '@saved_autocommit := 1', 'INTO @saved_autocommit'; USE admin; SET autocommit=@saved_autocommit;",
            true,
        ),
        (
            "USE sys; CREATE TABLE values_copy AS SELECT @saved_autocommit := 1 AS flag; USE admin; INSERT INTO t VALUES (1);",
            false,
        ),
        (
            "USE sys;\nDELIMITER $$\nCREATE PROCEDURE p() BEGIN SELECT 1; END; SELECT 1 INTO @saved_autocommit$$\nDELIMITER ;\nUSE admin; INSERT INTO t VALUES (1);",
            false,
        ),
        (
            "SET autocommit=0; SET @saved_autocommit=0; USE sys; CREATE PROCEDURE p() SET @saved_autocommit := 1; CALL p(); USE admin; INSERT INTO t VALUES (1); SET autocommit=@saved_autocommit; ROLLBACK;",
            false,
        ),
        (
            "SET autocommit=0; SET @saved_autocommit=0; USE sys;\nDELIMITER $$\nCREATE FUNCTION f() RETURNS INT DETERMINISTIC BEGIN SET @saved_autocommit := 1; RETURN 1; END$$\nDELIMITER ;\nSELECT f(); USE admin; INSERT INTO t VALUES (1); SET autocommit=@saved_autocommit; ROLLBACK;",
            false,
        ),
        (
            "USE sys; SELECT COALESCE(sys.`restore_auto`(), 0); USE admin; INSERT INTO t VALUES (1);",
            false,
        ),
        (
            "USE sys; SELECT sys.`count`(1); USE admin; INSERT INTO t VALUES (1);",
            false,
        ),
        (
            "USE sys; DO restore_auto(); USE admin; INSERT INTO t VALUES (1);",
            false,
        ),
        (
            "USE sys; SELECT DATABASE(); SELECT COUNT(*), MAX(value), VERSION(), 'restore_auto()' FROM sys.sys_config; USE admin; INSERT INTO t VALUES (1);",
            true,
        ),
        (
            "START TRANSACTION; INSERT INTO t VALUES (1); CREATE DATABASE admin; COMMIT;",
            true,
        ),
        (
            "SET autocommit=0; CREATE DATABASE admin; INSERT INTO t VALUES (1); ROLLBACK;",
            true,
        ),
        (
            "START TRANSACTION; CREATE TABLE t (id INT); INSERT INTO t VALUES (1);",
            true,
        ),
        (
            "SET autocommit=0; INSERT INTO t VALUES (1); SET autocommit=1;",
            true,
        ),
        (
            "SET @old_auto=@@autocommit, autocommit=0; DELETE FROM t; SET autocommit=@old_auto;",
            true,
        ),
        // An assigned zero wins over the exporter's fallback to autocommit.
        (
            "SET @old_auto=0; SET autocommit=IFNULL(@old_auto,1); INSERT INTO t VALUES (1);",
            false,
        ),
        (
            "SET @old_auto=0; SET autocommit=IFNULL(@old_auto,1); INSERT INTO t VALUES (1); COMMIT;",
            true,
        ),
        (
            "SET @old_auto=0; SET @copy=@old_auto; SET autocommit=COALESCE(@copy,1); INSERT INTO t VALUES (1);",
            false,
        ),
        (
            "SET @old_auto=0; SET autocommit=IF(@old_auto IS NULL,1,@old_auto); INSERT INTO t VALUES (1);",
            false,
        ),
        (
            "SET @old_auto=0; SET @old_auto=NULL; SET autocommit=IFNULL(@old_auto,1); INSERT INTO t VALUES (1);",
            true,
        ),
        (
            "SET autocommit=COALESCE(@old_auto,0); INSERT INTO t VALUES (1);",
            false,
        ),
        (
            "SET autocommit=0; LOCK TABLES t WRITE; INSERT INTO t VALUES (1); UNLOCK TABLES;",
            true,
        ),
        // A disconnected mysqldump can end on a syntactically complete INSERT.
        ("LOCK TABLES t WRITE; INSERT INTO t VALUES (1);", false),
        ("LOCK TABLES t WRITE; START TRANSACTION; COMMIT;", true),
        // A cut in a skipped schema can lose subsequent user databases.
        (
            "CREATE TABLE t (id INT); USE mysql; CREATE TABLE x (id",
            false,
        ),
        (
            "CREATE TABLE t (id INT); USE mysql; CREATE TABLE x (id INT -- truncated;",
            false,
        ),
        (
            "CREATE TABLE t (id INT); USE mysql; LOCK TABLES x WRITE; INSERT INTO x VALUES (1);",
            false,
        ),
        (
            "CREATE TABLE t (id INT); USE mysql; LOCK TABLES x WRITE; INSERT INTO x VALUES (1); UNLOCK TABLES;",
            true,
        ),
        // An omitted LOCK cannot implicitly commit a user transaction.
        (
            "START TRANSACTION; INSERT INTO t VALUES (1); USE mysql; LOCK TABLES x WRITE; UNLOCK TABLES;",
            false,
        ),
        (
            "START TRANSACTION; COMMIT AND CHAIN; INSERT INTO t VALUES (1);",
            false,
        ),
        (
            "START TRANSACTION; COMMIT AND CHAIN; INSERT INTO t VALUES (1); COMMIT;",
            true,
        ),
        (
            "START TRANSACTION; INSERT INTO t VALUES (1); COMMIT RELEASE;; INSERT INTO t VALUES (2);",
            false,
        ),
        ("START TRANSACTION; COMMIT RELEASE;;", true),
        ("ROLLBACK RELEASE; /* a trailing comment */ ;", true),
        ("ROLLBACK RELEASE;; SET @old_auto=1;", false),
        (
            "START TRANSACTION; INSERT INTO t VALUES (1); ROLLBACK RELEASE; -- done\n",
            true,
        ),
    ] {
        let plan = preflight_dump(
            source.as_bytes(),
            &mut Cursor::new(source),
            &targets,
            Some("admin"),
        );
        if accepted {
            assert!(plan.is_ok(), "{source}: {plan:?}");
        } else {
            assert!(
                matches!(
                    plan,
                    Err(PreflightError::Unsupported { .. }
                        | PreflightError::Reader(ReaderError::MissingDelimiter { .. }))
                ),
                "{source}: {plan:?}"
            );
        }
    }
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
}

#[test]
fn only_sources_in_the_dump_can_collide() {
    let collision = BTreeMap::from([
        ("admin".to_owned(), "2026_shop_admin".to_owned()),
        ("other".to_owned(), "2026_SHOP_ADMIN".to_owned()),
    ]);
    let single = b"USE other; CREATE TABLE t (id INT);";
    let plan = preflight_dump(
        Cursor::new(single),
        &mut Cursor::new(single),
        &collision,
        None,
    )
    .unwrap();
    let mut output = Vec::new();
    write_transformed(single.as_slice(), &mut output, plan.edits).unwrap();
    assert_eq!(output, b"USE `2026_SHOP_ADMIN`; CREATE TABLE t (id INT);");
    let source = b"USE admin; CREATE TABLE t (id INT); USE other; CREATE TABLE u (id INT);";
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
        "SET @old_mode='ANSI_QUOTES'; SET sql_mode=IFNULL(@old_mode, '');",
        "SET @old_mode=@@SESSION.sql_log_bin; SET sql_mode=COALESCE(@old_mode, '');",
        "INSTALL PLUGIN audit SONAME 'audit.so';",
        "SELECT id INTO OUTFILE '/tmp/export' FROM users;",
        "SELECT LOAD_FILE('/tmp/secret');",
        "INSERT INTO users VALUES (LOAD_FILE('/tmp/secret'));",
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
        "USE admin; USE mysql; /*!90700 USE admin */; INSERT INTO t VALUES (2);",
        "DELIMITER $$\nCREATE DATABASE admin CHAR SET utf8mb4; USE admin$$\nDELIMITER ;\nINSERT INTO t VALUES (1);",
        "USE admin; USE mysql;\nDELIMITER $$\nSELECT 1; USE admin$$\nDELIMITER ;\nINSERT INTO t VALUES (2);",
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
    // A semicolon before the custom delimiter adds an empty statement.
    // A skipped procedure never runs its assignments or switches databases.
    let source = b"START TRANSACTION;
DELIMITER $$
USE sys$$
CREATE PROCEDURE p() BEGIN SET @stmt := 'SELECT 1'; SELECT '; USE mysql'; END$$
/*!50001 CREATE VIEW items AS SELECT 1 AS id FROM JSON_TABLE('[1]', '$[*]' COLUMNS (id INT PATH '$')) jt */$$
CREATE DATABASE admin DEFAULT CHARACTER SET utf8mb4;$$
USE admin;$$
DELIMITER ;
DROP TABLE IF EXISTS users;
CREATE TABLE users (id INT);
CREATE INDEX idx ON users (id);
DROP DATABASE admin;
COMMIT;
";
    let targets = BTreeMap::from([("admin".to_owned(), "project_admin".to_owned())]);
    let plan = preflight_dump(
        Cursor::new(source),
        &mut Cursor::new(source),
        &targets,
        None,
    )?;
    let mut output = Vec::new();
    write_transformed(Cursor::new(source), &mut output, plan.edits)?;
    assert_eq!(
        output,
        b"START TRANSACTION;
DELIMITER $$




USE `project_admin`;$$
DELIMITER ;
DROP TABLE IF EXISTS users;
CREATE TABLE users (id INT);
CREATE INDEX idx ON users (id);

COMMIT;
"
    );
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
/*!50003 CREATE*/ /*!50017 DEFINER='caf\xe9'@'localhost'*/ /*!50003 TRIGGER `t_bi` BEFORE INSERT ON `t` FOR EACH ROW \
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
    assert!(plan.creates_function_or_trigger);
    let mut output = Vec::new();
    write_transformed(Cursor::new(source), &mut output, plan.edits)?;
    let contains = |needle: &[u8]| output.windows(needle.len()).any(|window| window == needle);
    assert!(contains(b"USE `project_admin`;"));
    assert!(contains(b"_binary '\xff\xfe\\''"));
    assert!(contains(b"_binary '\xc3'"));
    assert!(contains(b"INTO count FROM `project_admin`.t"));
    assert!(contains(b"/*!50017 DEFINER=CURRENT_USER*/"));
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
    // Both regular SELECTs and views parsed by the JSON_TABLE fallback can
    // replace protected objects. Only replacements need ownership checks.
    let source = "USE admin;
CREATE OR REPLACE VIEW recent AS SELECT 1 AS id;
CREATE OR REPLACE ALGORITHM=UNDEFINED DEFINER=`root`@`localhost` SQL SECURITY DEFINER VIEW admin.details AS SELECT jt.id FROM JSON_TABLE('[1]', '$[*]' COLUMNS (id INT PATH '$')) jt;
CREATE VIEW summary AS SELECT 1 AS id;";
    let plan = preflight_dump(source.as_bytes(), &mut Cursor::new(source), &targets, None)?;
    assert_eq!(
        plan.dropped_objects
            .iter()
            .map(|drop| (drop.kind, drop.target.as_str(), drop.name.as_str()))
            .collect::<Vec<_>>(),
        [
            ("VIEW", "project_admin", "recent"),
            ("VIEW", "project_admin", "details")
        ]
    );
    // A skipped replacement must leave its old definition alone. Other
    // routine kinds and explicit drops after the definition are independent.
    let source = "USE admin; DROP VIEW IF EXISTS summary, admin.totals;
DROP EVENT IF EXISTS admin.rollup;
DROP PROCEDURE IF EXISTS admin.Total;
DROP FUNCTION IF EXISTS total;
DROP FUNCTION IF EXISTS admin.Total;
CREATE FUNCTION TOTAL() RETURNS VARCHAR(64) READS SQL DATA RETURN DATABASE();
DROP FUNCTION IF EXISTS admin.total;
DROP FUNCTION IF EXISTS archive.total;
CREATE FUNCTION archive.total() RETURNS VARCHAR(64) READS SQL DATA RETURN DATABASE();";
    let plan = preflight_dump(source.as_bytes(), &mut Cursor::new(source), &targets, None)?;
    assert_eq!(plan.skipped_routines.len(), 2);
    let mut drops = plan.dropped_objects;
    drops.sort_by_key(|drop| drop.offset);
    assert_eq!(
        drops
            .iter()
            .map(|drop| (drop.kind, drop.target.as_str(), drop.name.as_str()))
            .collect::<Vec<_>>(),
        [
            ("VIEW", "project_admin", "summary"),
            ("VIEW", "project_admin", "totals"),
            ("EVENT", "project_admin", "rollup"),
            ("PROCEDURE", "project_admin", "Total"),
            ("FUNCTION", "project_admin", "total"),
        ]
    );
    let mut output = Vec::new();
    write_transformed(source.as_bytes(), &mut output, plan.edits)?;
    assert_eq!(
        String::from_utf8(output)?
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" "),
        "USE `project_admin`; DROP VIEW IF EXISTS summary, `project_admin`.totals; DROP EVENT IF EXISTS `project_admin`.rollup; DROP PROCEDURE IF EXISTS `project_admin`.Total; DROP FUNCTION IF EXISTS `project_admin`.total;"
    );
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
    assert_eq!(plan.largest_statement, output.len() as u64);
    // Even with identical headers a later row can need the ordinary parser.
    // It must see the qualifier past the long string and leave the following
    // statement at its original offset.
    let source = format!(
        "USE `admin`;\n\
         INSERT INTO `admin`.events VALUES (0, 'first');\n\
         INSERT INTO `admin`.events VALUES (1, '{}'), (2, `admin`.label());\n\
         INSERT INTO `admin`.events VALUES (3, 'next');",
        "a".repeat(300 * 1024)
    );
    let plan = preflight_dump(
        source.as_bytes(),
        &mut Cursor::new(source.as_bytes()),
        &targets,
        Some("admin"),
    )?;
    let mut output = Vec::new();
    write_transformed(source.as_bytes(), &mut output, plan.edits)?;
    assert_eq!(
        String::from_utf8(output)?,
        source.replace("`admin`", "`project_admin`")
    );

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
fn explicit_collations_are_reported_before_replay() -> Result<(), Box<dyn std::error::Error>> {
    let source = "USE admin;CREATE TABLE t (name TEXT COLLATE utf8mb4_bin) DEFAULT COLLATE='utf8mb4_uca1400_ai_ci';CREATE TABLE t2 (id INT) COLLATE=utf8mb4_bin;";
    let targets = BTreeMap::from([("admin".to_owned(), "project_admin".to_owned())]);
    let plan = preflight_dump(source.as_bytes(), &mut Cursor::new(source), &targets, None)?;
    assert_eq!(
        plan.required_collations,
        BTreeMap::from([
            ("utf8mb4_bin".to_owned(), 10),
            ("utf8mb4_uca1400_ai_ci".to_owned(), 10),
        ])
    );
    // Some exporters add columns after loading rows or set the connection
    // collation just before creating views and routines.
    for statement in [
        "ALTER TABLE t ADD COLUMN a TEXT COLLATE utf8mb4_uca1400_ai_ci;",
        "ALTER TABLE t MODIFY COLUMN a TEXT COLLATE utf8mb4_uca1400_ai_ci;",
        "ALTER TABLE t CHANGE a b TEXT COLLATE utf8mb4_uca1400_ai_ci;",
        "ALTER DATABASE admin DEFAULT COLLATE = utf8mb4_uca1400_ai_ci;",
        "CREATE VIEW v AS SELECT name COLLATE utf8mb4_uca1400_ai_ci AS label FROM t;",
        "CREATE TABLE t (name TEXT, CHECK (name COLLATE utf8mb4_uca1400_ai_ci <> ''));",
        "SET NAMES utf8mb4 COLLATE UTF8MB4_uca1400_ai_ci;",
        "/*!50003 SET collation_connection = 'utf8mb4_uca1400_ai_ci' */;",
        "SET @@session.collation_connection=utf8mb4_uca1400_ai_ci, SQL_NOTES=0;",
    ] {
        let source = format!("USE admin;{statement}");
        let plan = preflight_dump(source.as_bytes(), &mut Cursor::new(&source), &targets, None)?;
        assert_eq!(
            plan.required_collations,
            BTreeMap::from([("utf8mb4_uca1400_ai_ci".to_owned(), 10)]),
            "{statement}"
        );
    }
    let source = "USE admin;SET @saved=@@collation_connection;SET collation_connection=@saved;\
                  ALTER TABLE t ADD COLUMN a TEXT COMMENT 'COLLATE unknown';\
                  USE mysql;ALTER TABLE t ADD COLUMN a TEXT COLLATE utf8mb4_bin;";
    let plan = preflight_dump(source.as_bytes(), &mut Cursor::new(source), &targets, None)?;
    assert!(plan.required_collations.is_empty());
    let saved = "USE admin;SET @old_collation='utf8mb4_bin';";
    let source =
        format!("{saved}SET collation_connection=IFNULL(@old_collation,'utf8mb4_unicode_ci');");
    let plan = preflight_dump(source.as_bytes(), &mut Cursor::new(&source), &targets, None)?;
    assert_eq!(
        plan.required_collations,
        BTreeMap::from([("utf8mb4_bin".to_owned(), saved.len() as u64)])
    );
    Ok(())
}

#[test]
fn exported_return_collations_are_reported_before_replay() -> Result<(), Box<dyn std::error::Error>>
{
    // MySQL exports a return collation that is not its character set's default.
    // The comma UPDATE is respelled for analysis, which moves later offsets.
    let label = "CREATE DEFINER=`root`@`localhost` FUNCTION `label`(`returns` DECIMAL(10,2)) RETURNS varchar(64) CHARSET utf8mb4 COLLATE utf8mb4_Unicode_ci
    READS SQL DATA
BEGIN DECLARE result TEXT; SELECT name INTO result FROM `admin`.users WHERE id = `returns`; RETURN result; END";
    let state = "CREATE DEFINER=`root`@`localhost` FUNCTION `state`() RETURNS enum('on','off)') CHARACTER SET latin1 COLLATE latin1_bin
    MODIFIES SQL DATA
BEGIN UPDATE `admin`.a, `admin`.b SET a.n = 1; RETURN 'on'; END";
    let source = format!("USE `admin`;\nDELIMITER ;;\n{label} ;;{state} ;;\nDELIMITER ;\n");
    let targets = BTreeMap::from([("admin".to_owned(), "project_admin".to_owned())]);
    let plan = preflight_dump(source.as_bytes(), &mut Cursor::new(&source), &targets, None)?;
    assert_eq!(plan.skipped_routines, []);
    let offset = |statement| source.find(statement).map(|offset| offset as u64);
    assert_eq!(
        plan.required_collations,
        BTreeMap::from([
            (
                "latin1_bin".to_owned(),
                offset(state).ok_or("missing state")?
            ),
            (
                "utf8mb4_unicode_ci".to_owned(),
                offset(label).ok_or("missing label")?
            ),
        ])
    );
    let mut output = Vec::new();
    write_transformed(source.as_bytes(), &mut output, plan.edits)?;
    assert_eq!(
        String::from_utf8(output)?,
        source
            .replace("`admin`", "`project_admin`")
            .replace("`root`@`localhost`", "CURRENT_USER")
    );
    Ok(())
}

#[test]
fn other_routine_collations_are_still_skipped() -> Result<(), Box<dyn std::error::Error>> {
    let targets = BTreeMap::from([("admin".to_owned(), "project_admin".to_owned())]);
    for routine in [
        // MySQL refuses a collation without its character set.
        "FUNCTION f() RETURNS char(9) COLLATE utf8mb4_bin DETERMINISTIC RETURN 'a'",
        "FUNCTION f() RETURNS int CHARSET utf8mb4 COLLATE utf8mb4_bin DETERMINISTIC RETURN 1",
        "FUNCTION f() RETURNS text CHARSET utf8mb4 COLLATE utf8mb4_bin COLLATE utf8mb4_bin DETERMINISTIC RETURN 'a'",
        "FUNCTION f() RETURNS text CHARSET utf8mb4 COLLATE utf8mb4_bin.other DETERMINISTIC RETURN 'a'",
        "FUNCTION f(a text CHARSET utf8mb4 COLLATE utf8mb4_bin) RETURNS int DETERMINISTIC RETURN 1",
        "FUNCTION f() RETURNS int DETERMINISTIC BEGIN DECLARE a text CHARSET utf8mb4 COLLATE utf8mb4_bin; RETURN 1; END",
        // An accepted header does not vouch for the body.
        "FUNCTION f() RETURNS text CHARSET utf8mb4 COLLATE utf8mb4_bin READS SQL DATA RETURN LOAD_FILE('/etc/passwd')",
        "FUNCTION f() RETURNS text CHARSET utf8mb4 COLLATE utf8mb4_bin BEGIN PREPARE s FROM @sql; RETURN 'a'; END",
    ] {
        let source = format!("USE admin;\nDELIMITER ;;\nCREATE {routine} ;;\n");
        let plan = preflight_dump(source.as_bytes(), &mut Cursor::new(&source), &targets, None)?;
        assert_eq!(plan.skipped_routines.len(), 1, "{routine}");
        // A routine left out of the import needs no collation.
        assert_eq!(plan.required_collations, BTreeMap::new(), "{routine}");
    }
    Ok(())
}

#[test]
fn a_multiline_definer_keeps_the_following_statement_on_its_line()
-> Result<(), Box<dyn std::error::Error>> {
    let source = format!(
        "USE admin; CREATE DEFINER{}=app@localhost SQL SECURITY INVOKER VIEW v AS SELECT 1 AS n;\nINSERT INTO t VALUES (1);",
        " \n".repeat(5000)
    );
    let targets = BTreeMap::from([("admin".to_owned(), "project_admin".to_owned())]);
    let plan = preflight_dump(source.as_bytes(), &mut Cursor::new(&source), &targets, None)?;
    let mut output = Vec::new();
    write_transformed(source.as_bytes(), &mut output, plan.edits)?;
    let output = String::from_utf8(output)?;
    assert_eq!(output.lines().count(), source.lines().count());
    assert!(output.starts_with("USE `project_admin`; CREATE DEFINER=CURRENT_USER\n"));
    assert!(output.contains("SQL SECURITY INVOKER VIEW v"));
    assert!(!plan.creates_function_or_trigger);
    assert_eq!(output.lines().last(), Some("INSERT INTO t VALUES (1);"));
    Ok(())
}

#[test]
fn packet_check_counts_only_retained_sql() -> Result<(), Box<dyn std::error::Error>> {
    let source = "USE mysql; INSERT INTO t VALUES ('this row and section will be skipped');USE a;INSERT INTO a.t VALUES (1);";
    let targets = BTreeMap::from([("a".to_owned(), "project_admin".to_owned())]);
    let plan = preflight_dump(source.as_bytes(), &mut Cursor::new(source), &targets, None)?;
    assert_eq!(
        plan.largest_statement,
        b"INSERT INTO `project_admin`.t VALUES (1);".len() as u64
    );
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
    let targets = BTreeMap::from([
        ("admin".to_owned(), "project_admin".to_owned()),
        ("reports".to_owned(), "project_reports".to_owned()),
    ]);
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
    let skipped = "USE admin;\nDELIMITER ;;\nCREATE FUNCTION secret() RETURNS TEXT READS SQL DATA RETURN LOAD_FILE('/etc/passwd') ;;\nDELIMITER ;\n";
    for (view_sql, owner) in [
        ("CREATE VIEW labels AS SELECT secret() AS s;", "admin"),
        (
            "CREATE OR REPLACE VIEW labels AS SELECT secret() AS s;",
            "admin",
        ),
        (
            "CREATE DEFINER=`app`@`localhost` VIEW labels AS SELECT secret() AS s;",
            "admin",
        ),
        (
            "CREATE VIEW reports.labels AS SELECT secret() AS s;",
            "reports",
        ),
        (
            "CREATE VIEW labels AS SELECT secret() AS s, DATABASE() AS db;",
            "admin",
        ),
        (
            "CREATE VIEW reports.labels AS SELECT admin.secret() AS s, DATABASE() AS db;",
            "reports",
        ),
    ] {
        let source = format!("{skipped}{view_sql}\n");
        assert!(
            matches!(
                preflight_dump(source.as_bytes(), &mut Cursor::new(&source), &targets, None),
                Err(PreflightError::ViewCallsSkippedRoutine { view, routine, .. })
                    if view.database == owner && view.name == "labels" && routine == name("secret")
            ),
            "{view_sql}"
        );
    }
    let create = "CREATE FUNCTION Secret() RETURNS INT DETERMINISTIC RETURN 42;";
    let drop = "DROP FUNCTION IF EXISTS admin.secret;";
    let view = "CREATE VIEW labels AS SELECT secret() AS n;";
    let gated = "/*!80400 CREATE FUNCTION Secret() RETURNS INT DETERMINISTIC RETURN 43 */;";
    let gated_drop = "/*!80400 DROP FUNCTION IF EXISTS admin.secret */;";
    let earlier_drop = "/*!80001 DROP FUNCTION IF EXISTS admin.secret */;";
    let gated_clause = "DROP FUNCTION /*!80400 IF EXISTS */ admin.secret;";
    let omitted = "\nDELIMITER ;;\nCREATE FUNCTION Secret() RETURNS INT DETERMINISTIC \
                   BEGIN SELECT 1 INTO @answer; RETURN 1; END ;;\nDELIMITER ;\n";
    for (sql, expected_skips) in [
        (format!("{drop}{create}{view}"), Some(1)),
        (format!("{view}{drop}{create}"), None),
        (format!("{create}{drop}{view}"), None),
        (format!("{create}{drop}{gated}{view}"), None),
        (format!("{create}{gated_drop}{gated}{view}"), Some(1)),
        (format!("{create}{earlier_drop}{gated}{view}"), None),
        (format!("{create}{gated_clause}{gated}{view}"), None),
        (
            format!("{create}{drop}{gated}{drop}{create}{view}"),
            Some(1),
        ),
        (format!("{create}{drop}{omitted}{view}"), Some(2)),
    ] {
        let source = format!("{skipped}{sql}");
        let result = preflight_dump(source.as_bytes(), &mut Cursor::new(&source), &targets, None);
        if let Some(expected_skips) = expected_skips {
            assert_eq!(result?.skipped_routines.len(), expected_skips, "{sql}");
        } else {
            assert!(
                matches!(result, Err(PreflightError::ViewCallsSkippedRoutine { .. })),
                "{sql}"
            );
        }
    }
    let late_drop = "/*!80414 DROP FUNCTION IF EXISTS admin.secret */;";
    let guarded_create = gated.replace("FUNCTION Secret", "FUNCTION IF NOT EXISTS Secret");
    let later_comment = "/*!80400 CREATE FUNCTION IF NOT EXISTS Secret() RETURNS INT DETERMINISTIC */ \
                         /*!80414 COMMENT 'replacement' */ /*!80400 RETURN 43 */;";
    let later_guard = "/*!80400 CREATE FUNCTION */ /*!80414 IF NOT EXISTS */ \
                       /*!80400 Secret() RETURNS INT DETERMINISTIC RETURN 43 */;";
    let drops = format!("{gated_drop}{late_drop}");
    for (drop, replacement, blocked) in [
        (late_drop, gated, true),
        (late_drop, create, true),
        (late_drop, guarded_create.as_str(), false),
        (late_drop, later_comment, false),
        (late_drop, later_guard, true),
        (drops.as_str(), gated, false),
    ] {
        let source = format!("{skipped}{create}{drop}{replacement}{view}");
        let result = preflight_dump(source.as_bytes(), &mut Cursor::new(&source), &targets, None);
        if blocked {
            assert!(
                matches!(result, Err(PreflightError::Unsupported { offset, .. })
                    if offset == (skipped.len() + create.len() + drop.len()) as u64),
                "{replacement}"
            );
        } else {
            assert_eq!(result?.skipped_routines.len(), 1, "{replacement}");
        }
    }
    let skipped = "USE admin;\nDELIMITER ;;\nCREATE FUNCTION pi() RETURNS INT DETERMINISTIC \
                   BEGIN SELECT 1 INTO @answer; RETURN 1; END ;;\nDELIMITER ;\n";
    for (query, expects_native_call) in [
        ("PI() AS number", true),
        ("PI() AS number, DATABASE() AS db", true),
        ("admin.pi() AS number, DATABASE() AS db", false),
    ] {
        let source = format!("{skipped}CREATE VIEW labels AS SELECT {query};\n");
        let result = preflight_dump(source.as_bytes(), &mut Cursor::new(&source), &targets, None);
        if expects_native_call {
            assert_eq!(result?.skipped_routines.len(), 1, "{query}");
        } else {
            assert!(
                matches!(
                    result,
                    Err(PreflightError::ViewCallsSkippedRoutine { routine, .. }) if routine == name("pi")
                ),
                "{query}"
            );
        }
    }
    Ok(())
}

#[test]
fn system_section_with_user_statement_fails_preflight() {
    for source in [
        "USE mysql; CREATE TABLE `admin`.`users` (id INT);",
        "USE sys; CREATE VIEW v AS SELECT admin.users.id FROM admin.users JOIN JSON_TABLE('[1]', '$[*]' COLUMNS (id INT PATH '$')) jt ON jt.id = admin.users.id;",
    ] {
        for targets in [
            BTreeMap::new(),
            BTreeMap::from([("admin".to_owned(), "project_admin".to_owned())]),
        ] {
            assert!(
                matches!(
                    preflight_dump(source.as_bytes(), &mut Cursor::new(source), &targets, None),
                    Err(PreflightError::MixedSystemSection { database, .. }) if database == "admin"
                ),
                "{source}"
            );
        }
    }
}
