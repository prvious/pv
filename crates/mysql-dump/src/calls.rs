use squonk::ast::generated::Visit;
use squonk::ast::generated::visit::{walk_expr, walk_statement};
use squonk::ast::{Expr, ObjectName, Resolver, Statement};
use squonk::dialect::MySql;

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
    pub(crate) calls: Vec<RoutineCall>,
}

/// The object `source` defines and the routines it calls, or `None` when the
/// parser cannot read it or it defines nothing that calls routines.
pub(crate) fn caller(source: &str) -> Option<Caller> {
    let parsed = squonk::parse_with(source, squonk::ParseConfig::new(MySql)).ok()?;
    let [statement] = parsed.statements() else {
        return None;
    };
    let resolver = parsed.resolver();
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
        resolver,
        calls: Vec::new(),
    };
    collector.visit_statement(statement);
    Some(Caller {
        kind,
        database,
        name,
        calls: collector.calls,
    })
}

fn qualified(resolver: &dyn Resolver, name: &ObjectName) -> Option<(Option<String>, String)> {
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
        if let Expr::Function { call, .. } = expression {
            self.add(RoutineKind::Function, &call.name);
        }
        walk_expr(self, expression);
    }
}
