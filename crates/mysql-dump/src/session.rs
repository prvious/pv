use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;

use squonk::ast::{
    Expr, LiteralKind, Resolver, SessionStatement, SessionVariableKind, SetCharacterSetValue,
    SetNamesValue, SetParameterValue, SetVariableAssignment, SetVariableValue, Span, Spanned,
    Statement, Symbol, SystemVariableScope, SystemVariableScopeKind, TransactionStatement,
};
use squonk::dialect::{BuiltinDialect, MySql, tokenize_with_builtin};
use squonk::tokenizer::{Operator, Punctuation, Token, TokenKind};

use crate::table::safe_table_engine;
use thiserror::Error;

/// Treatment of a parsed connection setup statement in the transformed dump.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SessionSetup {
    Keep,
    /// Keep the statement with these byte ranges replaced. A `sql_mode` value
    /// loses modes MySQL 8 removed, which it would otherwise reject.
    Rewrite(Vec<(Range<usize>, String)>),
    /// Omit a restore from an unset or `NULL` user variable or
    /// an exporter adjustment to server statistics or event scheduling.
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
    #[error(
        "a trigger or stored routine could change a session value used after a write. Export with explicit settings and transaction boundaries"
    )]
    AmbiguousRestore,
    #[error(
        "cannot check the session effects of a routine outside the planned databases. Use a fresh allocation or export with explicit settings and transaction boundaries"
    )]
    ExternalRoutine,
}

/// Connection setup seen so far in one dump.
///
/// A dump saves connection settings in user variables and restores them later.
/// Track the source setting or literal so restores get the same checks as
/// direct assignments. An unset user variable reads as `NULL`.
#[derive(Debug, Default)]
pub struct SessionState {
    saved: BTreeMap<String, Save>,
    last_write: Option<u64>,
    pub(crate) read_after_write: BTreeMap<SessionInput, u64>,
    pub(crate) release: Option<u64>,
    manual_commit: bool,
    transaction_start: Option<u64>,
    tables_locked: bool,
    pending_write: Option<PendingWrite>,
}

#[derive(Debug)]
struct Save {
    value: Option<SavedVariable>,
    last_write: Option<u64>,
}

/// A value preflight relies on that a trigger or stored routine can change
/// on the replay connection. Even a rolled-back write can leave it changed.
#[derive(Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) enum SessionInput {
    User(String),
    Chain,
    Release,
}

/// Identify writes in imported definitions and in the bodies MySQL returns
/// for existing objects. A plain read of an exporter variable is harmless.
pub(crate) fn stored_session_changes(source: &str, tokens: &[Token]) -> BTreeSet<SessionInput> {
    let text = |token: &Token| &source[token.span.start() as usize..token.span.end() as usize];
    let mut changes = BTreeSet::new();
    for statement in
        tokens.split(|token| token.kind == TokenKind::Punctuation(Punctuation::Semicolon))
    {
        let mut words = statement.iter().map(text).peekable();
        let mut in_call = false;
        let mut into_list = false;
        let mut assignment = false;
        while let Some(word) = words.next() {
            if word.eq_ignore_ascii_case("INTO") {
                into_list = true;
                continue;
            }
            if word == "," {
                continue;
            }
            in_call |= word.eq_ignore_ascii_case("CALL");
            assignment |=
                word.eq_ignore_ascii_case("SET") || word.eq_ignore_ascii_case("DIAGNOSTICS");
            if let Some(user) = word.strip_prefix('@').filter(|name| !name.starts_with('@')) {
                // Squonk splits quoted names into '@' and the following token.
                let name = if user.is_empty() {
                    unquote(words.next().unwrap_or_default())
                } else {
                    user
                };
                // A CALL argument can be OUT or INOUT. SELECT INTO can
                // assign a list of local variables and user variables.
                if in_call
                    || into_list
                    || words.peek() == Some(&":=")
                    || (assignment && words.peek() == Some(&"="))
                {
                    changes.insert(SessionInput::User(name.to_ascii_lowercase()));
                }
            }
            into_list &= words.peek() == Some(&",");
            // Squonk emits @@session.name as one token. Only a complete
            // numeric literal tells us which default can change.
            let setting = word.strip_prefix("@@").unwrap_or(word);
            let setting = setting.rsplit_once('.').map_or(setting, |(_, name)| name);
            if assignment
                && unquote(setting).eq_ignore_ascii_case("completion_type")
                && matches!(words.peek(), Some(&"=" | &":="))
            {
                let mut rhs = words.clone().skip(1);
                match (rhs.next(), rhs.next()) {
                    (Some("0"), None | Some(",")) => {}
                    (Some("1"), None | Some(",")) => {
                        changes.insert(SessionInput::Chain);
                    }
                    (Some("2"), None | Some(",")) => {
                        changes.insert(SessionInput::Release);
                    }
                    _ => changes.extend([SessionInput::Chain, SessionInput::Release]),
                }
            }
        }
    }
    changes
}

