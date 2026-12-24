use std::collections::BTreeMap;
use std::io::Cursor;

use mysql_dump::{
    BrokenCaller, Frame, RoutineKind, RoutineName, SkippedRoutine, StoredRoutineError,
    analyze_stored_routine, preflight_dump, scan, statement_references, write_transformed,
};
use squonk::dialect::MySql;

#[test]
fn generated_stored_function_has_parseable_byte_aligned_analysis()
-> Result<(), Box<dyn std::error::Error>> {
    for source in [
        include_str!("../../../it/fixtures/mysql-import/8.0.46/plain.sql"),
        include_str!("../../../it/fixtures/mysql-import/8.4.9/plain.sql"),
        include_str!("../../../it/fixtures/mysql-import/9.7.0/plain.sql"),
    ] {
        let mut checked = false;
        scan(source.as_bytes(), |frame| {
            if let Frame::Sql { range, delimiter } = frame
                && let Some(statement) = source.get(range.start as usize..range.end as usize)
                && statement.contains("FUNCTION `user_total`")
            {
                let analysis = analyze_stored_routine(statement, &delimiter);
                assert!(analysis.is_ok());
                if let Ok(analysis) = analysis {
                    let normalized = analysis.sql;
                    assert_eq!(normalized.len(), statement.len());
                    assert!(!normalized.contains("INTO user_count"));
                    assert!(normalized.contains("FROM admin.users"));
                    assert!(
                        squonk::parse_with(&normalized, squonk::ParseConfig::new(MySql)).is_ok()
                    );
                }
                checked = true;
            }
            Ok(())
        })?;
        assert!(checked);
    }
    Ok(())
}

#[test]
fn generated_procedures_have_parseable_byte_aligned_analysis()
-> Result<(), Box<dyn std::error::Error>> {
    for source in [
        include_str!("../../../it/fixtures/mysql-import/8.0.46/plain.sql"),
        include_str!("../../../it/fixtures/mysql-import/8.4.9/plain.sql"),
        include_str!("../../../it/fixtures/mysql-import/9.7.0/plain.sql"),
    ] {
        let mut found = 0;
        scan(source.as_bytes(), |frame| {
            if let Frame::Sql { range, delimiter } = frame
                && let Some(statement) = source.get(range.start as usize..range.end as usize)
                && (statement.contains("PROCEDURE `write_audit`")
                    || statement.contains("PROCEDURE `dynamic_probe`"))
            {
                let analysis = analyze_stored_routine(statement, &delimiter);
                assert!(analysis.is_ok());
                if let Ok(analysis) = analysis {
                    let normalized = analysis.sql;
                    assert_eq!(normalized.len(), statement.len());
                    assert!(
                        squonk::parse_with(&normalized, squonk::ParseConfig::new(MySql)).is_ok()
                    );
                }
                found += 1;
            }
            Ok(())
        })?;
        assert_eq!(found, 2);
    }
    Ok(())
}

#[test]
fn procedure_select_into_retains_source_references() -> Result<(), Box<dyn std::error::Error>> {
    let source = "CREATE PROCEDURE admin.count_users() BEGIN DECLARE total int; SELECT COUNT(*) INTO total FROM admin.users; SELECT total; END$$";
    let normalized = analyze_stored_routine(source, b"$$")?.sql;
    assert_eq!(normalized.len(), source.len());
    assert!(normalized.contains("FROM admin.users"));
    assert!(!normalized.contains("INTO total"));
    assert!(squonk::parse_with(&normalized, squonk::ParseConfig::new(MySql)).is_ok());
    Ok(())
}

#[test]
fn procedure_parameter_is_a_valid_select_into_target() -> Result<(), Box<dyn std::error::Error>> {
    let source = "CREATE PROCEDURE p(OUT total int) BEGIN SELECT COUNT(*) INTO total FROM admin.users; END$$";
    let normalized = analyze_stored_routine(source, b"$$")?.sql;
    assert!(normalized.contains("SELECT COUNT(*)"));
    assert!(!normalized.contains("INTO total"));
    assert!(squonk::parse_with(&normalized, squonk::ParseConfig::new(MySql)).is_ok());
    Ok(())
}

#[test]
fn multiple_declared_variables_can_receive_select_into() -> Result<(), Box<dyn std::error::Error>> {
    // `count` and `name` are keywords, and valid variable names.
    let source = "CREATE PROCEDURE p() BEGIN DECLARE first_count, count, name int; SELECT COUNT(*), MAX(id), MIN(id) INTO first_count, count, name FROM admin.users; END$$";
    let normalized = analyze_stored_routine(source, b"$$")?.sql;
    assert!(!normalized.contains("INTO first_count, count, name"));
    assert!(squonk::parse_with(&normalized, squonk::ParseConfig::new(MySql)).is_ok());
    Ok(())
}

#[test]
fn server_file_output_is_never_masked_as_a_local_variable() {
    let source = "CREATE FUNCTION f() RETURNS int BEGIN DECLARE result int; SELECT 1 INTO OUTFILE '/tmp/leak'; RETURN result; END;;";
    assert!(matches!(
        analyze_stored_routine(source, b";;"),
        Err(StoredRoutineError::UnsupportedSelectInto)
    ));
    assert!(matches!(
        analyze_stored_routine("SELECT 1 INTO result;", b";"),
        Err(StoredRoutineError::WrongStatement)
    ));
}

