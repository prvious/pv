use std::collections::BTreeMap;

use squonk::ast::{
    Expr, Resolver, SessionStatement, SessionVariableKind, SetCharacterSetValue, SetNamesValue,
    SetParameterValue, SetVariableAssignment, SetVariableValue, Spanned, Statement,
    SystemVariableScope, SystemVariableScopeKind,
};
use squonk::dialect::{BuiltinDialect, MySql, tokenize_with_builtin};
use squonk::tokenizer::{Operator, Punctuation, Token, TokenKind};
use thiserror::Error;

/// Treatment of a parsed connection setup statement in the transformed dump.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionSetup {
    Keep,
    /// Restores a user variable the dump never saved. MySQL would read it as
    /// `NULL` and reject the statement, so the import omits it.
    Skip,
    /// Replication state from a source server with GTIDs. Only a replica needs
    /// it, and `GTID_PURGED` would change the shared server, so the import
    /// omits it.
    Replication,
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum SessionError {
    #[error("unsupported MySQL session setup: {message}")]
    UnsupportedSyntax { message: String },
    #[error("session setup changes server state or uses an unsafe expression")]
    UnsafeSetup,
}

/// Connection setup seen so far in one dump.
///
/// A dump saves connection variables into user variables and restores them
/// later. Tracking which variable each user variable saved lets a restore run
/// unchanged: it can only bring back a value this check already accepted.
#[derive(Debug, Default)]
pub struct SessionState {
    /// Lowercase user variable to the lowercase system variable it saved.
    saved: BTreeMap<String, String>,
}

impl SessionState {
    /// Classify one framed statement's connection setup using the MySQL AST.
    ///
    /// Call this for every executed statement in dump order. This is one
    /// preflight check, not authorization to run the rest of a dump. Callers
    /// must omit [`SessionSetup::Skip`] frames from executable output.
    pub fn setup(&mut self, source: &str) -> Result<Option<SessionSetup>, SessionError> {
        if replication_statement(source) {
            return Ok(Some(SessionSetup::Replication));
        }
        let parsed =
            squonk::parse_with(source, squonk::ParseConfig::new(MySql)).map_err(|error| {
                SessionError::UnsupportedSyntax {
                    message: error.to_string(),
                }
            })?;
        let [statement] = parsed.statements() else {
            return Err(SessionError::UnsupportedSyntax {
                message: "expected exactly one statement".to_owned(),
            });
        };
        let Statement::Session { session, .. } = statement else {
            return Ok(None);
        };
        let resolver = parsed.resolver();
        let text = |span: squonk::ast::Span| {
            source
                .get(span.start() as usize..span.end() as usize)
                .map(unquote)
        };
        match session.as_ref() {
            SessionStatement::SetNames { value, .. } => match value.as_ref() {
                SetNamesValue::Default { .. } => Ok(Some(SessionSetup::Keep)),
                SetNamesValue::Charset {
                    charset, collation, ..
                } => {
                    let charset_safe = parameter_text(charset, text).is_some_and(safe_charset);
                    let collation_safe = collation.as_ref().is_none_or(|collation| {
                        text(collation.meta.span).is_some_and(safe_collation)
                    });
                    if charset_safe && collation_safe {
                        Ok(Some(SessionSetup::Keep))
                    } else {
                        Err(SessionError::UnsafeSetup)
                    }
                }
            },
            SessionStatement::SetCharacterSet { value, .. } => match value.as_ref() {
                SetCharacterSetValue::Default { .. } => Ok(Some(SessionSetup::Keep)),
                SetCharacterSetValue::Charset { charset, .. }
                    if parameter_text(charset, text).is_some_and(safe_charset) =>
                {
                    Ok(Some(SessionSetup::Keep))
                }
                SetCharacterSetValue::Charset { .. } => Err(SessionError::UnsafeSetup),
            },
            SessionStatement::SetVariables { assignments, .. } => {
                let mut skip = false;
                for assignment in assignments {
                    match assignment {
                        SetVariableAssignment::SystemVariable {
                            scope, name, value, ..
                        } => {
                            let [name] = name.0.as_slice() else {
                                return Err(SessionError::UnsafeSetup);
                            };
                            let Some(name) = resolver.try_resolve(name.sym) else {
                                return Err(SessionError::UnsafeSetup);
                            };
                            let SetVariableValue::Expr { expr, .. } = value else {
                                return Err(SessionError::UnsafeSetup);
                            };
                            let name = name.to_ascii_lowercase();
                            if !connection_scope(*scope) || !CONNECTION_VARIABLES.contains(&&*name)
                            {
                                return Err(SessionError::UnsafeSetup);
                            }
                            if !self.assignment(&name, expr, resolver, text)? {
                                skip = true;
                            }
                        }
                        SetVariableAssignment::UserVariable { name, value, .. } => {
                            let Some(name) = resolver.try_resolve(name.sym) else {
                                return Err(SessionError::UnsafeSetup);
                            };
                            self.save(name.to_ascii_lowercase(), value, resolver)?;
                        }
                    }
                }
                if skip && assignments.len() != 1 {
                    return Err(SessionError::UnsafeSetup);
                }
                Ok(Some(if skip {
                    SessionSetup::Skip
                } else {
                    SessionSetup::Keep
                }))
            }
            _ => Err(SessionError::UnsafeSetup),
        }
    }

