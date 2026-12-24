use std::ops::Range;

use squonk::ast::Resolver;
use squonk::ast::{Ident, ObjectName, Statement};
use squonk::dialect::{BuiltinDialect, MySql, tokenize_with_builtin};
use squonk::tokenizer::{Punctuation, Token, TokenKind};
use thiserror::Error;

use crate::reference::{token_identifier, verified_identifier};

/// A database-routing statement in a framed SQL chunk.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RoutingAction {
    Use,
    Create,
    Alter,
    Drop,
}

/// The source database name and exact source bytes to patch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RoutingReference {
    pub action: RoutingAction,
    pub name: String,
    pub span: Range<usize>,
}

#[derive(Debug, Error)]
pub enum RoutingError {
    #[error("unsupported MySQL statement: {message}")]
    UnsupportedSyntax { message: String },
    #[error("expected one SQL statement per delimiter. Check the DELIMITER setting")]
    MultipleStatements,
    #[error("database identifier has no verified source span")]
    InvalidSpan,
}

/// Inspect database routing with the MySQL parser and preserve its identifier span.
///
/// Other statement kinds return `None`; this does not authorize them for import.
pub fn routing_reference(source: &str) -> Result<Option<RoutingReference>, RoutingError> {
    let parsed = match squonk::parse_with(source, squonk::ParseConfig::new(MySql)) {
        Ok(parsed) => parsed,
        Err(error) => {
            if let Some(reference) = omitted_statement_reference(source)? {
                return Ok(Some(reference));
            }
            return Err(RoutingError::UnsupportedSyntax {
                message: error.to_string(),
            });
        }
    };
    let [statement] = parsed.statements() else {
        return Err(RoutingError::MultipleStatements);
    };
    let (action, identifier) = match statement {
        Statement::Use { use_statement, .. } => {
            (RoutingAction::Use, only_identifier(&use_statement.name)?)
        }
        Statement::CreateDatabase { .. } | Statement::CreateSchema { .. } => {
            let Some(name) = created_database(statement) else {
                return Ok(None);
            };
            (RoutingAction::Create, only_identifier(name)?)
        }
        Statement::AlterDatabaseOptions { alter, .. } => {
            let Some(identifier) = alter.name.as_ref() else {
                return Ok(None);
            };
            (RoutingAction::Alter, identifier)
        }
        Statement::DropDatabase { drop, .. } => (RoutingAction::Drop, &drop.name),
        _ => return Ok(None),
    };
    let start = identifier.meta.span.start() as usize;
    let end = identifier.meta.span.end() as usize;
    let Some(name) = parsed.resolver().try_resolve(identifier.sym) else {
        return Err(RoutingError::InvalidSpan);
    };
    if !verified_identifier(source, start..end, name) {
        return Err(RoutingError::InvalidSpan);
    }
    Ok(Some(RoutingReference {
        action,
        name: name.to_owned(),
        span: start..end,
    }))
}

/// Tokens immediately following semicolons, ignoring empty statements.
/// A final semicolon before a custom delimiter adds no statement.
pub(crate) fn after_semicolons(tokens: &[Token]) -> impl Iterator<Item = &Token> {
    let semicolon = TokenKind::Punctuation(Punctuation::Semicolon);
    tokens.windows(2).filter_map(move |pair| {
        (pair[0].kind == semicolon && pair[1].kind != semicolon).then_some(&pair[1])
    })
}

/// The database a `CREATE` or `DROP DATABASE` names, read from its tokens.
/// Preflight omits both statements, so options the parser cannot read, such as
/// `CHAR SET`, never run.
fn omitted_statement_reference(source: &str) -> Result<Option<RoutingReference>, RoutingError> {
    let tokens = tokenize_with_builtin(source, BuiltinDialect::MySql).map_err(|error| {
        RoutingError::UnsupportedSyntax {
            message: error.to_string(),
        }
    })?;
    let word = |index: usize| {
        tokens
            .get(index)
            .and_then(|token| source.get(token.span.start() as usize..token.span.end() as usize))
            .map(str::to_ascii_uppercase)
    };
    let action = match (word(0).as_deref(), word(1).as_deref()) {
        (Some("CREATE"), Some("DATABASE" | "SCHEMA")) => RoutingAction::Create,
        (Some("DROP"), Some("DATABASE" | "SCHEMA")) => RoutingAction::Drop,
        _ => return Ok(None),
    };
    // A custom delimiter can frame a second statement after the marker.
    // Omitting a trailing USE would silently redirect subsequent writes.
    if after_semicolons(&tokens).next().is_some() {
        return Err(RoutingError::MultipleStatements);
    }
    let mut index = 2;
    if word(index).as_deref() == Some("IF") {
        let expected: &[&str] = match action {
            RoutingAction::Create => &["IF", "NOT", "EXISTS"],
            _ => &["IF", "EXISTS"],
        };
        for keyword in expected {
            if word(index).as_deref() != Some(*keyword) {
                return Ok(None);
            }
            index += 1;
        }
    }
    let Some(token) = tokens.get(index) else {
        return Ok(None);
    };
    let Some(name) = token_identifier(source, token) else {
        return Ok(None);
    };
    let span = token.span.start() as usize..token.span.end() as usize;
    if !verified_identifier(source, span.clone(), &name) {
        return Err(RoutingError::InvalidSpan);
    }
    Ok(Some(RoutingReference { action, name, span }))
}

/// The database a `CREATE DATABASE` or `CREATE SCHEMA` creates. In MySQL the
/// two are synonyms; the parser reads the latter as a standard SQL schema.
fn created_database(statement: &Statement) -> Option<&ObjectName> {
    match statement {
        Statement::CreateDatabase { create, .. } => Some(&create.name),
        Statement::CreateSchema { schema, .. }
            if schema.authorization.is_none() && schema.elements.is_empty() =>
        {
            schema.name.as_ref()
        }
        _ => None,
    }
}

fn only_identifier(name: &ObjectName) -> Result<&Ident, RoutingError> {
    let [identifier] = name.0.as_slice() else {
        return Err(RoutingError::InvalidSpan);
    };
    Ok(identifier)
}
