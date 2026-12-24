use std::ops::Range;

use squonk::Parsed;
use squonk::ast::Resolver;
use squonk::ast::generated::Visit;
use squonk::ast::generated::visit::walk_expr;
use squonk::ast::{
    Definer, Expr, Ident, ObjectName, SetVariableAssignment, Statement, UpdateAssignment,
};
use squonk::dialect::MySql;
use squonk::tokenizer::{Token, TokenKind};
use thiserror::Error;

use crate::calls::{Caller, caller};

const MAX_ANALYSIS_BYTES: usize = 8 * 1024 * 1024;

/// Database qualifier found in a parsed SQL object reference.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DatabaseReference {
    pub name: String,
    pub span: Range<usize>,
}

/// Identifier references and explicit source accounts in one SQL statement.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StatementReferences {
    pub databases: Vec<DatabaseReference>,
    pub definers: Vec<Range<usize>>,
}

#[derive(Debug, Error)]
pub enum ReferenceError {
    #[error("statement is too large for AST analysis")]
    TooLarge,
    #[error("unsupported MySQL syntax: {message}")]
    UnsupportedSyntax { message: String },
    #[error("expected exactly one SQL statement")]
    MultipleStatements,
    #[error("database qualifier has no verified source span")]
    InvalidSpan,
}

/// Find database qualifiers in one AST-parseable statement. A caller may pass
/// a same-length analysis normalization, then apply these spans to the original
/// source only after verifying the original identifier bytes. This does not
/// authorize the statement for execution.
pub fn statement_references(source: &str) -> Result<StatementReferences, ReferenceError> {
    analyze_statement(source).map(|(references, _, _)| references)
}

/// Keep the parsed statement for policy checks so replay is authorized
/// against the same syntax tree that supplied the rewrite spans.
pub(crate) fn analyze_statement(
    source: &str,
) -> Result<(StatementReferences, Option<Caller>, Parsed), ReferenceError> {
    if source.len() > MAX_ANALYSIS_BYTES {
        return Err(ReferenceError::TooLarge);
    }
    let parsed = squonk::parse_with(source, squonk::ParseConfig::new(MySql)).map_err(|error| {
        ReferenceError::UnsupportedSyntax {
            message: error.to_string(),
        }
    })?;
    let [statement] = parsed.statements() else {
        return Err(ReferenceError::MultipleStatements);
    };
    let mut collector = ReferenceCollector {
        source,
        resolver: parsed.resolver(),
        references: StatementReferences::default(),
        invalid_span: false,
    };
    if !matches!(statement, Statement::Session { .. }) {
        collector.visit_statement(statement);
    }
    if collector.invalid_span {
        return Err(ReferenceError::InvalidSpan);
    }
    collector
        .references
        .databases
        .sort_by_key(|reference| reference.span.start);
    collector
        .references
        .databases
        .dedup_by(|left, right| left.span == right.span);
    collector.references.definers.sort_by_key(|span| span.start);
    collector.references.definers.dedup();
    Ok((
        collector.references,
        caller(source, parsed.resolver(), statement),
        parsed,
    ))
}

pub fn database_references(source: &str) -> Result<Vec<DatabaseReference>, ReferenceError> {
    Ok(statement_references(source)?.databases)
}

struct ReferenceCollector<'a> {
    source: &'a str,
    resolver: &'a dyn Resolver,
    references: StatementReferences,
    invalid_span: bool,
}

impl ReferenceCollector<'_> {
    fn add(&mut self, identifier: &Ident) {
        let span = identifier.meta.span.start() as usize..identifier.meta.span.end() as usize;
        let Some(name) = self.resolver.try_resolve(identifier.sym) else {
            self.invalid_span = true;
            return;
        };
        if !verified_identifier(self.source, span.clone(), name) {
            self.invalid_span = true;
            return;
        }
        self.references.databases.push(DatabaseReference {
            name: name.to_owned(),
            span,
        });
    }
}

/// Decode a MySQL name from a token. Keywords such as `count` can be names.
pub(crate) fn token_identifier(source: &str, token: &Token) -> Option<String> {
    let raw = source.get(token.span.start() as usize..token.span.end() as usize)?;
    match token.kind {
        TokenKind::Word | TokenKind::Keyword(_) => Some(raw.to_owned()),
        TokenKind::QuotedIdent => raw
            .strip_prefix('`')
            .and_then(|name| name.strip_suffix('`'))
            .map(|name| name.replace("``", "`")),
        _ => None,
    }
}

pub(crate) fn verified_identifier(
    source: impl AsRef<[u8]>,
    span: Range<usize>,
    name: &str,
) -> bool {
    let Some(raw) = source
        .as_ref()
        .get(span)
        .and_then(|bytes| std::str::from_utf8(bytes).ok())
    else {
        return false;
    };
    if raw.is_empty() {
        return false;
    }
    let decoded = if let Some(inner) = raw
        .strip_prefix('`')
        .and_then(|value| value.strip_suffix('`'))
    {
        inner.replace("``", "`")
    } else {
        raw.to_owned()
    };
    decoded == name
}

impl<'ast> Visit<'ast> for ReferenceCollector<'_> {
    fn visit_update_assignment(&mut self, assignment: &'ast UpdateAssignment) {
        match assignment {
            UpdateAssignment::Single { target, value, .. } => {
                // In `SET alias.column`, the first identifier is a table alias.
                // A database can only appear in a three-part target.
                if target.0.len() == 3
                    && let Some(database) = target.0.first()
                {
                    self.add(database);
                }
                self.visit_update_value(value);
            }
            UpdateAssignment::Tuple {
                targets, source, ..
            } => {
                for target in targets {
                    if target.0.len() == 3
                        && let Some(database) = target.0.first()
                    {
                        self.add(database);
                    }
                }
                self.visit_update_tuple_source(source);
            }
        }
    }

    fn visit_set_variable_assignment(&mut self, assignment: &'ast SetVariableAssignment) {
        // A SET target is a variable or, in a trigger, `NEW.column`; MySQL
        // never qualifies it with a database. Only the value can refer to one.
        match assignment {
            SetVariableAssignment::SystemVariable { value, .. } => {
                self.visit_set_variable_value(value);
            }
            SetVariableAssignment::UserVariable { value, .. } => self.visit_expr(value),
        }
    }

    fn visit_definer(&mut self, definer: &'ast Definer) {
        if let Definer::Account { meta, .. } = definer {
            let span = meta.span.start() as usize..meta.span.end() as usize;
            if span.start >= span.end || self.source.get(span.clone()).is_none() {
                self.invalid_span = true;
            } else {
                self.references.definers.push(span);
            }
        }
    }

    fn visit_object_name(&mut self, name: &'ast ObjectName) {
        if name.0.len() >= 2
            && let Some(database) = name.0.first()
        {
            self.add(database);
        }
    }

    fn visit_expr(&mut self, expression: &'ast Expr) {
        if let Expr::Column { name, .. } = expression {
            // `alias.column` is a two-part column reference, not a database.
            // Three-part names identify database.table.column in MySQL.
            if name.0.len() == 3
                && let Some(database) = name.0.first()
            {
                self.add(database);
            }
        } else {
            walk_expr(self, expression);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::verified_identifier;

    #[test]
    fn identifier_span_must_decode_to_the_reported_name() {
        let source = "`ad``min`";
        assert!(verified_identifier(source, 0..source.len(), "ad`min"));
        assert!(!verified_identifier(source, 0..source.len(), "other"));
        assert!(!verified_identifier(source, 1..source.len(), "ad`min"));
        assert!(!verified_identifier(source, 0..0, ""));
    }
}
