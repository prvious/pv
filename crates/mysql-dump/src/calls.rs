use std::ops::Range;

use squonk::ast::generated::Visit;
use squonk::ast::generated::visit::{walk_expr, walk_statement};
use squonk::ast::{Expr, ObjectName, Resolver, Statement};

use crate::routine::RoutineKind;

/// A stored routine named by a `CALL` or by a function call.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RoutineCall {
    pub(crate) kind: RoutineKind,
    pub(crate) database: Option<String>,
    pub(crate) name: String,
}

/// A view, trigger, event or routine, and the stored routines it calls.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Caller {
    pub(crate) kind: &'static str,
    pub(crate) database: Option<String>,
    pub(crate) name: String,
    /// Whether the statement is `CREATE OR REPLACE VIEW`.
    pub(crate) replaces_view: bool,
    pub(crate) calls: Vec<RoutineCall>,
}

/// Collect calls from the same parsed statement as the database references.
pub(crate) fn caller(
    source: &str,
    resolver: &dyn Resolver,
    statement: &Statement,
) -> Option<Caller> {
    let (kind, name) = match statement {
        Statement::CreateView { view, .. } => ("view", &view.name),
        Statement::CreateStoredTrigger { create, .. } => ("trigger", &create.name),
        Statement::CreateEvent { create, .. } => ("event", &create.name),
        Statement::CreateProcedure { create, .. } => ("procedure", &create.name),
        Statement::CreateFunction { create, .. } => ("function", &create.name),
        _ => return None,
    };
    let (database, name) = qualified(resolver, name)?;
    let mut collector = Collector {
        source,
        resolver,
        calls: Vec::new(),
    };
    collector.visit_statement(statement);
    Some(Caller {
        kind,
        database,
        name,
        replaces_view: matches!(statement, Statement::CreateView { view, .. } if view.or_replace),
        calls: collector.calls,
    })
}

pub(crate) fn qualified(
    resolver: &dyn Resolver,
    name: &ObjectName,
) -> Option<(Option<String>, String)> {
    let parts = name
        .0
        .iter()
        .map(|part| resolver.try_resolve(part.sym))
        .collect::<Option<Vec<_>>>()?;
    match parts.as_slice() {
        [name] => Some((None, (*name).to_owned())),
        [database, name] => Some((Some((*database).to_owned()), (*name).to_owned())),
        _ => None,
    }
}

struct Collector<'a> {
    source: &'a str,
    resolver: &'a dyn Resolver,
    calls: Vec<RoutineCall>,
}

impl Collector<'_> {
    fn add(&mut self, kind: RoutineKind, name: &ObjectName) {
        if let Some((database, name)) = qualified(self.resolver, name) {
            self.calls.push(RoutineCall {
                kind,
                database,
                name,
            });
        }
    }
}

impl<'ast> Visit<'ast> for Collector<'_> {
    fn visit_statement(&mut self, statement: &'ast Statement) {
        if let Statement::Call { call, .. } = statement {
            self.add(RoutineKind::Procedure, &call.name);
        }
        walk_statement(self, statement);
    }

    fn visit_expr(&mut self, expression: &'ast Expr) {
        if let Expr::Function { call, .. } = expression
            && !matches!(call.name.0.as_slice(), [name] if {
                let span = name.meta.span;
                native_call(self.source, span.start() as usize..span.end() as usize)
            })
        {
            self.add(RoutineKind::Function, &call.name);
        }
        walk_expr(self, expression);
    }
}
/// A known native function with an unquoted, unqualified name and an
/// adjacent parenthesis, regardless of the server's IGNORE_SPACE setting.
pub(crate) fn native_call(source: &str, name: Range<usize>) -> bool {
    source.get(name.start..=name.end).is_some_and(|spelling| {
        [
            "COUNT(",
            "MAX(",
            "MIN(",
            "AVG(",
            "SUM(",
            "DATABASE(",
            "VERSION(",
            "NOW(",
            "COALESCE(",
            "IFNULL(",
            "PI(",
        ]
        .iter()
        .any(|native| spelling.eq_ignore_ascii_case(native))
    })
}
