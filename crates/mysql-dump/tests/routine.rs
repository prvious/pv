use mysql_dump::{Frame, RoutineAction, RoutineError, RoutineKind, routine_reference, scan};

#[test]
fn generated_unparseable_routine_has_a_reference() -> Result<(), Box<dyn std::error::Error>> {
    let source = include_str!("../../../it/fixtures/mysql-import/8.4.9/plain.sql");
    let mut found_create = false;
    let mut found_drop = false;
    scan(source.as_bytes(), |frame| {
        if let Frame::Sql { range, delimiter } = frame
            && let Some(statement) = source.get(range.start as usize..range.end as usize)
            && statement.contains("dynamic_probe")
        {
            let reference = routine_reference(statement, &delimiter);
            assert!(reference.is_ok());
            if let Ok(Some(reference)) = reference {
                assert_eq!(reference.kind, RoutineKind::Procedure);
                assert_eq!(reference.name, "dynamic_probe");
                assert_eq!(statement.get(reference.name_span), Some("`dynamic_probe`"));
                match reference.action {
                    RoutineAction::Create => found_create = true,
                    RoutineAction::Drop => found_drop = true,
                }
            }
        }
        Ok(())
    })?;
    assert!(found_create && found_drop);
    Ok(())
}

#[test]
fn qualified_routine_names_and_quoted_definers_are_identified()
-> Result<(), Box<dyn std::error::Error>> {
    let create = "CREATE DEFINER='prod'@'%' PROCEDURE `admin`.`do``work`() BEGIN PREPARE stmt FROM @sql; EXECUTE stmt; END;;";
    let reference = routine_reference(create, b";;")?.ok_or("missing routine header")?;
    assert_eq!(reference.action, RoutineAction::Create);
    assert_eq!(reference.database.as_deref(), Some("admin"));
    assert_eq!(reference.name, "do`work");
    assert_eq!(create.get(reference.name_span), Some("`do``work`"));

    let drop = "DROP PROCEDURE IF EXISTS `admin`.`do``work`;";
    let reference = routine_reference(drop, b";")?.ok_or("missing routine drop")?;
    assert_eq!(reference.action, RoutineAction::Drop);
    assert_eq!(reference.database.as_deref(), Some("admin"));
    assert_eq!(reference.name, "do`work");
    Ok(())
}

#[test]
fn unrelated_sql_is_not_misidentified_as_a_routine() -> Result<(), Box<dyn std::error::Error>> {
    for statement in [
        "CREATE TABLE t (body varchar(100) DEFAULT 'CREATE PROCEDURE p');",
        "INSERT INTO log VALUES ('CREATE PROCEDURE p');",
        "CREATE VIEW v AS SELECT 'FUNCTION f' AS label;",
    ] {
        assert!(routine_reference(statement, b";")?.is_none());
    }
    Ok(())
}

#[test]
fn definer_objects_other_than_routines_are_not_routines() -> Result<(), Box<dyn std::error::Error>>
{
    for statement in [
        "CREATE DEFINER='prod'@'%' VIEW v AS SELECT 1;",
        "CREATE DEFINER='prod'@'%' TRIGGER tr BEFORE INSERT ON t FOR EACH ROW SET @a = 1;",
        "CREATE DEFINER='prod'@'%' EVENT ev ON SCHEDULE EVERY 1 DAY DO DELETE FROM t;",
    ] {
        assert!(routine_reference(statement, b";")?.is_none());
    }
    Ok(())
}

#[test]
fn unquoted_definer_account_named_like_an_object_is_not_the_object_kind()
-> Result<(), Box<dyn std::error::Error>> {
    for account in ["event@localhost", "view@localhost", "trigger@localhost"] {
        let statement = format!("CREATE DEFINER={account} PROCEDURE p() BEGIN SELECT 1; END;");
        let reference = routine_reference(&statement, b";")?.ok_or("missing procedure")?;
        assert_eq!(reference.kind, RoutineKind::Procedure);
        assert_eq!(reference.name, "p");
    }
    let statement = "CREATE DEFINER=CURRENT_USER() FUNCTION f() RETURNS int RETURN 1;";
    let reference = routine_reference(statement, b";")?.ok_or("missing function")?;
    assert_eq!(reference.kind, RoutineKind::Function);
    Ok(())
}

#[test]
fn routine_create_if_not_exists_identifies_name() -> Result<(), Box<dyn std::error::Error>> {
    let create = "CREATE PROCEDURE IF NOT EXISTS p() BEGIN SELECT 1; END $$";
    let reference = routine_reference(create, b"$$")?.ok_or("missing procedure")?;
    assert_eq!(reference.name, "p");
    assert_eq!(create.get(reference.name_span), Some("p"));
    Ok(())
}

