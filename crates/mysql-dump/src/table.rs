use std::ops::ControlFlow;

use sqlparser::ast::{
    AlterTableOperation, ColumnDef, ColumnOption, CreateTableOptions, Expr, ObjectName,
    ObjectNamePart, SqlOption, Statement, TableConstraint, Visit, Visitor,
};
use sqlparser::dialect::MySqlDialect;
use sqlparser::parser::Parser;
use squonk::dialect::{BuiltinDialect, tokenize_with_builtin, tokenize_with_builtin_trivia};
use squonk::tokenizer::TriviaKind;
use thiserror::Error;

use crate::reference::DatabaseReference;
use crate::span::SourceLines;

const MAX_TABLE_BYTES: usize = 8 * 1024 * 1024;

#[derive(Debug, Error)]
pub enum TableError {
    #[error("table statement is too large to inspect")]
    TooLarge,
    #[error("unsupported CREATE TABLE syntax: {message}")]
    UnsupportedSyntax { message: String },
    #[error("expected exactly one CREATE TABLE statement")]
    WrongStatement,
    #[error("CREATE TABLE form has references outside its table and foreign-key names")]
    UnsupportedForm,
    #[error("database identifier has no verified source span")]
    InvalidSpan,
}

/// Find database qualifiers in a CREATE TABLE definition that Squonk may not
/// parse. The original source must still pass import policy before execution.
pub fn table_database_references(source: &str) -> Result<Vec<DatabaseReference>, TableError> {
    analyze_table(source, |_| {})
}

pub(crate) fn analyze_table(
    source: &str,
    mut collation: impl FnMut(&str),
) -> Result<Vec<DatabaseReference>, TableError> {
    if source.len() > MAX_TABLE_BYTES {
        return Err(TableError::TooLarge);
    }
    let source = &executable_comments_opened(source)?;
    let parsed = Parser::parse_sql(&MySqlDialect {}, source).map_err(|error| {
        TableError::UnsupportedSyntax {
            message: error.to_string(),
        }
    })?;
    let [Statement::CreateTable(create)] = parsed.as_slice() else {
        return Err(TableError::WrongStatement);
    };
    if create.query.is_some()
        || create.like.is_some()
        || create.clone.is_some()
        || create.location.is_some()
        || create.external
    {
        return Err(TableError::UnsupportedForm);
    }
    let options = match &create.table_options {
        CreateTableOptions::None => &[][..],
        CreateTableOptions::Plain(options) => options.as_slice(),
        _ => return Err(TableError::UnsupportedForm),
    };
    for option in options {
        let safe = match option {
            SqlOption::Comment(_) => true,
            SqlOption::KeyValue { key, value }
                if matches!(key.value.as_str(), "COLLATE" | "DEFAULT COLLATE") =>
            {
                match value {
                    Expr::Identifier(name) => collation(&name.value),
                    Expr::Value(value) => collation(
                        &value
                            .clone()
                            .into_string()
                            .ok_or(TableError::UnsupportedForm)?,
                    ),
                    _ => return Err(TableError::UnsupportedForm),
                }
                true
            }
            SqlOption::KeyValue { key, .. } => safe_table_option_name(&key.value),
            SqlOption::NamedParenthesizedList(engine) => {
                engine.key.value.eq_ignore_ascii_case("ENGINE")
                    && engine.values.is_empty()
                    && engine
                        .name
                        .as_ref()
                        .is_some_and(|name| safe_table_engine(&name.value))
            }
            _ => false,
        };
        if !safe {
            return Err(TableError::UnsupportedForm);
        }
    }
    let mut expression_check = ExpressionCheck;
    if let ControlFlow::Break(()) = parsed[0].visit(&mut expression_check) {
        return Err(TableError::UnsupportedForm);
    }
    let lines = SourceLines::new(source);
    let mut references = Vec::new();
    add_name(&mut references, &lines, &create.name)?;
    for constraint in &create.constraints {
        if let TableConstraint::ForeignKey(foreign_key) = constraint {
            add_name(&mut references, &lines, &foreign_key.foreign_table)?;
        }
    }
    for column in &create.columns {
        for option in &column.options {
            if let ColumnOption::Collation(name) = &option.option
                && let [ObjectNamePart::Identifier(name)] = name.0.as_slice()
            {
                collation(&name.value);
            }
        }
        column_references(&mut references, &lines, column)?;
    }
    references.sort_by_key(|reference| reference.span.start);
    references.dedup_by(|left, right| left.span == right.span);
    Ok(references)
}