#[derive(Debug)]
struct PendingWrite {
    offset: u64,
    // An implicit commit after this point also covers this write. With
    // autocommit on, ending the explicit transaction before the write suffices.
    commit_after: u64,
    // The same boundary for the first write. Removing a commit after it
    // can make ROLLBACK undo rows that the original dump would retain.
    rollback_after: u64,
}

/// Omitting the statement at `offset` is safe before a rollback if another
/// commit covers the same writes. See [`PendingWrite`] for the boundary.
#[derive(Clone, Copy, Debug)]
pub(crate) struct ImplicitCommit {
    pub offset: u64,
    pub commit_after: u64,
}

#[derive(Clone, Debug)]
enum SavedVariable {
    Autocommit(bool),
    Other(String),
    Literal(CheckedLiteral),
}

/// Exporters can copy a user variable before the destination setting is
/// known. Keep the checks for each setting, not the potentially large value.
#[derive(Clone, Debug)]
struct CheckedLiteral {
    autocommit: Option<bool>,
    collation: Option<String>,
    charset: bool,
    storage_engine: bool,
    sql_mode: bool,
}

impl CheckedLiteral {
    fn new(value: &str) -> Self {
        Self {
            autocommit: match value.to_ascii_lowercase().as_str() {
                "0" | "off" | "false" => Some(false),
                "1" | "on" | "true" => Some(true),
                _ => None,
            },
            collation: safe_collation(value).then(|| value.to_owned()),
            charset: safe_charset(value),
            storage_engine: safe_table_engine(value),
            sql_mode: compatible_sql_mode(value),
        }
    }

    fn assign(&self, variable: &str) -> Result<Assignment, SessionError> {
        match variable {
            "autocommit" => self.autocommit.map(Assignment::Autocommit),
            "collation_connection" => self.collation.clone().map(Assignment::Collation),
            "character_set_client" | "character_set_results" => {
                self.charset.then_some(Assignment::Keep)
            }
            "default_storage_engine" => self.storage_engine.then_some(Assignment::Keep),
            "sql_mode" => self.sql_mode.then_some(Assignment::Keep),
            _ => Some(Assignment::Keep),
        }
        .ok_or(SessionError::UnsafeSetup)
    }
}

impl SessionState {
    pub(crate) fn write(&mut self, offset: u64) {
        self.last_write = Some(offset);
        let commit_after = match (self.manual_commit, self.transaction_start) {
            (true, _) => offset,
            (false, Some(start)) => start,
            (false, None) => return,
        };
        self.pending_write = Some(PendingWrite {
            offset,
            commit_after,
            rollback_after: self
                .pending_write
                .as_ref()
                .map_or(commit_after, |write| write.rollback_after),
        });
    }

    pub(crate) fn implicit_commit(&self, offset: u64) -> Option<ImplicitCommit> {
        self.pending_write
            .as_ref()
            .map(|write| write.commit_after)
            .or(self.transaction_start)
            .map(|commit_after| ImplicitCommit {
                offset,
                commit_after,
            })
    }

    pub(crate) fn uncommitted_write(&self, last_drop: Option<u64>) -> Option<u64> {
        self.pending_write
            .as_ref()
            .filter(|write| last_drop.is_none_or(|drop| drop < write.commit_after))
            .map(|write| write.offset)
    }

    pub(crate) fn end_transaction(&mut self) {
        self.pending_write = None;
        self.transaction_start = None;
    }

