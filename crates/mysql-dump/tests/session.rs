use mysql_dump::{Frame, SessionError, SessionSetup, SessionState, scan};

fn session_setup(source: &str) -> Result<Option<SessionSetup>, SessionError> {
    SessionState::default().setup(source, |_| {})
}

#[test]
fn generated_connection_setup_is_accepted() -> Result<(), Box<dyn std::error::Error>> {
    for source in [
        "/*!40101 SET @OLD_CHARACTER_SET_CLIENT=@@CHARACTER_SET_CLIENT */;",
        "SET @MYSQLDUMP_TEMP_LOG_BIN = @@SESSION.SQL_LOG_BIN;",
        "SET AUTOCOMMIT = 0;",
        "SET @@default_storage_engine = 'MyISAM';",
        "SET SESSION sql_mode = 'IGNORE_SPACE,PIPES_AS_CONCAT,REAL_AS_FLOAT';",
        // HeidiSQL restores with a fallback for a variable it never saved.
        "/*!40101 SET SQL_MODE=IFNULL(@OLD_SQL_MODE, '') */;",
        "/*!40014 SET FOREIGN_KEY_CHECKS=IF(@OLD_FOREIGN_KEY_CHECKS IS NULL, 1, @OLD_FOREIGN_KEY_CHECKS) */;",
        "/*!50503 SET NAMES utf8mb4 */;",
        "/*!40103 SET TIME_ZONE='+00:00' */;",
        "/*!40014 SET @OLD_UNIQUE_CHECKS=@@UNIQUE_CHECKS, UNIQUE_CHECKS=0 */;",
        "/*!40014 SET @OLD_FOREIGN_KEY_CHECKS=@@FOREIGN_KEY_CHECKS, FOREIGN_KEY_CHECKS=0 */;",
        "/*!40101 SET @OLD_SQL_MODE=@@SQL_MODE, SQL_MODE='NO_AUTO_VALUE_ON_ZERO' */;",
        "SET time_zone = '+00:00';",
        "SET NAMES utf8mb4;",
        "SET character_set_client=latin1;",
        "SET character_set_results=utf8mb3;",
        "SET collation_connection=latin1_swedish_ci;",
        "SET collation_connection=utf8mb3_general_ci;",
        "SET @private_restore=@@character_set_client;",
        "SET sql_mode='STRICT_TRANS_TABLES,STRICT_ALL_TABLES,NO_ZERO_IN_DATE,NO_ZERO_DATE,ALLOW_INVALID_DATES,ERROR_FOR_DIVISION_BY_ZERO,TRADITIONAL,NO_ENGINE_SUBSTITUTION';",
        "/*!50003 SET sql_mode = 'ONLY_FULL_GROUP_BY,STRICT_TRANS_TABLES,NO_ZERO_IN_DATE,NO_ZERO_DATE,ERROR_FOR_DIVISION_BY_ZERO,NO_ENGINE_SUBSTITUTION' */;",
    ] {
        assert_eq!(session_setup(source)?, Some(SessionSetup::Keep), "{source}");
    }
    for source in [
        "/*!40101 SET SQL_MODE=@OLD_SQL_MODE */;",
        // SQLyog, before a dump's events. MySQL runs the scheduler already.
        "/*!50106 set global event_scheduler = 1*/;",
        "SET @@GLOBAL.event_scheduler = 1;",
        // mysqldump includes these when dumping the mysql schema.
        "/*!50606 SET @OLD_INNODB_STATS_AUTO_RECALC=@@INNODB_STATS_AUTO_RECALC */;",
        "/*!50606 SET GLOBAL INNODB_STATS_AUTO_RECALC=OFF */;",
        "/*!50606 SET GLOBAL INNODB_STATS_AUTO_RECALC=@OLD_INNODB_STATS_AUTO_RECALC */;",
    ] {
        assert_eq!(session_setup(source)?, Some(SessionSetup::Skip), "{source}");
    }
    // What mysqldump writes for a source server with GTIDs.
    for source in [
        "SET @@SESSION.SQL_LOG_BIN= 0;",
        "SET @@GLOBAL.GTID_PURGED=/*!80000 '+'*/ '14648448-f91e-11f1-a676-927c470c6e00:1-9';",
        "SET @@SESSION.SQL_LOG_BIN = @MYSQLDUMP_TEMP_LOG_BIN;",
    ] {
        assert_eq!(
            session_setup(source)?,
            Some(SessionSetup::Replication),
            "{source}"
        );
    }
    // MySQL 8 rejects modes 5.7 dumps set around their routines; drop them.
    let source = "/*!50003 SET sql_mode = 'ONLY_FULL_GROUP_BY,NO_AUTO_CREATE_USER,NO_ENGINE_SUBSTITUTION' */ ;";
    let start = source.find('\'').unwrap_or_default();
    let end = source.rfind('\'').unwrap_or_default() + 1;
    assert_eq!(
        session_setup(source)?,
        Some(SessionSetup::Rewrite(vec![(
            start..end,
            "'ONLY_FULL_GROUP_BY,NO_ENGINE_SUBSTITUTION'".to_owned()
        )]))
    );
    assert_eq!(session_setup("CREATE TABLE users (id int);")?, None);
    Ok(())
}