#[test]
fn dollar_delimiter_and_select_expression_remain_visible() -> Result<(), Box<dyn std::error::Error>>
{
    let source = "CREATE FUNCTION f() RETURNS int BEGIN DECLARE user_count int; SELECT LOAD_FILE('/tmp/secret') INTO user_count; RETURN user_count; END$$";
    let normalized = analyze_stored_routine(source, b"$$")?.sql;
    assert_eq!(normalized.len(), source.len());
    assert!(normalized.contains("LOAD_FILE('/tmp/secret')"));
    assert!(normalized.contains("SELECT"));
    assert!(!normalized.contains("INTO user_count"));
    assert!(squonk::parse_with(&normalized, squonk::ParseConfig::new(MySql)).is_ok());
    Ok(())
}

#[test]
fn extra_statement_in_routine_frame_is_rejected() {
    let source = "CREATE FUNCTION f() RETURNS int RETURN 1; DROP DATABASE other;;";
    assert!(analyze_stored_routine(source, b";;").is_err());
}

#[test]
fn comma_update_analysis_maps_qualified_references_to_source()
-> Result<(), Box<dyn std::error::Error>> {
    let source = "CREATE PROCEDURE p() BEGIN UPDATE `admin`.`users` u, (SELECT id FROM `other`.`users`) x SET u.flag=1 WHERE u.id=x.id; SELECT id FROM users FOR UPDATE; SELECT 1, 2; END$$";
    let analysis = analyze_stored_routine(source, b"$$")?;
    assert!(analysis.sql.contains(" CROSS JOIN "));
    let references = statement_references(&analysis.sql)?;
    let mapped: Option<Vec<_>> = references
        .databases
        .iter()
        .map(|reference| {
            let span = analysis.source_span(reference.span.clone())?;
            Some((reference.name.as_str(), source.get(span)?))
        })
        .collect();
    assert_eq!(
        mapped,
        Some(vec![("admin", "`admin`"), ("other", "`other`")])
    );
    let join = analysis.sql.find("CROSS JOIN").ok_or("missing join")?;
    assert!(analysis.source_span(join..join + 5).is_none());
    Ok(())
}

#[test]
fn optional_into_and_delete_target_analysis_preserve_source_references()
-> Result<(), Box<dyn std::error::Error>> {
    let source = "CREATE PROCEDURE p() BEGIN INSERT `admin`.`users` (id) VALUES (1); DELETE u FROM `admin`.`users` u WHERE u.id=1; END$$";
    let analysis = analyze_stored_routine(source, b"$$")?;
    assert!(analysis.sql.contains("INSERT INTO `admin`"));
    assert!(analysis.sql.contains("DELETE   FROM `admin`"));
    let references = statement_references(&analysis.sql)?;
    let mapped: Option<Vec<_>> = references
        .databases
        .iter()
        .map(|reference| {
            let span = analysis.source_span(reference.span.clone())?;
            Some((reference.name.as_str(), source.get(span)?))
        })
        .collect();
    assert_eq!(
        mapped,
        Some(vec![("admin", "`admin`"), ("admin", "`admin`")])
    );
    Ok(())
}

#[test]
fn temporary_table_drop_is_analyzed_without_changing_output()
-> Result<(), Box<dyn std::error::Error>> {
    let source = "CREATE PROCEDURE p() BEGIN DROP TEMPORARY TABLE IF EXISTS `admin`.`scratch`; CREATE TEMPORARY TABLE `admin`.`scratch` (id INT); END$$";
    let analysis = analyze_stored_routine(source, b"$$")?;
    assert!(analysis.sql.contains("DROP   TABLE"));
    let references = statement_references(&analysis.sql)?;
    let mapped: Option<Vec<_>> = references
        .databases
        .iter()
        .map(|reference| analysis.source_span(reference.span.clone()))
        .collect();
    assert!(mapped.is_some());
    assert_eq!(mapped.map(|spans| spans.len()), Some(2));
    Ok(())
}

#[test]
fn static_routine_statements_are_analyzed() -> Result<(), Box<dyn std::error::Error>> {
    for source in [
        "CREATE PROCEDURE p() BEGIN DELETE t FROM admin.t t; END$$",
        // The INSERT after a subquery condition is not a SELECT ... INTO target.
        "CREATE PROCEDURE p() BEGIN IF EXISTS (SELECT 1 FROM t) THEN INSERT INTO audit VALUES (1); END IF; END$$",
        "CREATE PROCEDURE p() BEGIN INSERT t VALUES (1); END$$",
        "CREATE PROCEDURE p() BEGIN INSERT IGNORE t VALUES (1); END$$",
        "CREATE PROCEDURE p() BEGIN INSERT LOW_PRIORITY t VALUES (1); END$$",
        "CREATE PROCEDURE p() BEGIN INSERT HIGH_PRIORITY t VALUES (1); END$$",
        "CREATE PROCEDURE p() BEGIN INSERT DELAYED t VALUES (1); END$$",
    ] {
        assert!(analyze_stored_routine(source, b"$$").is_ok());
    }
    Ok(())
}