    /// For a rollback, return the point after which an omitted implicit
    /// commit would change which rows survive.
    pub(crate) fn transaction(
        &mut self,
        transaction: &TransactionStatement,
        offset: u64,
    ) -> Option<u64> {
        let rollback_after = match transaction {
            TransactionStatement::Rollback { .. } => self
                .pending_write
                .as_ref()
                .map(|write| write.rollback_after),
            _ => None,
        };
        match transaction {
            TransactionStatement::Begin { .. } => {
                self.end_transaction();
                self.transaction_start = Some(offset);
                self.tables_locked = false;
            }
            TransactionStatement::Commit { chain, release, .. }
            | TransactionStatement::Rollback {
                chain,
                release,
                to_savepoint: None,
                ..
            } => {
                if *release == Some(true) {
                    self.release = Some(offset);
                }
                // AND NO CHAIN and NO RELEASE override independent defaults.
                if let Some(write) = self.last_write {
                    if chain.is_none() {
                        self.read_after_write.insert(SessionInput::Chain, write);
                    }
                    if release.is_none() {
                        self.read_after_write.insert(SessionInput::Release, write);
                    }
                }
                self.end_transaction();
                self.transaction_start = (*chain == Some(true)).then_some(offset);
            }
            // Rolling back to a savepoint leaves the transaction open.
            _ => {}
        }
        rollback_after
    }

    pub(crate) fn lock_tables(&mut self, lock: bool) {
        // UNLOCK TABLES commits only when releasing actual table locks.
        if lock || self.tables_locked {
            self.end_transaction();
        }
        self.tables_locked = lock;
    }