/// Blank the markers of the executable comments MySQL runs, keeping their
/// content and every byte offset, so the parser checks what MySQL executes.
/// `mysqldump` writes column options such as `/*!80023 INVISIBLE */` this way.
/// A comment newer than the MySQL parser's bound stays unread, so it is refused.
fn executable_comments_opened(source: &str) -> Result<String, TableError> {
    let (_, trivia) =
        tokenize_with_builtin_trivia(source, BuiltinDialect::MySql).map_err(|error| {
            TableError::UnsupportedSyntax {
                message: error.to_string(),
            }
        })?;
    let mut opened = source.as_bytes().to_vec();
    for run in trivia.all() {
        let range = run.span().start() as usize..run.span().end() as usize;
        let Some(text) = source.get(range.clone()) else {
            return Err(TableError::InvalidSpan);
        };
        if run.kind() != TriviaKind::BlockComment || !(text.starts_with("/*!") || text == "*/") {
            continue;
        }
        if text.starts_with("/*!") && text.ends_with("*/") {
            return Err(TableError::UnsupportedForm);
        }
        for byte in &mut opened[range] {
            *byte = b' ';
        }
    }
    let opened = String::from_utf8(opened).map_err(|_| TableError::InvalidSpan)?;
    attributes_blanked(opened)
}

/// Blank column and key attributes SQLParser cannot read and that cannot
/// change what a table refers to: `ZEROFILL`, the legacy `VARCHAR(n) BINARY`
/// collation flag, and `VISIBLE`/`INVISIBLE` after a key's columns.
fn attributes_blanked(source: String) -> Result<String, TableError> {
    let tokens = tokenize_with_builtin(&source, BuiltinDialect::MySql).map_err(|error| {
        TableError::UnsupportedSyntax {
            message: error.to_string(),
        }
    })?;
    let text = |index: usize| {
        tokens
            .get(index)
            .and_then(|token| source.get(token.span.start() as usize..token.span.end() as usize))
            .unwrap_or_default()
    };
    let mut blank = Vec::new();
    for (index, token) in tokens.iter().enumerate() {
        let word = text(index);
        let after_parenthesis = index > 0 && text(index - 1) == ")";
        if word.eq_ignore_ascii_case("ZEROFILL")
            || (word.eq_ignore_ascii_case("BINARY") && after_parenthesis && text(index + 1) != "(")
            || ((word.eq_ignore_ascii_case("VISIBLE") || word.eq_ignore_ascii_case("INVISIBLE"))
                && after_parenthesis)
        {
            blank.push(token.span.start() as usize..token.span.end() as usize);
        }
    }
    let mut bytes = source.into_bytes();
    for range in blank {
        for byte in &mut bytes[range] {
            *byte = b' ';
        }
    }
    String::from_utf8(bytes).map_err(|_| TableError::InvalidSpan)
}