#[test]
fn only_inert_empty_parentheses_are_masked() -> Result<(), Box<dyn std::error::Error>> {
    for function in [
        "CURRENT_DATE",
        "CURRENT_TIME",
        "CURRENT_TIMESTAMP",
        "CURRENT_USER",
        "LOCALTIME",
        "LOCALTIMESTAMP",
        "UTC_DATE",
        "UTC_TIME",
        "UTC_TIMESTAMP",
    ] {
        // After a database, the same word names a stored function. Hiding that
        // call would leave its database unmapped. The definer is a rewrite span.
        let source = format!(
            "CREATE DEFINER=CURRENT_USER() PROCEDURE p() BEGIN SELECT {function}(), admin.{function}(); END$$"
        );
        let analysis = analyze_stored_routine(&source, b"$$")?;
        assert_eq!(
            analysis.sql,
            format!(
                "CREATE DEFINER=CURRENT_USER() PROCEDURE p() BEGIN SELECT {function}  , admin.{function}(); END; "
            )
        );
        let references = statement_references(&analysis.sql)?;
        let [admin] = references.databases.as_slice() else {
            panic!("{function}: {references:?}");
        };
        let span = analysis
            .source_span(admin.span.clone())
            .ok_or("missing span")?;
        assert_eq!(source.get(span), Some("admin"));
    }
    Ok(())
}

// The statements of `rewards_report` in MySQL's Sakila sample database.
#[test]
fn sakila_report_procedure_is_imported_with_its_names_mapped()
-> Result<(), Box<dyn std::error::Error>> {
    let source = "USE sakila;
DELIMITER //
CREATE PROCEDURE rewards_report (
    IN min_purchases TINYINT UNSIGNED
    , IN min_amount DECIMAL(10,2)
    , OUT count_rewardees INT
)
LANGUAGE SQL
READS SQL DATA
COMMENT 'Provides a customizable report on best customers'
proc: BEGIN
    DECLARE month_start DATE;
    DECLARE month_end DATE;
    IF min_amount = 0.00 THEN
        SELECT 'Minimum amount must be > $0.00';
        LEAVE proc;
    END IF;
    SET month_start = DATE_SUB(CURRENT_DATE(), INTERVAL 1 MONTH);
    SET month_start = STR_TO_DATE(CONCAT(YEAR(month_start),'-',MONTH(month_start),'-01'),'%Y-%m-%d');
    SET month_end = LAST_DAY(month_start);
    CREATE TEMPORARY TABLE tmpCustomer (customer_id SMALLINT UNSIGNED NOT NULL PRIMARY KEY);
    INSERT INTO tmpCustomer (customer_id)
    SELECT p.customer_id
    FROM sakila.payment AS p
    WHERE DATE(p.payment_date) BETWEEN month_start AND month_end
    GROUP BY customer_id
    HAVING SUM(p.amount) > min_amount AND COUNT(customer_id) > min_purchases;
    SELECT COUNT(*) FROM tmpCustomer INTO count_rewardees;
    SELECT c.* FROM tmpCustomer AS t INNER JOIN customer AS c ON t.customer_id = c.customer_id;
    DROP TABLE tmpCustomer;
END //
DELIMITER ;
";
    let targets = BTreeMap::from([("sakila".to_owned(), "project_films".to_owned())]);
    let plan = preflight_dump(source.as_bytes(), &mut Cursor::new(source), &targets, None)?;
    assert_eq!(plan.skipped_routines, []);
    let mut output = Vec::new();
    write_transformed(source.as_bytes(), &mut output, plan.edits)?;
    assert_eq!(
        String::from_utf8(output)?,
        source.replace("sakila", "`project_films`")
    );
    Ok(())
}

#[test]
fn masked_parentheses_hide_neither_dynamic_sql_nor_calls() -> Result<(), Box<dyn std::error::Error>>
{
    let source = "USE admin;
DELIMITER $$
CREATE PROCEDURE refresh() BEGIN SELECT CURRENT_DATE(); PREPARE s FROM @sql; EXECUTE s; END$$
CREATE PROCEDURE nightly() BEGIN CALL refresh(); SELECT CURRENT_DATE(); END$$
";
    let targets = BTreeMap::from([("admin".to_owned(), "project_admin".to_owned())]);
    let plan = preflight_dump(source.as_bytes(), &mut Cursor::new(source), &targets, None)?;
    let name = |name: &str| RoutineName {
        database: "admin".to_owned(),
        name: name.to_owned(),
    };
    assert_eq!(
        plan.skipped_routines,
        [SkippedRoutine {
            kind: RoutineKind::Procedure,
            routine: name("refresh"),
            reason: "stored routine contains an unsupported or unsafe dynamic SQL statement"
                .to_owned(),
        }]
    );
    assert_eq!(
        plan.broken_callers,
        [BrokenCaller {
            kind: "procedure",
            object: name("nightly"),
            calls: name("refresh"),
        }]
    );
    Ok(())
}