    /// Classify one framed statement's connection setup using the MySQL AST.
    ///
    /// Check `SET` statements in dump order. Omit [`SessionSetup::Skip`]
    /// and [`SessionSetup::Replication`] frames from executable output.
    pub fn setup(
        &mut self,
        source: &str,
        mut require_collation: impl FnMut(&str),
    ) -> Result<Option<SessionSetup>, SessionError> {
        if let Some(setup) = omitted_setup(source) {
            return Ok(Some(setup));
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
                    if !parameter_text(charset, text).is_some_and(safe_charset) {
                        return Err(SessionError::UnsafeSetup);
                    }
                    if let Some(collation) = collation {
                        let name = text(collation.meta.span)
                            .filter(|name| safe_collation(name))
                            .ok_or(SessionError::UnsafeSetup)?;
                        require_collation(name);
                    }
                    Ok(Some(SessionSetup::Keep))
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
                let mut rewrites = Vec::new();
                // MySQL evaluates every right-hand side before changing any
                // variables. Stage just this SET's changes, not the saved map.
                let mut saves = Vec::new();
                let mut manual_commit = self.manual_commit;
                let mut commits = false;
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
                            if assignments.len() == 1
                                && event_scheduler_on(*scope, &name, expr, source)
                            {
                                return Ok(Some(SessionSetup::Skip));
                            }
                            if !connection_scope(*scope) || !CONNECTION_VARIABLES.contains(&&*name)
                            {
                                return Err(SessionError::UnsafeSetup);
                            }
                            match self.assignment(&name, expr, resolver, source)? {
                                Assignment::Keep => {}
                                Assignment::Collation(name) => require_collation(&name),
                                Assignment::Autocommit(enabled) => {
                                    commits |= enabled && manual_commit;
                                    manual_commit = !enabled;
                                }
                                Assignment::Unsaved => skip = true,
                                Assignment::Rewrite(span, value) => rewrites.push((span, value)),
                            }
                        }
                        SetVariableAssignment::UserVariable { name, value, .. } => {
                            let Some(name) = resolver.try_resolve(name.sym) else {
                                return Err(SessionError::UnsafeSetup);
                            };
                            let user = name.to_ascii_lowercase();
                            let saved = self.saved_value(&user, value, resolver, text)?;
                            saves.push((user, saved));
                        }
                    }
                }
                if skip && assignments.len() != 1 {
                    return Err(SessionError::UnsafeSetup);
                }
                for (user, saved) in saves {
                    self.saved.insert(
                        user,
                        Save {
                            value: saved,
                            last_write: self.last_write,
                        },
                    );
                }
                if commits {
                    self.end_transaction();
                }
                self.manual_commit = manual_commit;
                Ok(Some(if skip {
                    SessionSetup::Skip
                } else if rewrites.is_empty() {
                    SessionSetup::Keep
                } else {
                    SessionSetup::Rewrite(rewrites)
                }))
            }
            _ => Err(SessionError::UnsafeSetup),
        }
    }

    fn read_saved(&mut self, name: &str) -> Option<&SavedVariable> {
        let name = name.to_ascii_lowercase();
        let saved = self.saved.get(&name);
        // An unset variable can also be changed, affecting a fallback or
        // causing preflight to omit a restore that would actually run.
        if let Some(write) = self.last_write
            && saved.is_none_or(|save| save.last_write != self.last_write)
        {
            self.read_after_write
                .insert(SessionInput::User(name), write);
        }
        saved.and_then(|save| save.value.as_ref())
    }

    /// Check one connection variable assignment.
    fn assignment(
        &mut self,
        variable: &str,
        value: &Expr,
        resolver: &dyn Resolver,
        source: &str,
    ) -> Result<Assignment, SessionError> {
        let raw = |span: Span| source.get(span.start() as usize..span.end() as usize);
        let text = |span: Span| raw(span).map(unquote);
        let literal_assignment = |value: &str| CheckedLiteral::new(value).assign(variable);
        let mut restore = |user: Symbol| {
            let user = resolver
                .try_resolve(user)
                .ok_or(SessionError::UnsafeSetup)?;
            match self.read_saved(user) {
                Some(SavedVariable::Autocommit(enabled)) if variable == "autocommit" => {
                    Ok(Assignment::Autocommit(*enabled))
                }
                Some(SavedVariable::Other(saved)) if saved == variable => Ok(Assignment::Keep),
                Some(SavedVariable::Literal(value)) => value.assign(variable),
                Some(_) => Err(SessionError::UnsafeSetup),
                None => Ok(Assignment::Unsaved),
            }
        };
        match value {
            Expr::Literal { literal, .. } => {
                let span = literal.meta.span;
                let value = text(span).ok_or(SessionError::UnsafeSetup)?;
                if variable == "sql_mode" {
                    return match sql_mode(value) {
                        Mode::Safe => Ok(Assignment::Keep),
                        Mode::Without(kept) => {
                            let quote = raw(span)
                                .and_then(|raw| raw.get(..1))
                                .ok_or(SessionError::UnsafeSetup)?;
                            Ok(Assignment::Rewrite(
                                span.start() as usize..span.end() as usize,
                                format!("{quote}{kept}{quote}"),
                            ))
                        }
                        Mode::Unsafe => Err(SessionError::UnsafeSetup),
                    };
                }
                literal_assignment(value)
            }
            // A bare name, as in `SET character_set_client = utf8mb4`.
            Expr::Column { name, .. } if variable != "sql_mode" => match name.0.as_slice() {
                [identifier] => {
                    literal_assignment(text(identifier.meta.span).ok_or(SessionError::UnsafeSetup)?)
                }
                _ => Err(SessionError::UnsafeSetup),
            },
            Expr::SessionVariable {
                kind: SessionVariableKind::User,
                name,
                ..
            } => restore(*name),
            // HeidiSQL restores with a fallback, as in
            // `SET SQL_MODE=IFNULL(@OLD_SQL_MODE, '')`. Either value must be safe.
            Expr::Function { call, .. } => {
                let [function] = call.name.0.as_slice() else {
                    return Err(SessionError::UnsafeSetup);
                };
                let function = resolver
                    .try_resolve(function.sym)
                    .map(str::to_ascii_lowercase)
                    .ok_or(SessionError::UnsafeSetup)?;
                let arguments = call
                    .args
                    .iter()
                    .map(|argument| &argument.value)
                    .collect::<Vec<_>>();
                let (user, fallback) = match (function.as_str(), arguments.as_slice()) {
                    (
                        "ifnull" | "coalesce",
                        [
                            Expr::SessionVariable {
                                kind: SessionVariableKind::User,
                                name,
                                ..
                            },
                            fallback,
                        ],
                    ) => (*name, *fallback),
                    (
                        "if",
                        [
                            Expr::IsNull {
                                expr,
                                negated: false,
                                ..
                            },
                            fallback,
                            Expr::SessionVariable {
                                kind: SessionVariableKind::User,
                                name,
                                ..
                            },
                        ],
                    ) if matches!(
                        expr.as_ref(),
                        Expr::SessionVariable { kind: SessionVariableKind::User, name: tested, .. }
                            if tested == name
                    ) =>
                    {
                        (*name, *fallback)
                    }
                    _ => return Err(SessionError::UnsafeSetup),
                };
                let Expr::Literal { literal, .. } = fallback else {
                    return Err(SessionError::UnsafeSetup);
                };
                let fallback =
                    literal_assignment(text(literal.meta.span).ok_or(SessionError::UnsafeSetup)?)?;
                match restore(user)? {
                    Assignment::Unsaved => Ok(fallback),
                    restored => Ok(restored),
                }
            }
            _ => Err(SessionError::UnsafeSetup),
        }
    }

    fn saved_value<'a>(
        &mut self,
        user: &str,
        value: &Expr,
        resolver: &dyn Resolver,
        text: impl Fn(Span) -> Option<&'a str>,
    ) -> Result<Option<SavedVariable>, SessionError> {
        let saved = match value {
            Expr::SessionVariable {
                kind: SessionVariableKind::System | SessionVariableKind::SystemSession,
                name,
                ..
            } => resolver
                .try_resolve(*name)
                .map(str::to_ascii_lowercase)
                .map(|name| {
                    if name == "autocommit" {
                        SavedVariable::Autocommit(!self.manual_commit)
                    } else {
                        SavedVariable::Other(name)
                    }
                }),
            Expr::SessionVariable {
                kind: SessionVariableKind::User,
                name,
                ..
            } => resolver
                .try_resolve(*name)
                .and_then(|name| self.read_saved(name).cloned()),
            Expr::Literal { literal, .. }
                if user.starts_with("old_") || user.starts_with("saved_") =>
            {
                if literal.kind == LiteralKind::Null {
                    None
                } else {
                    let value = text(literal.meta.span).ok_or(SessionError::UnsafeSetup)?;
                    Some(SavedVariable::Literal(CheckedLiteral::new(value)))
                }
            }
            _ => return Err(SessionError::UnsafeSetup),
        };
        Ok(saved)
    }
}