/// Find database qualifiers in an `ALTER TABLE` that Squonk does not parse,
/// such as the key and `MODIFY` changes phpMyAdmin writes after the data.
/// Only column, key and constraint changes are accepted.
pub fn alter_table_database_references(source: &str) -> Result<Vec<DatabaseReference>, TableError> {
    if source.len() > MAX_TABLE_BYTES {
        return Err(TableError::TooLarge);
    }
    let source = &executable_comments_opened(source)?;
    let parsed = Parser::parse_sql(&MySqlDialect {}, source).map_err(|error| {
        TableError::UnsupportedSyntax {
            message: error.to_string(),
        }
    })?;
    let [Statement::AlterTable(alter)] = parsed.as_slice() else {
        return Err(TableError::WrongStatement);
    };
    if alter.only
        || alter.location.is_some()
        || alter.on_cluster.is_some()
        || alter.table_type.is_some()
    {
        return Err(TableError::UnsupportedForm);
    }
    let lines = SourceLines::new(source);
    let mut references = Vec::new();
    add_name(&mut references, &lines, &alter.name)?;
    for operation in &alter.operations {
        match operation {
            AlterTableOperation::AddConstraint { constraint, .. } => {
                if let TableConstraint::ForeignKey(foreign_key) = constraint {
                    add_name(&mut references, &lines, &foreign_key.foreign_table)?;
                }
            }
            AlterTableOperation::AddColumn { column_def, .. } => {
                column_references(&mut references, &lines, column_def)?;
            }
            AlterTableOperation::ChangeColumn { options, .. }
            | AlterTableOperation::ModifyColumn { options, .. } => {
                for option in options {
                    if let ColumnOption::ForeignKey(foreign_key) = option {
                        add_name(&mut references, &lines, &foreign_key.foreign_table)?;
                    }
                }
            }
            AlterTableOperation::DropConstraint { .. }
            | AlterTableOperation::DropColumn { .. }
            | AlterTableOperation::DropPrimaryKey { .. }
            | AlterTableOperation::DropForeignKey { .. }
            | AlterTableOperation::DropIndex { .. }
            | AlterTableOperation::RenameColumn { .. }
            | AlterTableOperation::RenameConstraint { .. }
            | AlterTableOperation::AlterColumn { .. }
            | AlterTableOperation::Algorithm { .. }
            | AlterTableOperation::Lock { .. }
            | AlterTableOperation::AutoIncrement { .. } => {}
            _ => return Err(TableError::UnsupportedForm),
        }
    }
    if let ControlFlow::Break(()) = parsed[0].visit(&mut ExpressionCheck) {
        return Err(TableError::UnsupportedForm);
    }
    references.sort_by_key(|reference| reference.span.start);
    references.dedup_by(|left, right| left.span == right.span);
    Ok(references)
}

fn column_references(
    references: &mut Vec<DatabaseReference>,
    lines: &SourceLines<'_>,
    column: &ColumnDef,
) -> Result<(), TableError> {
    for option in &column.options {
        if let ColumnOption::ForeignKey(foreign_key) = &option.option {
            add_name(references, lines, &foreign_key.foreign_table)?;
        }
    }
    Ok(())
}

pub(crate) fn safe_table_option_name(name: &str) -> bool {
    [
        "AUTO_INCREMENT",
        "AVG_ROW_LENGTH",
        "CHARACTER SET",
        "CHARSET",
        "CHECKSUM",
        "COLLATE",
        "COMPRESSION",
        "DEFAULT CHARACTER SET",
        "DEFAULT CHARSET",
        "DEFAULT COLLATE",
        "DELAY_KEY_WRITE",
        "KEY_BLOCK_SIZE",
        "MAX_ROWS",
        "MIN_ROWS",
        "PACK_KEYS",
        "ROW_FORMAT",
        "STATS_AUTO_RECALC",
        "STATS_PERSISTENT",
        "STATS_SAMPLE_PAGES",
    ]
    .iter()
    .any(|allowed| name.eq_ignore_ascii_case(allowed))
}

pub(crate) fn safe_table_engine(name: &str) -> bool {
    ["INNODB", "MYISAM", "MEMORY", "CSV", "ARCHIVE"]
        .iter()
        .any(|allowed| name.eq_ignore_ascii_case(allowed))
}

struct ExpressionCheck;

impl Visitor for ExpressionCheck {
    type Break = ();

    fn pre_visit_expr(&mut self, expression: &Expr) -> ControlFlow<Self::Break> {
        match expression {
            Expr::CompoundIdentifier(_) => ControlFlow::Break(()),
            Expr::Function(function)
                if function.name.0.len() > 1
                    || function
                        .name
                        .0
                        .first()
                        .and_then(ObjectNamePart::as_ident)
                        .is_some_and(|name| name.value.eq_ignore_ascii_case("LOAD_FILE")) =>
            {
                ControlFlow::Break(())
            }
            _ => ControlFlow::Continue(()),
        }
    }
}

fn add_name(
    references: &mut Vec<DatabaseReference>,
    lines: &SourceLines<'_>,
    name: &ObjectName,
) -> Result<(), TableError> {
    let database = match name.0.as_slice() {
        [ObjectNamePart::Identifier(_)] => return Ok(()),
        [
            ObjectNamePart::Identifier(database),
            ObjectNamePart::Identifier(_),
        ] => database,
        _ => return Err(TableError::UnsupportedForm),
    };
    let span = lines.span(database).ok_or(TableError::InvalidSpan)?;
    references.push(DatabaseReference {
        name: database.value.clone(),
        span,
    });
    Ok(())
}