    /// Check one connection variable assignment. Returns false when it restores
    /// a user variable the dump never saved.
    fn assignment<'a>(
        &self,
        variable: &str,
        value: &Expr,
        resolver: &dyn Resolver,
        text: impl Fn(squonk::ast::Span) -> Option<&'a str>,
    ) -> Result<bool, SessionError> {
        let checked: fn(&str) -> bool = match variable {
            "character_set_client" | "character_set_results" => safe_charset,
            "collation_connection" => safe_collation,
            "sql_mode" => safe_sql_mode,
            _ => |_| true,
        };
        match value {
            Expr::Literal { literal, .. } if text(literal.meta.span).is_some_and(checked) => {
                Ok(true)
            }
            // A bare charset or collation name, as in `SET character_set_client = utf8mb4`.
            Expr::Column { name, .. } if variable != "sql_mode" => match name.0.as_slice() {
                [identifier] if text(identifier.meta.span).is_some_and(checked) => Ok(true),
                _ => Err(SessionError::UnsafeSetup),
            },
            Expr::SessionVariable {
                kind: SessionVariableKind::User,
                name,
                ..
            } => {
                let Some(user) = resolver.try_resolve(*name) else {
                    return Err(SessionError::UnsafeSetup);
                };
                match self.saved.get(&user.to_ascii_lowercase()) {
                    Some(saved) if saved == variable => Ok(true),
                    Some(_) => Err(SessionError::UnsafeSetup),
                    None => Ok(false),
                }
            }
            _ => Err(SessionError::UnsafeSetup),
        }
    }

    /// Record what a user variable now holds.
    fn save(
        &mut self,
        user: String,
        value: &Expr,
        resolver: &dyn Resolver,
    ) -> Result<(), SessionError> {
        let saved = match value {
            Expr::SessionVariable {
                kind: SessionVariableKind::System | SessionVariableKind::SystemSession,
                name,
                ..
            } => resolver
                .try_resolve(*name)
                .map(str::to_ascii_lowercase)
                .filter(|name| CONNECTION_VARIABLES.contains(&name.as_str())),
            Expr::SessionVariable {
                kind: SessionVariableKind::User,
                name,
                ..
            } => resolver
                .try_resolve(*name)
                .and_then(|name| self.saved.get(&name.to_ascii_lowercase()).cloned()),
            // Exporters only save values under these names; a literal is inert
            // because restoring an unsaved variable is skipped.
            Expr::Literal { .. } if user.starts_with("old_") || user.starts_with("saved_") => None,
            _ => return Err(SessionError::UnsafeSetup),
        };
        match saved {
            Some(saved) => self.saved.insert(user, saved),
            None => self.saved.remove(&user),
        };
        Ok(())
    }
}

/// Connection variables a dump may set for its own session.
const CONNECTION_VARIABLES: [&str; 8] = [
    "character_set_client",
    "character_set_results",
    "collation_connection",
    "time_zone",
    "unique_checks",
    "foreign_key_checks",
    "sql_mode",
    "sql_notes",
];