/// The outcome of checking one connection variable assignment.
enum Assignment {
    Keep,
    Collation(String),
    Autocommit(bool),
    /// Restores an unset or `NULL` user variable.
    Unsaved,
    Rewrite(Range<usize>, String),
}

/// Connection variables a dump may set for its own session.
const CONNECTION_VARIABLES: [&str; 10] = [
    "autocommit",
    "default_storage_engine",
    "character_set_client",
    "character_set_results",
    "collation_connection",
    "time_zone",
    "unique_checks",
    "foreign_key_checks",
    "sql_mode",
    "sql_notes",
];

/// What `mysqldump --source-data=1` writes: `CHANGE MASTER TO` or `CHANGE
/// REPLICATION SOURCE TO` with only the binary log file and position. It only
/// makes sense on a replica, and running it would configure the shared server.
pub(crate) fn replication_position(source: &str, tokens: &[Token]) -> bool {
    let words = tokens
        .iter()
        .map(|token| {
            (
                token.kind,
                source
                    .get(token.span.start() as usize..token.span.end() as usize)
                    .unwrap_or_default()
                    .to_ascii_uppercase(),
            )
        })
        .collect::<Vec<_>>();
    let rest = match words.as_slice() {
        [(_, change), (_, master), (_, to), rest @ ..]
            if change == "CHANGE" && master == "MASTER" && to == "TO" =>
        {
            rest
        }
        [
            (_, change),
            (_, replication),
            (_, source),
            (_, to),
            rest @ ..,
        ] if change == "CHANGE"
            && replication == "REPLICATION"
            && source == "SOURCE"
            && to == "TO" =>
        {
            rest
        }
        _ => return false,
    };
    let rest = match rest.split_last() {
        Some(((TokenKind::Punctuation(Punctuation::Semicolon), _), options)) => options,
        _ => rest,
    };
    rest.split(|(kind, _)| *kind == TokenKind::Punctuation(Punctuation::Comma))
        .all(|option| match option {
            [(_, name), (TokenKind::Operator(Operator::Eq), _), (kind, _)] => {
                matches!(
                    name.as_str(),
                    "MASTER_LOG_FILE" | "SOURCE_LOG_FILE" | "MASTER_LOG_POS" | "SOURCE_LOG_POS"
                ) && matches!(kind, TokenKind::String | TokenKind::Number)
            }
            _ => false,
        })
}