#[test]
fn skipped_routine_cannot_hide_trailing_sql() -> Result<(), Box<dyn std::error::Error>> {
    for source in [
        "CREATE PROCEDURE p() BEGIN END; DROP DATABASE other;;",
        "CREATE PROCEDURE p() BEGIN PREPARE s FROM @sql; END; SET GLOBAL read_only=1;;",
        "CREATE PROCEDURE p() SELECT 1; BEGIN END;;",
        // `DATABASE()` keeps the parser from reading these.
        "CREATE PROCEDURE p() BEGIN SELECT DATABASE(); END; ; DROP DATABASE other;;",
        "CREATE PROCEDURE p() SELECT DATABASE(); DROP DATABASE other;;",
    ] {
        assert!(matches!(
            routine_reference(source, b";;"),
            Err(RoutineError::InvalidBoundary)
        ));
    }
    let source = "CREATE PROCEDURE p() BEGIN IF 1=1 THEN PREPARE s FROM @sql; END IF; END;;";
    assert!(matches!(
        routine_reference(source, b";;")?,
        Some(reference) if reference.name == "p"
    ));
    let source = "CREATE PROCEDURE p() outer: BEGIN PREPARE s FROM @sql; END outer;;";
    assert!(matches!(
        routine_reference(source, b";;")?,
        Some(reference) if reference.name == "p"
    ));
    let source = "CREATE PROCEDURE p() outer: BEGIN END wrong;;";
    assert!(matches!(
        routine_reference(source, b";;"),
        Err(RoutineError::InvalidBoundary)
    ));
    let source = "CREATE PROCEDURE p() BEGIN DECLARE total int; SELECT CASE WHEN 1=1 THEN 1 ELSE 0 END INTO total; PREPARE s FROM @sql; END;;";
    assert!(matches!(
        routine_reference(source, b";;")?,
        Some(reference) if reference.name == "p"
    ));
    let source = "CREATE PROCEDURE p() SELECT * FROM JSON_TABLE(@j, '$[*]' COLUMNS (x INT PATH '$')) AS jt;;";
    assert!(matches!(
        routine_reference(source, b";;")?,
        Some(reference) if reference.name == "p"
    ));
    let source = "CREATE PROCEDURE p() SELECT 1; DROP DATABASE other;;";
    assert!(matches!(
        routine_reference(source, b";;"),
        Err(RoutineError::InvalidBoundary)
    ));
    Ok(())
}

#[test]
fn ordinary_routines_have_a_valid_boundary() -> Result<(), Box<dyn std::error::Error>> {
    for source in [
        // `end` is a column. Only the analysis can read `INTO total`.
        "CREATE PROCEDURE p() BEGIN DECLARE total int; SELECT COUNT(*) INTO total FROM t; SELECT start, end FROM t; END;;",
        // `DATABASE()` keeps the parser from reading these.
        "CREATE PROCEDURE p(x int) BEGIN CASE x WHEN 1 THEN BEGIN SELECT DATABASE(); END; END CASE; END;;",
        "CREATE PROCEDURE p() BEGIN SELECT DATABASE(); END; ;;",
        // A script's own `;` before the delimiter is an empty statement.
        "DROP PROCEDURE p; ;;",
    ] {
        assert!(
            matches!(
                routine_reference(source, b";;"),
                Ok(Some(reference)) if reference.name == "p"
            ),
            "{source}"
        );
    }
    for source in [
        "DROP PROCEDURE p; DROP DATABASE other;;",
        "DROP PROCEDURE p, q;;",
    ] {
        assert!(matches!(
            routine_reference(source, b";;"),
            Err(RoutineError::InvalidName)
        ));
    }
    Ok(())
}

#[test]
fn custom_delimiter_and_function_kind_are_supported() -> Result<(), Box<dyn std::error::Error>> {
    let create = "CREATE FUNCTION `f`() RETURNS int BEGIN RETURN 1; END //";
    let reference = routine_reference(create, b"//")?.ok_or("missing function")?;
    assert_eq!(reference.kind, RoutineKind::Function);
    assert_eq!(reference.name, "f");
    let drop = "DROP FUNCTION IF EXISTS `f`$$";
    let reference = routine_reference(drop, b"$$")?.ok_or("missing function drop")?;
    assert_eq!(reference.kind, RoutineKind::Function);
    assert_eq!(reference.action, RoutineAction::Drop);
    Ok(())
}