/// What `mysqldump` writes for a server with GTIDs: `SET @@SESSION.SQL_LOG_BIN`
/// around the dump and `SET @@GLOBAL.GTID_PURGED` at its start. MySQL joins
/// GTID_PURGED's adjacent strings, which the parser cannot read, so this
/// matches the statement's tokens: one assignment of plain values.
fn replication_statement(source: &str) -> bool {
    let Ok(tokens) = tokenize_with_builtin(source, BuiltinDialect::MySql) else {
        return false;
    };
    let text = |token: &Token| {
        source
            .get(token.span.start() as usize..token.span.end() as usize)
            .unwrap_or_default()
            .to_ascii_uppercase()
    };
    let tokens = match tokens.split_last() {
        Some((last, rest)) if last.kind == TokenKind::Punctuation(Punctuation::Semicolon) => rest,
        _ => &tokens[..],
    };
    let Some(equals) = tokens
        .iter()
        .position(|token| token.kind == TokenKind::Operator(Operator::Eq))
    else {
        return false;
    };
    let (target, value) = tokens.split_at(equals);
    let target = target.iter().map(text).collect::<Vec<_>>();
    let variable = match target
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>()
        .as_slice()
    {
        ["SET", variable] => (*variable).to_owned(),
        ["SET", scope, variable] => format!("@@{scope}.{variable}"),
        _ => return false,
    };
    matches!(
        variable.as_str(),
        "@@GLOBAL.GTID_PURGED" | "@@SESSION.SQL_LOG_BIN" | "@@SQL_LOG_BIN" | "SQL_LOG_BIN"
    ) && value.len() > 1
        && value[1..].iter().all(|token| {
            matches!(
                token.kind,
                TokenKind::String | TokenKind::Number | TokenKind::Variable
            )
        })
}

fn connection_scope(scope: SystemVariableScope) -> bool {
    matches!(
        scope,
        SystemVariableScope::Implicit
            | SystemVariableScope::AtAt
            | SystemVariableScope::Keyword(
                SystemVariableScopeKind::Session | SystemVariableScopeKind::Local
            )
            | SystemVariableScope::AtAtScoped(
                SystemVariableScopeKind::Session | SystemVariableScopeKind::Local
            )
    )
}

fn parameter_text<'a>(
    value: &SetParameterValue,
    text: impl Fn(squonk::ast::Span) -> Option<&'a str>,
) -> Option<&'a str> {
    match value {
        SetParameterValue::Literal { .. } | SetParameterValue::Name { .. } => text(value.span()),
        _ => None,
    }
}

fn unquote(raw: &str) -> &str {
    ['\'', '"', '`']
        .iter()
        .find_map(|quote| {
            raw.strip_prefix(*quote)
                .and_then(|inner| inner.strip_suffix(*quote))
        })
        .unwrap_or(raw)
}

/// Character sets that lex SQL the same way as preflight. Multibyte sets such
/// as GBK can hide a quote inside a character, so MySQL would read different
/// statements than the ones checked here.
fn safe_charset(name: &str) -> bool {
    ["utf8mb4", "utf8mb3", "utf8", "latin1"]
        .iter()
        .any(|safe| name.eq_ignore_ascii_case(safe))
}

fn safe_collation(name: &str) -> bool {
    name.split_once('_')
        .is_some_and(|(charset, _)| safe_charset(charset))
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
}

fn safe_sql_mode(value: &str) -> bool {
    value.is_empty()
        || value.split(',').all(|mode| {
            matches!(
                mode.to_ascii_uppercase().as_str(),
                "NO_AUTO_VALUE_ON_ZERO"
                    | "ONLY_FULL_GROUP_BY"
                    | "STRICT_TRANS_TABLES"
                    | "STRICT_ALL_TABLES"
                    | "ALLOW_INVALID_DATES"
                    | "TRADITIONAL"
                    | "NO_ZERO_IN_DATE"
                    | "NO_ZERO_DATE"
                    | "ERROR_FOR_DIVISION_BY_ZERO"
                    | "NO_ENGINE_SUBSTITUTION"
            )
        })
}