/// Match single assignments mysqldump writes for replication or InnoDB statistics.
/// GTID_PURGED can use adjacent strings that the parser cannot read.
fn omitted_setup(source: &str) -> Option<SessionSetup> {
    let tokens = tokenize_with_builtin(source, BuiltinDialect::MySql).ok()?;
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
    let equals = tokens
        .iter()
        .position(|token| token.kind == TokenKind::Operator(Operator::Eq))?;
    let target = tokens[..equals].iter().map(text).collect::<Vec<_>>();
    let value = &tokens[equals + 1..];
    let variable = match target
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>()
        .as_slice()
    {
        ["SET", variable] => (*variable).to_owned(),
        ["SET", scope, variable] => format!("@@{scope}.{variable}"),
        _ => return None,
    };
    // Including the mysql schema adds a save, a global switch and a
    // restore for InnoDB statistics. Never change the shared server.
    if let [token] = value
        && matches!(
            (variable.as_str(), text(token).as_str()),
            (
                "@OLD_INNODB_STATS_AUTO_RECALC",
                "@@INNODB_STATS_AUTO_RECALC"
            ) | (
                "@@GLOBAL.INNODB_STATS_AUTO_RECALC",
                "OFF" | "@OLD_INNODB_STATS_AUTO_RECALC"
            )
        )
    {
        return Some(SessionSetup::Skip);
    }
    let replication = matches!(
        variable.as_str(),
        "@@GLOBAL.GTID_PURGED" | "@@SESSION.SQL_LOG_BIN" | "@@SQL_LOG_BIN" | "SQL_LOG_BIN"
    ) && !value.is_empty()
        && value.iter().all(|token| {
            matches!(
                token.kind,
                TokenKind::String | TokenKind::Number | TokenKind::Variable
            )
        });
    replication.then_some(SessionSetup::Replication)
}

/// SQLyog writes `SET GLOBAL event_scheduler = 1` before a dump's events. The
/// scheduler is on by default, so leaving the statement out changes nothing,
/// while running it would set the shared server.
fn event_scheduler_on(scope: SystemVariableScope, name: &str, value: &Expr, source: &str) -> bool {
    let Expr::Literal { literal, .. } = value else {
        return false;
    };
    let span = literal.meta.span;
    matches!(
        scope,
        SystemVariableScope::Keyword(SystemVariableScopeKind::Global)
            | SystemVariableScope::AtAtScoped(SystemVariableScopeKind::Global)
    ) && name == "event_scheduler"
        && source.get(span.start() as usize..span.end() as usize) == Some("1")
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

pub(crate) fn unquote(raw: &str) -> &str {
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
    // The MySQL catalog allows at most 64 characters in a collation name.
    name.len() <= 64
        && name
            .split_once('_')
            .is_some_and(|(charset, _)| safe_charset(charset))
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
}

enum Mode {
    Safe,
    /// Safe once these modes MySQL 8 removed are dropped.
    Without(String),
    Unsafe,
}

/// Whether a MySQL session can use this mode unchanged during replay.
pub fn compatible_sql_mode(value: &str) -> bool {
    matches!(sql_mode(value), Mode::Safe)
}

/// Check a `sql_mode` value. `ANSI_QUOTES` and `NO_BACKSLASH_ESCAPES`, and the
/// `ANSI` bundle and MySQL 5.7 bundles that include them, change how MySQL
/// splits statements, so preflight would read a different dump.
fn sql_mode(value: &str) -> Mode {
    const SAFE: [&str; 18] = [
        "ALLOW_INVALID_DATES",
        "ERROR_FOR_DIVISION_BY_ZERO",
        "HIGH_NOT_PRECEDENCE",
        "IGNORE_SPACE",
        "NO_AUTO_VALUE_ON_ZERO",
        "NO_DIR_IN_CREATE",
        "NO_ENGINE_SUBSTITUTION",
        "NO_UNSIGNED_SUBTRACTION",
        "NO_ZERO_DATE",
        "NO_ZERO_IN_DATE",
        "ONLY_FULL_GROUP_BY",
        "PAD_CHAR_TO_FULL_LENGTH",
        "PIPES_AS_CONCAT",
        "REAL_AS_FLOAT",
        "STRICT_ALL_TABLES",
        "STRICT_TRANS_TABLES",
        "TIME_TRUNCATE_FRACTIONAL",
        "TRADITIONAL",
    ];
    // MySQL 5.7 modes that did nothing for an import and that MySQL 8 rejects.
    const REMOVED: [&str; 4] = [
        "NO_AUTO_CREATE_USER",
        "NO_FIELD_OPTIONS",
        "NO_KEY_OPTIONS",
        "NO_TABLE_OPTIONS",
    ];
    if value.is_empty() {
        return Mode::Safe;
    }
    let mut kept = Vec::new();
    let mut removed = false;
    for mode in value.split(',') {
        let upper = mode.trim().to_ascii_uppercase();
        if SAFE.contains(&upper.as_str()) {
            kept.push(mode.trim());
        } else if REMOVED.contains(&upper.as_str()) {
            removed = true;
        } else {
            return Mode::Unsafe;
        }
    }
    if removed {
        Mode::Without(kept.join(","))
    } else {
        Mode::Safe
    }
}
