use mysql_dump::{
    Frame, Patch, TableError, alter_table_database_references, scan, table_database_references,
    write_patched,
};

#[test]
fn table_and_foreign_key_qualifiers_have_verified_byte_spans()
-> Result<(), Box<dyn std::error::Error>> {
    let source = "-- heading\r\nCREATE TABLE /* André */ `admin`.`children` (\r\n  `id` int NOT NULL,\r\n  `parent_id` int REFERENCES `third`.`roots` (`id`),\r\n  CONSTRAINT `fk` FOREIGN KEY (`id`) REFERENCES `other`.`parents` (`id`)\r\n) ENGINE=InnoDB COMMENT='admin.other';";
    let references = table_database_references(source)?;
    assert_eq!(references.len(), 3);
    assert_eq!(references[0].name, "admin");
    assert_eq!(references[1].name, "third");
    assert_eq!(references[2].name, "other");
    assert_eq!(source.get(references[0].span.clone()), Some("`admin`"));
    assert_eq!(source.get(references[1].span.clone()), Some("`third`"));
    assert_eq!(source.get(references[2].span.clone()), Some("`other`"));
    let patches = references.into_iter().map(|reference| Patch {
        range: reference.span.start as u64..reference.span.end as u64,
        expected: format!("`{}`", reference.name).into_bytes(),
        replacement: format!("`project_{}`", reference.name).into_bytes(),
    });
    let mut output = Vec::new();
    write_patched(source.as_bytes(), &mut output, patches)?;
    let output = String::from_utf8(output)?;
    assert!(output.contains("CREATE TABLE /* André */ `project_admin`.`children`"));
    assert!(output.contains("REFERENCES `project_third`.`roots`"));
    assert!(output.contains("REFERENCES `project_other`.`parents`"));
    assert!(output.contains("COMMENT='admin.other'"));
    Ok(())
}

#[test]
fn generated_dump_table_definitions_are_supported() -> Result<(), Box<dyn std::error::Error>> {
    let source = include_str!("../../../it/fixtures/mysql-import/8.4.9/databases.sql");
    let mut statements = Vec::new();
    scan(source.as_bytes(), |frame| {
        if let Frame::Sql { range, .. } = frame
            && let Some(statement) = source.get(range.start as usize..range.end as usize)
            && statement.contains("CREATE TABLE")
        {
            statements.push(statement);
        }
        Ok(())
    })?;
    assert!(!statements.is_empty());
    for statement in statements {
        assert!(table_database_references(statement).is_ok());
    }
    Ok(())
}

#[test]
fn unquoted_and_escaped_database_identifiers_are_verified() -> Result<(), Box<dyn std::error::Error>>
{
    let source = "CREATE TABLE admin.children (id int, FOREIGN KEY (id) REFERENCES `other``db`.parents(id));";
    let references = table_database_references(source)?;
    assert_eq!(references.len(), 2);
    assert_eq!(references[0].name, "admin");
    assert_eq!(source.get(references[0].span.clone()), Some("admin"));
    assert_eq!(references[1].name, "other`db");
    assert_eq!(source.get(references[1].span.clone()), Some("`other``db`"));
    Ok(())
}

#[test]
fn table_forms_dumps_write_are_supported() -> Result<(), Box<dyn std::error::Error>> {
    for source in [
        "CREATE TEMPORARY TABLE `admin`.`scratch` (id INT) ENGINE=InnoDB;",
        // Sakila and mysqldump put version-gated column options in comments.
        "CREATE TABLE `admin`.`address` (id INT, /*!50705 location GEOMETRY NOT NULL,*/ phone VARCHAR(20));",
        "CREATE TABLE `admin`.`t` (`id` bigint unsigned NOT NULL AUTO_INCREMENT /*!80023 INVISIBLE */, PRIMARY KEY (`id`));",
        "CREATE TABLE `admin`.`t` (`id` bigint(20) unsigned zerofill NOT NULL, password VARCHAR(40) BINARY DEFAULT NULL, KEY `k` (`id`) /*!80000 INVISIBLE */);",
    ] {
        let references = table_database_references(source)?;
        assert_eq!(references.len(), 1, "{source}");
        assert_eq!(references[0].name, "admin", "{source}");
        assert_eq!(source.get(references[0].span.clone()), Some("`admin`"));
    }
    Ok(())
}

#[test]
fn table_changes_phpmyadmin_writes_are_supported() -> Result<(), Box<dyn std::error::Error>> {
    for (source, databases) in [
        (
            "ALTER TABLE `admin`.`wp_posts` ADD PRIMARY KEY (`ID`), ADD KEY `post_name` (`post_name`(191)), ADD FULLTEXT KEY `f` (`post_content`);",
            &["admin"][..],
        ),
        (
            "ALTER TABLE `wp_posts` MODIFY `ID` bigint(20) UNSIGNED NOT NULL AUTO_INCREMENT, AUTO_INCREMENT=5;",
            &[],
        ),
        (
            "ALTER TABLE `orders` ADD CONSTRAINT `fk` FOREIGN KEY (`user_id`) REFERENCES `other`.`users` (`id`) ON DELETE CASCADE;",
            &["other"],
        ),
        (
            "ALTER TABLE staff DROP FOREIGN KEY fk_store, DROP FOREIGN KEY fk_address;",
            &[],
        ),
    ] {
        let references = alter_table_database_references(source)?;
        let names = references
            .iter()
            .map(|reference| reference.name.as_str())
            .collect::<Vec<_>>();
        assert_eq!(names, databases, "{source}");
    }
    for source in [
        "ALTER TABLE users RENAME TO other.users;",
        "ALTER TABLE users ENGINE=FEDERATED;",
        "ALTER TABLE users DISCARD TABLESPACE;",
        "ALTER TABLE users MODIFY c TEXT DEFAULT (LOAD_FILE('/etc/passwd'));",
    ] {
        assert!(alter_table_database_references(source).is_err(), "{source}");
    }
    Ok(())
}

#[test]
fn unsupported_table_forms_and_extra_statements_fail() {
    for source in [
        "CREATE TABLE t AS SELECT * FROM other.t;",
        "CREATE TABLE t (id int); DROP DATABASE other;",
        "CREATE TABLE t (id int CHECK (other.t.id > 0));",
        "CREATE TABLE t (id int CHECK (other.validate(id) > 0));",
        "CREATE TABLE t LIKE other.t;",
        "CREATE TABLE t (id INT) DATA DIRECTORY '/tmp/pv350-data';",
        "CREATE TABLE t (id INT) INDEX DIRECTORY '/tmp/pv350-index';",
        "CREATE TABLE t (id INT) ENGINE=FEDERATED CONNECTION='mysql://remote/db/t';",
        "CREATE TABLE t (id INT) TABLESPACE mysql;",
        "CREATE TABLE t (id INT) /*!50100 ENGINE=FEDERATED CONNECTION='mysql://remote/db/t' */;",
    ] {
        assert!(matches!(
            table_database_references(source),
            Err(TableError::UnsupportedForm | TableError::WrongStatement)
        ));
    }
}
