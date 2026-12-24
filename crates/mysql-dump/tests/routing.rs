use mysql_dump::{RoutingAction, routing_reference};

#[test]
fn routing_names_have_verified_source_spans() -> Result<(), Box<dyn std::error::Error>> {
    for (source, action, name, bytes) in [
        ("USE `admin`;", RoutingAction::Use, "admin", "`admin`"),
        (
            "CREATE DATABASE IF NOT EXISTS `Mixed-Name`;",
            RoutingAction::Create,
            "Mixed-Name",
            "`Mixed-Name`",
        ),
        // Sakila, MySQL's own sample database, starts with these.
        (
            "CREATE SCHEMA sakila;",
            RoutingAction::Create,
            "sakila",
            "sakila",
        ),
        (
            "DROP SCHEMA IF EXISTS sakila;",
            RoutingAction::Drop,
            "sakila",
            "sakila",
        ),
        (
            "ALTER DATABASE `analytics` DEFAULT CHARACTER SET utf8mb4;",
            RoutingAction::Alter,
            "analytics",
            "`analytics`",
        ),
        (
            "DROP DATABASE IF EXISTS `admin`;",
            RoutingAction::Drop,
            "admin",
            "`admin`",
        ),
    ] {
        let Some(reference) = routing_reference(source)? else {
            return Err("expected routing reference".into());
        };
        assert_eq!(reference.action, action);
        assert_eq!(reference.name, name);
        assert_eq!(&source[reference.span], bytes);
    }
    Ok(())
}

#[test]
fn generated_create_database_options_are_routing_only() -> Result<(), Box<dyn std::error::Error>> {
    for name in ["admin", "report/*!40100 name*/"] {
        let quoted = format!("`{name}`");
        let source = format!(
            "CREATE DATABASE /*!32312 IF NOT EXISTS*/ {quoted} /*!40100 DEFAULT CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_ai_ci */ /*!80016 DEFAULT ENCRYPTION='N' */;"
        );
        let Some(reference) = routing_reference(&source)? else {
            return Err("expected database marker".into());
        };
        assert_eq!(reference.action, RoutingAction::Create);
        assert_eq!(reference.name, name);
        assert_eq!(&source[reference.span], quoted);
    }

    // MySQL's world sample writes options the parser cannot read. Preflight
    // omits the statement, so only its name matters.
    for source in [
        "CREATE DATABASE `admin` DEFAULT CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_ai_ci DEFAULT ENCRYPTION='N';",
        "CREATE DATABASE admin CHAR SET utf8mb4 COLLATE utf8mb4_0900_ai_ci;",
        "CREATE SCHEMA IF NOT EXISTS `admin` DEFAULT CHARACTER SET latin1 ;",
    ] {
        let Some(reference) = routing_reference(source)? else {
            return Err("expected database marker".into());
        };
        assert_eq!(reference.action, RoutingAction::Create, "{source}");
        assert_eq!(reference.name, "admin", "{source}");
    }
    Ok(())
}