#[test]
fn server_scope_and_unsafe_expressions_fail_preflight() {
    for source in [
        "SET GLOBAL general_log=ON;",
        "SET GLOBAL INNODB_STATS_AUTO_RECALC=ON;",
        "SET GLOBAL INNODB_STATS_AUTO_RECALC=OFF, SQL_NOTES=0;",
        "SET @@global.foreign_key_checks=0;",
        "SET PERSIST sql_mode='';",
        "SET foreign_key_checks=(SELECT 0);",
        "SET @sql_text=CONCAT('DROP ', 'DATABASE admin');",
        "SET @sql_text='DROP DATABASE admin';",
        "SET sql_mode='ANSI_QUOTES';",
        "SET sql_mode='NO_BACKSLASH_ESCAPES';",
        "SET sql_mode='AN\\SI_QUOTES';",
        "SET sql_mode='NO_AUTO_VALUE_ON_ZERO,ANSI_QUOTES';",
        "SET sql_mode='ANSI';",
        "SET sql_mode=@@global.sql_mode;",
        "SET ROLE admin;",
        "SET character_set_client = utf8mb4_0900_ai_ci;",
        "SET collation_connection = utf8mb4;",
        "SET character_set_client = gbk;",
        "SET collation_connection = gbk_chinese_ci;",
        "SET sql_mode=@OLD_SQL_MODE, foreign_key_checks=0;",
        "SET NAMES gbk;",
        "SET NAMES utf8mb4 COLLATE gbk_chinese_ci;",
        "SET CHARACTER SET gbk;",
        "SET character_set_client='gbk';",
        "SET @old_mode=@@time_zone, sql_mode=@old_mode;",
        "SET @old_mode='ANSI_QUOTES', sql_mode=IFNULL(@old_mode, '');",
        "SET @old_mode=@@SESSION.sql_log_bin, sql_mode=COALESCE(@old_mode, '');",
        "SET @@GLOBAL.GTID_PURGED='uuid:1-9', foreign_key_checks=0;",
        "SET sql_mode='ORACLE';",
        "SET GLOBAL event_scheduler = OFF;",
        "SET GLOBAL event_scheduler = 1, general_log = ON;",
        "SET @@default_storage_engine = 'FEDERATED';",
        "SET SQL_MODE=IFNULL(@OLD_SQL_MODE, 'ANSI_QUOTES');",
    ] {
        assert!(
            matches!(session_setup(source), Err(SessionError::UnsafeSetup)),
            "{source}"
        );
    }
}

#[test]
fn generated_plain_dump_session_setup_is_covered() -> Result<(), Box<dyn std::error::Error>> {
    let source = include_str!("../../../it/fixtures/mysql-import/8.4.9/plain.sql");
    // Every restore, including SQL mode between routines and the final reset,
    // brings back a value the dump saved earlier in the same session.
    let mut session = SessionState::default();
    let mut checked = 0;
    for line in source.lines() {
        if line.starts_with("/*!") && line.contains(" SET ") && line.trim_end().ends_with(';') {
            assert_eq!(
                session.setup(line, |_| {}),
                Ok(Some(SessionSetup::Keep)),
                "{line}"
            );
            checked += 1;
        }
    }
    assert!(checked > 25);
    Ok(())
}

#[test]
fn framed_dump_setup_uses_the_same_statement_ranges_as_preflight()
-> Result<(), Box<dyn std::error::Error>> {
    for source in [
        include_str!("../../../it/fixtures/mysql-import/8.0.46/plain.sql"),
        include_str!("../../../it/fixtures/mysql-import/8.4.9/plain.sql"),
        include_str!("../../../it/fixtures/mysql-import/9.7.0/plain.sql"),
        include_str!("../../../it/fixtures/mysql-import/phpmyadmin.sql"),
    ] {
        let mut checked = 0;
        scan(source.as_bytes(), |frame| {
            if let Frame::Sql { range, .. } = frame
                && let Some(statement) = source.get(range.start as usize..range.end as usize)
                && (statement.contains("SET @OLD_CHARACTER_SET_CLIENT")
                    || statement.contains("SET SQL_MODE = \"NO_AUTO_VALUE_ON_ZERO\""))
            {
                assert_eq!(session_setup(statement), Ok(Some(SessionSetup::Keep)));
                checked += 1;
            }
            Ok(())
        })?;
        assert!(checked > 0);
    }
    Ok(())
}
