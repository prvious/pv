use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, BufReader, Read, Seek, SeekFrom, Write};
use std::ops::Range;

use squonk::ast::{DropObjectKind, ObjectName, Statement};
use squonk::dialect::{BuiltinDialect, tokenize_with_builtin, tokenize_with_builtin_trivia};
use squonk::tokenizer::{Operator, Punctuation, Token, TokenKind, TriviaIndex, TriviaKind};
use thiserror::Error;

use crate::calls::{Caller, native_call, qualified};
use crate::insert::{InsertError, MAX_PREFIX_BYTES, literal_insert_references};
use crate::policy::{
    StatementPolicyError, checked_statement, may_call_stored_function, validate_parsed_statement,
    validate_stored_object_effects, validate_stored_routine_effects_for_targets,
};
use crate::reader::{Frame, ReaderError, scan_with};
use crate::reference::{
    DatabaseReference, ReferenceError, StatementReferences, analyze_statement, token_identifier,
    verified_identifier,
};
use crate::rewrite::{Edit, Patch, spool_insert_patch};
use crate::routine::{RoutineAction, RoutineKind, RoutineName, routine_reference};
use crate::routing::{RoutingAction, RoutingError, after_semicolons, routing_reference};
use crate::session::{
    ImplicitCommit, SessionError, SessionInput, SessionSetup, SessionState, replication_position,
    stored_session_changes, unquote,
};
use crate::stored_routine::{analyze_stored_routine, stored_object_analysis, with_semicolon};
use crate::table::{alter_table_database_references, table_database_references};
use crate::view::{analyze_view, view_statement_references};

const MAX_STATEMENT_BYTES: u64 = 8 * 1024 * 1024;
const VALUE_BUFFER_BYTES: usize = 256 * 1024;
const MIN_SUPPORTED_MYSQL_VERSION: u32 = 80_000;
const SKIPPED_COMMIT: &str = "skipping this statement could let ROLLBACK undo committed rows. Export with explicit transaction boundaries";
// Use the replay connection's own identity, just as if the dump omitted
// DEFINER. Preserve SQL SECURITY INVOKER and SQL SECURITY DEFINER as written.
const DEFINER_REPLACEMENT: &[u8] = b"DEFINER=CURRENT_USER";

/// Callers apply the preflight edits to an immutable snapshot while streaming
/// it to the MySQL client.
#[derive(Debug)]
pub struct ImportPlan {
    read_after_write: BTreeSet<SessionInput>,
    pub edits: Vec<Edit>,
    pub used_source_databases: BTreeSet<String>,
    /// Explicit database, table, column, return and connection collations
    /// and the byte offset of the first retained statement requiring each.
    pub required_collations: BTreeMap<String, u64>,
    /// MySQL can require administrative privileges to create either of these
    /// objects when binary logging is enabled. Omitted routines do not count.
    pub creates_function_or_trigger: bool,
    /// Retained drops, including views replaced by `CREATE OR REPLACE VIEW`,
    /// that require an ownership check against the target server.
    pub dropped_objects: Vec<StoredObjectDrop>,
    /// Routines the import leaves out because preflight cannot accept them.
    pub skipped_routines: Vec<SkippedRoutine>,
    /// Imported triggers, events and routines that call a skipped routine.
    pub broken_callers: Vec<BrokenCaller>,
    pub truncating_routines: Vec<RoutineName>,
    pub skipped_system_databases: BTreeSet<String>,
    /// Whether the dump set the source server's replication state, which the
    /// import leaves out.
    pub skipped_replication: bool,
    /// Largest retained frame after rewriting, including its delimiter.
    pub largest_statement: u64,
}

impl ImportPlan {
    /// Whether stored code in an existing target can invalidate
    /// the session settings used to check this dump.
    pub fn needs_stored_body_check(&self) -> bool {
        !self.read_after_write.is_empty()
    }

    /// Check an existing trigger, routine or view before replay.
    pub fn check_stored_body(&self, body: &str, targets: &[String]) -> Result<(), SessionError> {
        let tokens = tokenize_with_builtin(body, BuiltinDialect::MySql)
            .map_err(|_| SessionError::AmbiguousRestore)?;
        if !stored_session_changes(body, &tokens).is_disjoint(&self.read_after_write) {
            return Err(SessionError::AmbiguousRestore);
        }
        // A qualified name followed by parentheses might also be a table
        // and column list. Let the same parser used for the dump decide.
        // CALL can omit the parentheses when there are no arguments.
        let text = |token: &Token| &body[token.span.start() as usize..token.span.end() as usize];
        let qualified_call = tokens.windows(4).any(|words| {
            (text(&words[1]) == "." && text(&words[3]) == "(")
                || (text(&words[0]).eq_ignore_ascii_case("CALL") && text(&words[2]) == ".")
        });
        if qualified_call {
            // INFORMATION_SCHEMA supplies only the body. A procedure can
            // contain a single statement, a view's SELECT or a compound block.
            let body = body.trim_end().trim_end_matches(';');
            let source = format!("CREATE PROCEDURE pv_check() {body};");
            let masked = stored_object_analysis(&source);
            let Ok((_, Some(caller), _)) = analyze_statement(masked.as_deref().unwrap_or(&source))
            else {
                return Err(SessionError::AmbiguousRestore);
            };
            if caller
                .calls
                .iter()
                .filter_map(|call| call.database.as_ref())
                .any(|database| !targets.contains(database))
            {
                return Err(SessionError::ExternalRoutine);
            }
        }
        Ok(())
    }

    fn finish_statement(&mut self, mut length: u64, edits: Range<usize>) {
        for edit in &mut self.edits[edits] {
            let Edit::Patch(patch) = edit else {
                return;
            };
            length = patched_length(length, patch);
        }
        self.largest_statement = self.largest_statement.max(length);
    }
}

fn patched_length(length: u64, patch: &mut Patch) -> u64 {
    // Keep the next statement on its source line when replacing a multiline
    // account or identifier.
    if patch.expected.contains(&b'\n') {
        let lines = |bytes: &[u8]| bytes.iter().filter(|byte| **byte == b'\n').count();
        let missing = lines(&patch.expected).saturating_sub(lines(&patch.replacement));
        patch
            .replacement
            .extend(std::iter::repeat_n(b'\n', missing));
    }
    length - patch.expected.len() as u64 + patch.replacement.len() as u64
}

/// MySQL protects views, events and routines owned by system accounts.
#[derive(Debug, PartialEq, Eq)]
pub struct StoredObjectDrop {
    pub kind: &'static str,
    pub target: String,
    pub name: String,
    pub offset: u64,
}

// mysqldump puts session setup between a routine's DROP and CREATE. Wait for
// the definition before deciding whether to keep the DROP and its patches.
struct RoutineDrop {
    object: Option<StoredObjectDrop>,
    range: Range<u64>,
    edits: Range<usize>,
    sources: BTreeSet<String>,
    skip: bool,
    conditional: bool,
    minimum_version: u32,
    commit: Option<ImplicitCommit>,
    rollback: Option<Rollback>,
}

struct Rollback {
    // Only statements after this point could commit a write we would undo.
    after: u64,
    skipped: Option<ImplicitCommit>,
}

/// A routine the import leaves out, and why preflight cannot accept it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SkippedRoutine {
    pub kind: RoutineKind,
    pub routine: RoutineName,
    pub reason: String,
}

/// An imported object that calls a skipped routine. MySQL permits creation
/// even when the routine is missing, and an older definition may still exist.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BrokenCaller {
    /// `trigger`, `event`, `procedure` or `function`.
    pub kind: &'static str,
    /// Source database and name of the calling object.
    pub object: RoutineName,
    pub calls: RoutineName,
}

#[derive(Debug, Error)]
pub enum PreflightError {
    #[error(transparent)]
    Reader(#[from] ReaderError),
    #[error("could not inspect dump: {0}")]
    Io(#[from] io::Error),
    #[error("SQL statement is not UTF-8")]
    InvalidUtf8 { offset: u64 },
    #[error("could not tokenize SQL: {message}")]
    Tokenize { offset: u64, message: String },
    #[error("statement runs before any USE statement, and the dump has no database header")]
    MissingDatabase { offset: u64 },
    #[error("the dump uses databases that have no allocation: {}", databases.join(", "))]
    UnmappedDatabases { databases: Vec<String> },
    #[error("invalid physical MySQL target database name: {database}")]
    InvalidTarget { database: String },
    #[error("multiple source databases map to physical target {database}")]
    TargetCollision { database: String },
    #[error("user SQL references system database {database}")]
    SystemDatabaseReference { offset: u64, database: String },
    #[error("statement references user database {database} inside a skipped system section")]
    MixedSystemSection { offset: u64, database: String },
    #[error("source identifier has no verified span")]
    InvalidSpan { offset: u64 },
    #[error("unsupported SQL: {message}")]
    Unsupported { offset: u64, message: String },
    #[error(
        "view {}.{} calls {}.{}, which the import skips: {reason}. MySQL cannot create the view without it",
        view.database, view.name, routine.database, routine.name
    )]
    ViewCallsSkippedRoutine {
        view: RoutineName,
        routine: RoutineName,
        reason: String,
    },
}

impl PreflightError {
    /// Byte offset of the statement that failed, if one did.
    pub fn offset(&self) -> Option<u64> {
        match self {
            Self::Reader(ReaderError::MissingDelimiter { offset })
            | Self::InvalidUtf8 { offset }
            | Self::Tokenize { offset, .. }
            | Self::MissingDatabase { offset }
            | Self::SystemDatabaseReference { offset, .. }
            | Self::MixedSystemSection { offset, .. }
            | Self::InvalidSpan { offset }
            | Self::Unsupported { offset, .. } => Some(*offset),
            _ => None,
        }
    }
}

/// Callers must provide two readers over the same immutable SQL snapshot. The
/// first is scanned sequentially; the second seeks to bounded statement ranges.
///
/// `targets` maps each source database name to its physical target. Every
/// source the dump uses without a target is reported together at the end.
pub fn preflight_dump<R: Read, S: Read + Seek>(
    scan_source: R,
    inspect_source: &mut S,
    targets: &BTreeMap<String, String>,
    header_database: Option<&str>,
) -> Result<ImportPlan, PreflightError> {
    check_dump(scan_source, inspect_source, targets, header_database, None)
}

/// Preflight a snapshot while recording literal insert patches in a separate
/// stream. Flush it before replay and use
/// [`crate::write_transformed_with_insert_patches`] with the remaining edits.
pub fn preflight_dump_with_insert_patches<R: Read, S: Read + Seek>(
    scan_source: R,
    inspect_source: &mut S,
    targets: &BTreeMap<String, String>,
    header_database: Option<&str>,
    insert_patches: &mut impl Write,
) -> Result<ImportPlan, PreflightError> {
    let plan = check_dump(
        scan_source,
        inspect_source,
        targets,
        header_database,
        Some(insert_patches),
    )?;
    spool_insert_patch(insert_patches, None)?;
    Ok(plan)
}

fn check_dump<R: Read, S: Read + Seek>(
    scan_source: R,
    inspect_source: &mut S,
    targets: &BTreeMap<String, String>,
    header_database: Option<&str>,
    mut insert_patches: Option<&mut dyn Write>,
) -> Result<ImportPlan, PreflightError> {
    for target in targets.values() {
        let valid = !target.is_empty()
            && target.len() <= 63
            && target
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
            && !is_system_database(target);
        if !valid {
            return Err(PreflightError::InvalidTarget {
                database: target.clone(),
            });
        }
    }
    let mut active_database = header_database.map(str::to_owned);
    let mapped_databases = targets.keys().cloned().collect::<BTreeSet<_>>();
    let mut lookup = Targets::new(targets);
    let mut session = SessionState::default();
    let mut stored_inputs = BTreeMap::new();
    let mut skipped_commit = None;
    let mut source_lock = None;
    let mut callers = Vec::new();
    let mut drops: Vec<RoutineDrop> = Vec::new();
    let mut pending_drops = BTreeMap::<_, Vec<usize>>::new();
    let mut created_functions = BTreeSet::new();
    let mut plan = ImportPlan {
        read_after_write: BTreeSet::new(),
        edits: Vec::new(),
        used_source_databases: BTreeSet::new(),
        required_collations: BTreeMap::new(),
        creates_function_or_trigger: false,
        dropped_objects: Vec::new(),
        skipped_routines: Vec::new(),
        broken_callers: Vec::new(),
        truncating_routines: Vec::new(),
        skipped_system_databases: active_database
            .iter()
            .filter(|name| is_system_database(name))
            .cloned()
            .collect(),
        skipped_replication: false,
        largest_statement: 0,
    };
    let mut input = BufReader::with_capacity(VALUE_BUFFER_BYTES, inspect_source);
    let mut position = None;
    let mut last_prefix = None;
    scan_with(scan_source, |frame| {
        let Frame::Sql { range, delimiter } = frame else {
            return Ok(());
        };
        let require_connection = || {
            if let Some(offset) = session.release {
                return Err(unsupported(
                    offset,
                    "RELEASE would disconnect the MySQL client before the end of the dump",
                ));
            }
            Ok(())
        };
        let length = range.end - range.start;
        let first_edit = plan.edits.len();
        // SQL frames are consecutive except across trivia and DELIMITER
        // commands. Preserve the read buffer between adjacent statements.
        if position != Some(range.start) {
            input.seek(SeekFrom::Start(range.start))?;
        }
        position = Some(range.end);
        // Read ordinary statements once. Only oversized frames need a
        // streaming tail, and those must be literal INSERTs.
        let large = length > MAX_STATEMENT_BYTES;
        let buffered = if large { MAX_PREFIX_BYTES } else { length };
        let mut bytes = vec![0; buffered as usize];
        input.read_exact(&mut bytes)?;
        let tail = large.then(|| input.by_ref().take(length - buffered));
        let literal_insert =
            match literal_insert_references(&bytes, tail, &delimiter, &mut last_prefix) {
                Ok(checked) => Some(checked),
                Err(InsertError::Unsupported) if !large => None,
                Err(error) => return Err(unsupported(range.start, error)),
            };
        if let Some((prefix, references)) = literal_insert {
            require_connection()?;
            let (_, trivia) =
                tokenize_with_builtin_trivia(prefix, BuiltinDialect::MySql).map_err(|error| {
                    PreflightError::Tokenize {
                        offset: range.start,
                        message: error.to_string(),
                    }
                })?;
            if unchecked_executable_comment(&block_comments(prefix, &trivia)) {
                return Err(unsupported(
                    range.start,
                    "executable comment for a MySQL version newer than 8.4",
                ));
            }
            if active_database.as_deref().is_some_and(is_system_database) {
                if let Some(reference) = references
                    .databases
                    .iter()
                    .find(|reference| !is_system_database(&reference.name))
                {
                    return Err(PreflightError::MixedSystemSection {
                        offset: range.start,
                        database: reference.name.clone(),
                    });
                }
                plan.edits.push(Edit::Skip(range));
                return Ok(());
            }
            let patches = reference_patches(
                prefix.as_bytes(),
                range.start,
                references,
                active_database.as_deref(),
                &mut lookup,
                Some,
            )?;
            session.write(range.start);
            let mut length = length;
            for mut patch in patches {
                length = patched_length(length, &mut patch);
                if let Some(output) = insert_patches.as_deref_mut() {
                    spool_insert_patch(output, Some(&patch))?;
                } else {
                    plan.edits.push(Edit::Patch(patch));
                }
            }
            plan.largest_statement = plan.largest_statement.max(length);
            return Ok(());
        }
        let (source, replaced) = analysis_text(&bytes);
        let source = source.as_ref();
        // Analyze with `;` in place of a custom delimiter such as `$`, which
        // the parser cannot read, keeping every offset.
        let normalized;
        let statement = if delimiter == b";" {
            source
        } else {
            normalized = with_semicolon(source, &delimiter)
                .ok_or_else(|| unsupported(range.start, "missing statement delimiter"))?;
            &normalized
        };
        let (tokens, trivia) = tokenize_with_builtin_trivia(statement, BuiltinDialect::MySql)
            .map_err(|error| PreflightError::Tokenize {
                offset: range.start,
                message: error.to_string(),
            })?;
        // Raw bytes are only data inside string literals, as mysqldump writes
        // BLOB values without --hex-blob, or text inside ordinary comments.
        // Anywhere else they could be SQL.
        let mut inert = tokens
            .iter()
            .filter(|token| token.kind == TokenKind::String)
            .map(|token| token.span.start() as usize..token.span.end() as usize)
            .chain(
                trivia
                    .all()
                    .iter()
                    .filter(|run| run.kind() != TriviaKind::Whitespace)
                    .map(|run| run.span().start() as usize..run.span().end() as usize)
                    .filter(|run| !statement[run.clone()].starts_with("/*!")),
            )
            .collect::<Vec<_>>();
        inert.sort_by_key(|range| range.start);
        let mut strings = inert.into_iter().peekable();
        for offset in replaced {
            while strings.next_if(|string| string.end <= offset).is_some() {}
            if !strings
                .peek()
                .is_some_and(|string| string.contains(&offset))
            {
                return Err(PreflightError::InvalidUtf8 {
                    offset: range.start,
                });
            }
        }
        let text =
            |token: &Token| statement.get(token.span.start() as usize..token.span.end() as usize);
        let mut record_stored_inputs = || {
            for input in stored_session_changes(statement, &tokens) {
                stored_inputs.entry(input).or_insert(range.start);
            }
        };
        let comments = block_comments(statement, &trivia);
        // An unchecked comment can switch databases even in a system section.
        if unchecked_executable_comment(&comments) {
            return Err(unsupported(
                range.start,
                "executable comment for a MySQL version newer than 8.4",
            ));
        }
        // Empty delimiters and comments MySQL ignores need no connection.
        if tokens
            .iter()
            .all(|token| token.kind == TokenKind::Punctuation(Punctuation::Semicolon))
        {
            plan.edits.push(Edit::Skip(range));
            return Ok(());
        }
        require_connection()?;
        let version_gated = comments.iter().any(|comment| comment.starts_with("/*!"));
        let word = |index: usize, expected: &str| {
            tokens
                .get(index)
                .and_then(text)
                .is_some_and(|word| word.eq_ignore_ascii_case(expected))
        };
        // Preflight's parser can see a transaction boundary an 8.0 server
        // will ignore. This check isn't given the target track.
        let minimum_version = comments
            .iter()
            .filter_map(|comment| executable_comment_version(comment))
            .max()
            .unwrap_or(0);
        let conditional = minimum_version > MIN_SUPPORTED_MYSQL_VERSION;
        if word(0, "CHANGE") && replication_position(statement, &tokens) {
            skipped_commit = session.implicit_commit(range.start);
            plan.skipped_replication = true;
            plan.edits.push(Edit::Skip(range));
            return Ok(());
        }
        let mut require_collation = |name: &str| {
            plan.required_collations
                .entry(name.to_ascii_lowercase())
                .or_insert(range.start);
        };
        // COLLATE clauses have the same spelling in definitions and expressions
        // across both DDL parsers. Quoted text and comments aren't keywords.
        let mut collect_collations = || {
            for index in 2..tokens.len() {
                if word(index, "COLLATE") && !word(index - 1, ".") {
                    let next = index + 1 + usize::from(word(index + 1, "="));
                    if let Some(name) = tokens.get(next).and_then(text) {
                        require_collation(unquote(name));
                    }
                }
            }
        };
        let is_routing = word(0, "USE")
            || (["CREATE", "ALTER", "DROP"].iter().any(|verb| word(0, verb))
                && (word(1, "DATABASE") || word(1, "SCHEMA")));
        if is_routing {
            let routing = routing_reference(statement)
                .map_err(|error| unsupported(range.start, error))?
                .ok_or_else(|| unsupported(range.start, "unrecognized database routing"))?;
            // Whether a version-gated `USE` runs depends on the server, so the
            // database later statements belong to would be a guess.
            if routing.action == RoutingAction::Use && version_gated {
                return Err(unsupported(range.start, "version-gated database routing"));
            }
            let system = is_system_database(&routing.name);
            if routing.action == RoutingAction::Use {
                active_database = Some(routing.name.clone());
            } else if system || routing.action != RoutingAction::Alter {
                skipped_commit = session.implicit_commit(range.start);
            }
            if system {
                plan.skipped_system_databases.insert(routing.name);
                plan.edits.push(Edit::Skip(range));
            } else if routing.action == RoutingAction::Drop {
                // Never delete the allocation container during an import.
                plan.edits.push(Edit::Skip(range));
            } else {
                let target = lookup.get(&routing.name);
                if routing.action == RoutingAction::Create {
                    // PV creates the mapped databases with provider defaults before replay.
                    plan.edits.push(Edit::Skip(range));
                } else if let Some(target) = target {
                    if routing.action == RoutingAction::Alter {
                        collect_collations();
                        if !conditional {
                            session.end_transaction();
                        }
                    }
                    plan.edits.push(Edit::Patch(name_patch(
                        &bytes,
                        range.start,
                        routing.span,
                        target,
                    )?));
                    plan.finish_statement(length, first_edit..plan.edits.len());
                }
            }
            return Ok(());
        }
        // Even a skipped LOCK can reveal a truncated export. Only locks
        // replayed on the target can commit a pending user transaction.
        let begin = word(0, "BEGIN") || (word(0, "START") && word(1, "TRANSACTION"));
        let unlock = word(0, "UNLOCK") && word(1, "TABLES");
        if word(0, "LOCK") {
            source_lock = Some(range.start);
        } else if begin || unlock {
            source_lock = None;
        }
        let creates_view =
            || word(0, "CREATE") && (0..tokens.len()).any(|index| word(index, "VIEW"));
        // A dump can name mysql first. Connection setup and transaction
        // boundaries still apply to later user databases.
        let transaction = begin || unlock || word(0, "COMMIT") || word(0, "ROLLBACK");
        if active_database.as_deref().is_some_and(is_system_database)
            && !word(0, "SET")
            && !transaction
        {
            // A later SET can restore a connection setting from a user
            // variable. A CALL or EXECUTE can assign one inside its body.
            let mut changes_session = word(0, "CALL") || word(0, "EXECUTE");
            let mut compound = false;
            for next in after_semicolons(&tokens).filter_map(text) {
                compound = true;
                // A stored body can contain semicolons, but never a USE.
                if next.eq_ignore_ascii_case("USE") {
                    return Err(unsupported(range.start, RoutingError::MultipleStatements));
                }
                changes_session |= ["SET", "CALL", "EXECUTE"]
                    .iter()
                    .any(|kind| next.eq_ignore_ascii_case(kind));
            }
            changes_session |= tokens.iter().enumerate().any(|(index, token)| {
                token.kind == TokenKind::Operator(Operator::ColonEquals)
                    || (word(index, "INTO")
                        && tokens
                            .get(index + 1)
                            .and_then(text)
                            .is_some_and(|name| name.starts_with('@')))
            });
            // Only expressions that run now can call a stored function.
            // Include subqueries and CREATE TABLE ... SELECT, but not a
            // procedure or function definition that preflight will omit.
            let query = compound
                || [
                    "DO", "SHOW", "WITH", "INSERT", "REPLACE", "UPDATE", "DELETE", "VALUES",
                ]
                .iter()
                .any(|kind| word(0, kind))
                || (0..tokens.len()).any(|index| word(index, "SELECT"));
            // Squonk cannot parse some native reads, including SELECT DATABASE().
            // A qualified name can denote a stored function even if its last
            // component is a native name. Inspect those in the AST.
            let qualified = tokens.iter().any(|token| text(token) == Some("."));
            let may_call = query
                && tokens.windows(2).any(|pair| {
                    pair[1].kind == TokenKind::Punctuation(Punctuation::LParen)
                        && (qualified
                            || !native_call(
                                statement,
                                pair[0].span.start() as usize..pair[0].span.end() as usize,
                            ))
                });
            let check_session = (changes_session || may_call)
                && !(word(0, "CREATE")
                    && routine_reference(source, &delimiter)
                        .map_err(|error| unsupported(range.start, error))?
                        .is_some());
            // A single ordinary read cannot commit. Other skipped statements
            // may do so, including administrative commands like FLUSH.
            if conditional || !(word(0, "SELECT") || word(0, "SHOW")) || compound {
                skipped_commit = session.implicit_commit(range.start);
            }
            // Inspect actual qualifiers, including unknown databases, without
            // mistaking a table alias in alias.column for a database.
            if check_session || qualified {
                let databases = if !check_session && word(0, "CREATE") && word(1, "TABLE") {
                    table_database_references(statement)
                        .map_err(|error| unsupported(range.start, error))?
                } else {
                    let session_error = || {
                        unsupported(
                            range.start,
                            "a skipped system statement could change a session variable. Export the application databases separately",
                        )
                    };
                    match analyze_statement(statement) {
                        Ok((references, definition, parsed)) => {
                            if check_session
                                && definition.is_none()
                                && (changes_session || may_call_stored_function(&parsed))
                            {
                                return Err(session_error());
                            }
                            references.databases
                        }
                        Err(ReferenceError::UnsupportedSyntax { .. }) if creates_view() => {
                            view_statement_references(statement)
                                .map_err(|error| unsupported(range.start, error))?
                                .databases
                        }
                        Err(_) if changes_session => return Err(session_error()),
                        Err(error) => return Err(unsupported(range.start, error)),
                    }
                };
                if let Some(reference) = databases
                    .into_iter()
                    .find(|reference| !is_system_database(&reference.name))
                {
                    return Err(PreflightError::MixedSystemSection {
                        offset: range.start,
                        database: reference.name,
                    });
                }
            }
            plan.edits.push(Edit::Skip(range));
            return Ok(());
        }
        if conditional
            && [
                "BEGIN", "START", "COMMIT", "ROLLBACK", "LOCK", "UNLOCK", "SET",
            ]
            .iter()
            .any(|kind| word(0, kind))
        {
            return Err(unsupported(
                range.start,
                "version-dependent transaction or session setup",
            ));
        }
        if word(0, "SET") {
            match session
                .setup(statement, require_collation)
                .map_err(|error| unsupported(range.start, error))?
            {
                Some(SessionSetup::Skip) => plan.edits.push(Edit::Skip(range)),
                Some(SessionSetup::Replication) => {
                    plan.skipped_replication = true;
                    plan.edits.push(Edit::Skip(range));
                }
                Some(SessionSetup::Keep) => {}
                Some(SessionSetup::Rewrite(rewrites)) => {
                    for (span, replacement) in rewrites {
                        let expected =
                            bytes.get(span.clone()).ok_or(PreflightError::InvalidSpan {
                                offset: range.start,
                            })?;
                        plan.edits.push(Edit::Patch(Patch {
                            range: range.start + span.start as u64..range.start + span.end as u64,
                            expected: expected.to_vec(),
                            replacement: replacement.into_bytes(),
                        }));
                    }
                }
                None => return Err(unsupported(range.start, "unsupported SET statement")),
            }
            plan.finish_statement(length, first_edit..plan.edits.len());
            return Ok(());
        }
        let active = active_database.as_deref();
        if transaction {
            // These name no objects, so they need no database.
            let parsed =
                checked_statement(statement).map_err(|error| unsupported(range.start, error))?;
            match parsed.statements() {
                [Statement::Transaction { transaction, .. }] => {
                    if let Some(after) = session.transaction(transaction, range.start) {
                        let skipped = skipped_commit.filter(|commit| commit.offset > after);
                        if let Some(drop) = drops.last_mut().filter(|drop| drop.range.start > after)
                        {
                            // A later CREATE can still remove a DROP. Check the
                            // rollback once all definitions are known.
                            drop.rollback = Some(Rollback { after, skipped });
                        } else if let Some(commit) = skipped {
                            return Err(unsupported(commit.offset, SKIPPED_COMMIT));
                        }
                    }
                }
                [Statement::UnlockTables { .. }] => session.lock_tables(false),
                _ => {
                    return Err(unsupported(
                        range.start,
                        StatementPolicyError::UnsupportedSyntax,
                    ));
                }
            }
            plan.finish_statement(length, first_edit..plan.edits.len());
            return Ok(());
        }
        let mut deferred = None;
        let mut function_drop = None;
        let mut definition = None;
        if (word(0, "CREATE") || word(0, "DROP"))
            && let Some(routine) = routine_reference(source, &delimiter)
                .map_err(|error| unsupported(range.start, error))?
        {
            let database =
                routine
                    .database
                    .as_deref()
                    .or(active)
                    .ok_or(PreflightError::MissingDatabase {
                        offset: range.start,
                    })?;
            let key = (
                routine.kind,
                database.to_owned(),
                routine.name.to_lowercase(),
            );
            if routine.action == RoutineAction::Create {
                let paired = pending_drops.remove(&key).unwrap_or_default();
                let (kind, database, _) = key;
                let name = RoutineName {
                    database,
                    name: routine.name,
                };
                definition = Some((kind, name, paired));
            } else {
                // An omitted DROP must not reserve a destination or require a mapping.
                let mut drop_targets = Targets::new(targets);
                // MySQL resolves an unqualified DROP FUNCTION to a server-wide
                // loadable function before a stored one.
                if routine.kind == RoutineKind::Function && routine.database.is_none() {
                    let expected = source.get(routine.name_span.clone()).ok_or(
                        PreflightError::InvalidSpan {
                            offset: range.start,
                        },
                    )?;
                    function_drop = drop_targets.get(database).map(|target| Patch {
                        range: range.start + routine.name_span.start as u64
                            ..range.start + routine.name_span.end as u64,
                        expected: expected.as_bytes().to_vec(),
                        replacement: format!("`{target}`.{expected}").into_bytes(),
                    });
                }
                let object = targets.get(database).map(|target| StoredObjectDrop {
                    kind: match routine.kind {
                        RoutineKind::Procedure => "PROCEDURE",
                        RoutineKind::Function => "FUNCTION",
                    },
                    target: target.clone(),
                    name: routine.name,
                    offset: range.start,
                });
                deferred = Some((key, drop_targets, object));
            }
        }
        let lookup = deferred
            .as_mut()
            .map_or(&mut lookup, |(_, targets, _)| targets);
        let mut patches = if let Some((kind, name, paired)) = definition {
            let routine_database = name.database.as_str();
            // A routine preflight cannot accept is left out rather than failing
            // the import; the plan lists it with the reason.
            let checked = (|| {
                let analysis = analyze_stored_routine(source, &delimiter)
                    .map_err(|error| error.to_string())?;
                let truncates = validate_stored_routine_effects_for_targets(
                    &analysis.sql,
                    Some(routine_database),
                    &mapped_databases,
                )
                .map_err(|error| error.to_string())?;
                let (references, caller, parsed) =
                    analyze_statement(&analysis.sql).map_err(|error| error.to_string())?;
                let if_not_exists = matches!(
                    parsed.statements(),
                    [Statement::CreateFunction { create, .. }] if create.if_not_exists
                );
                // MySQL resolves a routine body's unqualified names in the
                // routine's own database.
                let patches = reference_patches(
                    &bytes,
                    range.start,
                    references,
                    Some(routine_database),
                    lookup,
                    |span| analysis.source_span(span),
                )
                .map_err(|error| error.to_string())?;
                Ok::<_, String>((
                    patches,
                    truncates,
                    caller,
                    analysis.return_collation,
                    if_not_exists,
                ))
            })();
            match checked {
                Ok((patches, truncates, routine_caller, return_collation, if_not_exists)) => {
                    record_stored_inputs();
                    if let Some(name) = return_collation {
                        require_collation(&name);
                    }
                    plan.creates_function_or_trigger |= kind == RoutineKind::Function;
                    if kind == RoutineKind::Function {
                        let key = (kind, name.database.clone(), name.name.to_lowercase());
                        let earliest_drop = paired
                            .iter()
                            .map(|&index| drops[index].minimum_version)
                            .min();
                        if let Some(earliest_drop) = earliest_drop
                            && created_functions.contains(&key)
                        {
                            let earliest_create =
                                token_comment_version(statement, &trivia, &tokens[0])
                                    .max(MIN_SUPPORTED_MYSQL_VERSION);
                            if earliest_create < earliest_drop
                                && !(if_not_exists
                                    && function_guard_version(statement, &trivia, &tokens)
                                        .is_some_and(|version| version <= earliest_create))
                            {
                                return Err(unsupported(
                                    range.start,
                                    format!(
                                        "function {}.{} may already exist when its replacement runs. Align the version gates on DROP and CREATE",
                                        name.database, name.name
                                    ),
                                ));
                            }
                        }
                        if !conditional {
                            created_functions.insert(key);
                        } else if earliest_drop.is_some_and(|version| version < minimum_version) {
                            // Some tracks can run the retained drop without
                            // running the replacement.
                            created_functions.remove(&key);
                        }
                    }
                    callers
                        .extend(routine_caller.map(|caller| (routine_database.to_owned(), caller)));
                    if truncates {
                        plan.truncating_routines.push(name);
                    }
                    patches
                }
                Err(reason) => {
                    skipped_commit = session.implicit_commit(range.start);
                    for index in paired {
                        drops[index].skip = true;
                    }
                    plan.skipped_routines.push(SkippedRoutine {
                        kind,
                        routine: name,
                        reason,
                    });
                    plan.edits.push(Edit::Skip(range));
                    return Ok(());
                }
            }
        } else {
            let references = if word(0, "CREATE")
                && (word(1, "TABLE") || (word(1, "TEMPORARY") && word(2, "TABLE")))
            {
                let databases = table_database_references(statement)
                    .map_err(|error| unsupported(range.start, error))?;
                StatementReferences {
                    databases,
                    definers: Vec::new(),
                }
            } else if word(0, "ALTER")
                && word(1, "TABLE")
                && let Some(references) = key_toggle_references(statement, &tokens[2..])
            {
                references
            } else {
                // Trigger and event bodies assign `SELECT … INTO` locals just as
                // routines do, which Squonk cannot read. The mask keeps offsets.
                let masked = word(0, "CREATE")
                    .then(|| stored_object_analysis(statement))
                    .flatten();
                let statement = masked.as_deref().unwrap_or(statement);
                let (references, caller) = match analyze_statement(statement) {
                    Ok((references, caller, checked)) => {
                        if caller
                            .as_ref()
                            .is_some_and(|object| matches!(object.kind, "trigger" | "event"))
                        {
                            validate_stored_object_effects(statement)
                                .map_err(|error| unsupported(range.start, error))?;
                        } else {
                            validate_parsed_statement(&checked)
                                .map_err(|error| unsupported(range.start, error))?;
                            let (kind, names): (_, &[ObjectName]) = match checked.statements() {
                                [Statement::Drop { drop, .. }]
                                    if drop.object_kind == DropObjectKind::View =>
                                {
                                    ("VIEW", &drop.names)
                                }
                                [Statement::DropEvent { drop, .. }] => {
                                    ("EVENT", std::slice::from_ref(&drop.name))
                                }
                                _ => ("", &[]),
                            };
                            for name in names {
                                let (database, name) = qualified(checked.resolver(), name).ok_or(
                                    PreflightError::InvalidSpan {
                                        offset: range.start,
                                    },
                                )?;
                                if let Some(target) = database
                                    .as_deref()
                                    .or(active)
                                    .and_then(|db| targets.get(db))
                                {
                                    plan.dropped_objects.push(StoredObjectDrop {
                                        kind,
                                        target: target.clone(),
                                        name,
                                        offset: range.start,
                                    });
                                }
                            }
                        }
                        (references, caller)
                    }
                    Err(ReferenceError::UnsupportedSyntax { .. })
                        if word(0, "ALTER") && word(1, "TABLE") =>
                    {
                        // Squonk cannot read some changes phpMyAdmin writes after the data.
                        let databases = alter_table_database_references(statement)
                            .map_err(|error| unsupported(range.start, error))?;
                        (
                            StatementReferences {
                                databases,
                                definers: Vec::new(),
                            },
                            None,
                        )
                    }
                    Err(ReferenceError::UnsupportedSyntax { .. }) if creates_view() => {
                        let (references, caller) = analyze_view(statement)
                            .map_err(|error| unsupported(range.start, error))?;
                        (references, Some(caller))
                    }
                    Err(ReferenceError::UnsupportedSyntax { .. }) => {
                        return Err(unsupported(
                            range.start,
                            StatementPolicyError::UnsupportedSyntax,
                        ));
                    }
                    Err(error) => return Err(unsupported(range.start, error)),
                };
                if let (Some(database), Some(mut caller)) = (active, caller) {
                    if caller.kind == "trigger" {
                        record_stored_inputs();
                        plan.creates_function_or_trigger = true;
                    }
                    // Replacing a view drops the existing one, so MySQL
                    // protects its owner just as it does for DROP VIEW.
                    if caller.replaces_view
                        && let Some(target) =
                            targets.get(caller.database.as_deref().unwrap_or(database))
                    {
                        plan.dropped_objects.push(StoredObjectDrop {
                            kind: "VIEW",
                            target: target.clone(),
                            name: caller.name.clone(),
                            offset: range.start,
                        });
                    }
                    // A later, accepted definition can satisfy a view even
                    // though the plan still reports an earlier skipped one.
                    if caller.kind == "view" && !created_functions.is_empty() {
                        caller.calls.retain(|call| {
                            let source = call.database.as_deref().unwrap_or(database);
                            let key = (call.kind, source.to_owned(), call.name.to_lowercase());
                            !created_functions.contains(&key) || pending_drops.contains_key(&key)
                        });
                    }
                    callers.push((database.to_owned(), caller));
                }
                references
            };
            if word(0, "CREATE") || word(0, "ALTER") {
                collect_collations();
            }
            reference_patches(&bytes, range.start, references, active, lookup, Some)?
        };
        patches.extend(function_drop);
        patches.sort_by_key(|patch| patch.range.start);
        plan.edits.extend(patches.into_iter().map(Edit::Patch));
        let edits = first_edit..plan.edits.len();
        if let Some((key, deferred, object)) = deferred {
            pending_drops.entry(key).or_default().push(drops.len());
            drops.push(RoutineDrop {
                object,
                commit: session.implicit_commit(range.start),
                range,
                edits,
                sources: deferred.used,
                skip: false,
                conditional,
                minimum_version: token_comment_version(statement, &trivia, &tokens[0]),
                rollback: None,
            });
        } else {
            // Only retained statements affect the connection. Ordinary DDL
            // commits implicitly, but creating or dropping a temporary table
            // does not. A routine DROP can still be omitted with its CREATE.
            if word(0, "LOCK") {
                session.lock_tables(true);
            } else if !conditional
                && (word(0, "ALTER")
                    || ((word(0, "CREATE") || word(0, "DROP")) && !word(1, "TEMPORARY")))
            {
                session.end_transaction();
            } else if ["INSERT", "REPLACE", "UPDATE", "DELETE", "WITH"]
                .iter()
                .any(|kind| word(0, kind))
            {
                session.write(range.start);
            }
            plan.finish_statement(length, edits);
        }
        Ok(())
    })?;
    // A retained DROP commits every preceding write. Only the latest
    // omitted commit of each kind could cover additional rows.
    let mut last_retained_drop = None;
    let mut last_skipped_drop = None;
    for drop in &drops {
        if drop.skip {
            last_skipped_drop = drop.commit;
        } else if !drop.conditional {
            last_retained_drop = Some(drop.range.start);
        }
        if let Some(rollback) = &drop.rollback {
            for commit in [last_skipped_drop, rollback.skipped].into_iter().flatten() {
                if commit.offset > rollback.after
                    && last_retained_drop.is_none_or(|offset| offset <= commit.commit_after)
                {
                    return Err(unsupported(commit.offset, SKIPPED_COMMIT));
                }
            }
        }
    }
    // Work backwards so replacing a drop's patches never moves earlier edits.
    for drop in drops.into_iter().rev() {
        if drop.skip {
            plan.edits.splice(drop.edits, [Edit::Skip(drop.range)]);
        } else {
            plan.dropped_objects.extend(drop.object);
            lookup.used.extend(drop.sources);
            plan.finish_statement(drop.range.end - drop.range.start, drop.edits);
        }
    }
    let unmapped = lookup
        .used
        .difference(&mapped_databases)
        .cloned()
        .collect::<Vec<_>>();
    if !unmapped.is_empty() {
        return Err(PreflightError::UnmappedDatabases {
            databases: unmapped,
        });
    }
    if let Some(offset) = session.uncommitted_write(last_retained_drop) {
        return Err(unsupported(
            offset,
            "dump ends with uncommitted changes. Check that the export is complete before importing",
        ));
    }
    if let Some(offset) = source_lock {
        return Err(unsupported(
            offset,
            "dump ends with tables still locked. The export may be incomplete. Check the source or export it again",
        ));
    }
    // An explicit mapping and a same-name default can both name the same
    // allocation. They collide only if the dump actually uses both sources.
    let mut target_names = BTreeSet::new();
    for source in &lookup.used {
        let target = &targets[source];
        if !target_names.insert(target.to_ascii_lowercase()) {
            return Err(PreflightError::TargetCollision {
                database: target.clone(),
            });
        }
    }
    plan.used_source_databases = lookup.used;
    // A trigger created after the last relevant write could not have fired.
    for (input, write) in session.read_after_write {
        if let Some(&definition) = stored_inputs.get(&input)
            && definition < write
        {
            return Err(unsupported(definition, SessionError::AmbiguousRestore));
        }
        plan.read_after_write.insert(input);
    }
    plan.broken_callers = broken_callers(&callers, &plan.skipped_routines)?;
    Ok(plan)
}

/// Target lookups for one preflight. Remembers the sources used and those with
/// no target, so every missing allocation is reported at once.
struct Targets<'a> {
    targets: &'a BTreeMap<String, String>,
    used: BTreeSet<String>,
}

impl<'a> Targets<'a> {
    fn new(targets: &'a BTreeMap<String, String>) -> Self {
        Self {
            targets,
            used: BTreeSet::new(),
        }
    }

    fn get(&mut self, source: &str) -> Option<&'a str> {
        self.used.insert(source.to_owned());
        self.targets.get(source).map(String::as_str)
    }
}

/// Imported objects that call a skipped routine. A view is refused, because
/// MySQL checks its functions when creating it; the others are reported.
fn broken_callers(
    callers: &[(String, Caller)],
    skipped: &[SkippedRoutine],
) -> Result<Vec<BrokenCaller>, PreflightError> {
    let mut broken = Vec::new();
    for (active, caller) in callers {
        let database = caller.database.as_deref().unwrap_or(active);
        // A view binds bare functions in the session's current database
        // at CREATE time, even if its own name is qualified.
        let default_database = if caller.kind == "view" {
            active.as_str()
        } else {
            database
        };
        for call in &caller.calls {
            let called = call.database.as_deref().unwrap_or(default_database);
            let Some(skipped) = skipped.iter().find(|skipped| {
                skipped.kind == call.kind
                    && skipped.routine.database == called
                    && skipped.routine.name.to_lowercase() == call.name.to_lowercase()
            }) else {
                continue;
            };
            let object = RoutineName {
                database: database.to_owned(),
                name: caller.name.clone(),
            };
            if caller.kind == "view" {
                return Err(PreflightError::ViewCallsSkippedRoutine {
                    view: object,
                    routine: skipped.routine.clone(),
                    reason: skipped.reason.clone(),
                });
            }
            broken.push(BrokenCaller {
                kind: caller.kind,
                object,
                calls: skipped.routine.clone(),
            });
        }
    }
    Ok(broken)
}

/// UTF-8 text to analyze one statement, and the offsets of bytes that were not
/// UTF-8. Each such byte becomes `?`, keeping every offset. Under the character
/// sets preflight allows, a byte above 0x7F never joins a quote or backslash,
/// so this cannot change where MySQL ends a string. The import still sends the
/// original bytes.
fn analysis_text(bytes: &[u8]) -> (Cow<'_, str>, Vec<usize>) {
    match std::str::from_utf8(bytes) {
        Ok(text) => (Cow::Borrowed(text), Vec::new()),
        Err(_) => {
            // Keep the original bytes for patch verification, including
            // single-quoted accounts in dumps with a legacy encoding.
            let mut bytes = bytes.to_vec();
            let mut replaced = Vec::new();
            let mut start = 0;
            while let Err(error) = std::str::from_utf8(&bytes[start..]) {
                let invalid = start + error.valid_up_to();
                let length = error.error_len().unwrap_or(bytes.len() - invalid);
                for (offset, byte) in bytes.iter_mut().enumerate().skip(invalid).take(length) {
                    *byte = b'?';
                    replaced.push(offset);
                }
                start = invalid + length;
            }
            // Every invalid byte is now ASCII, so the text is UTF-8.
            let text = String::from_utf8(bytes).unwrap_or_default();
            (Cow::Owned(text), replaced)
        }
    }
}

fn block_comments<'a>(source: &'a str, trivia: &TriviaIndex) -> Vec<&'a str> {
    trivia
        .all()
        .iter()
        .filter(|run| run.kind() == TriviaKind::BlockComment)
        .filter_map(|run| source.get(run.span().start() as usize..run.span().end() as usize))
        .collect()
}

fn executable_comment_version(opener: &str) -> Option<u32> {
    opener.strip_prefix("/*!")?.parse().ok()
}

/// The gate surrounding one token. A gate on an optional clause such as
/// IF EXISTS is independent of the gate on the DROP token.
fn token_comment_version(source: &str, trivia: &TriviaIndex, token: &Token) -> u32 {
    trivia
        .all()
        .iter()
        .rev()
        .filter(|run| {
            run.kind() == TriviaKind::BlockComment && run.span().end() <= token.span.start()
        })
        .filter_map(|run| source.get(run.span().start() as usize..run.span().end() as usize))
        .find(|comment| *comment == "*/" || comment.starts_with("/*!"))
        .and_then(executable_comment_version)
        .unwrap_or(0)
}

/// The guard is active once all three of its keywords are visible. Gates
/// elsewhere in the definition, such as on COMMENT, cannot delay the guard.
fn function_guard_version(source: &str, trivia: &TriviaIndex, tokens: &[Token]) -> Option<u32> {
    let clause = tokens.windows(4).find(|window| {
        window
            .iter()
            .zip(["FUNCTION", "IF", "NOT", "EXISTS"])
            .all(|(token, keyword)| {
                source
                    .get(token.span.start() as usize..token.span.end() as usize)
                    .is_some_and(|word| word.eq_ignore_ascii_case(keyword))
            })
    })?;
    clause[1..]
        .iter()
        .map(|token| token_comment_version(source, trivia, token))
        .max()
}

/// MySQL runs a `/*!NNNNN ... */` body on servers at least that new. The parser
/// drops bodies above MySQL 8.4 as one whole comment, so a MySQL 9 server would
/// run SQL this check never saw.
fn unchecked_executable_comment(comments: &[&str]) -> bool {
    comments
        .iter()
        .any(|comment| comment.starts_with("/*!") && comment.ends_with("*/"))
}

/// Every statement that touches objects needs a current database. Without one,
/// MySQL would stop at the first table name the statement does not qualify,
/// partway through the import.
fn require_source(
    active: Option<&str>,
    offset: u64,
    lookup: &mut Targets<'_>,
) -> Result<(), PreflightError> {
    let active = active.ok_or(PreflightError::MissingDatabase { offset })?;
    lookup.get(active);
    Ok(())
}

/// Neither parser handles mysqldump's ALTER TABLE … ENABLE/DISABLE KEYS.
/// Replay it as ordinary DDL because it commits even on InnoDB.
fn key_toggle_references(source: &str, tokens: &[Token]) -> Option<StatementReferences> {
    let [table @ .., action, keys, end] = tokens else {
        return None;
    };
    let span = |token: &Token| token.span.start() as usize..token.span.end() as usize;
    let action = source.get(span(action))?;
    if !(action.eq_ignore_ascii_case("ENABLE") || action.eq_ignore_ascii_case("DISABLE"))
        || !source.get(span(keys))?.eq_ignore_ascii_case("KEYS")
        || end.kind != TokenKind::Punctuation(Punctuation::Semicolon)
    {
        return None;
    }
    let mut references = StatementReferences::default();
    let name = match table {
        [name] => name,
        [database, dot, name] if dot.kind == TokenKind::Punctuation(Punctuation::Dot) => {
            references.databases.push(DatabaseReference {
                name: token_identifier(source, database)?,
                span: span(database),
            });
            name
        }
        _ => return None,
    };
    token_identifier(source, name)?;
    Some(references)
}

fn reference_patches(
    source: &[u8],
    offset: u64,
    references: StatementReferences,
    active: Option<&str>,
    lookup: &mut Targets<'_>,
    source_span: impl Fn(Range<usize>) -> Option<Range<usize>>,
) -> Result<Vec<Patch>, PreflightError> {
    let mut spans = Vec::new();
    for reference in &references.databases {
        if is_system_database(&reference.name) {
            return Err(PreflightError::SystemDatabaseReference {
                offset,
                database: reference.name.clone(),
            });
        }
        let span =
            source_span(reference.span.clone()).ok_or(PreflightError::InvalidSpan { offset })?;
        if !verified_identifier(source, span.clone(), &reference.name) {
            return Err(PreflightError::InvalidSpan { offset });
        }
        spans.push(span);
    }
    // Look targets up only once the statement is accepted, so a skipped
    // routine never asks for an allocation.
    require_source(active, offset, lookup)?;
    let mut edits = Vec::new();
    for (reference, span) in references.databases.iter().zip(spans) {
        if let Some(target) = lookup.get(&reference.name) {
            edits.push(name_patch(source, offset, span, target)?);
        }
    }
    for definer in references.definers {
        let span = source_span(definer).ok_or(PreflightError::InvalidSpan { offset })?;
        let expected = source
            .get(span.clone())
            .ok_or(PreflightError::InvalidSpan { offset })?;
        if !expected
            .get(..7)
            .is_some_and(|name| name.eq_ignore_ascii_case(b"DEFINER"))
        {
            return Err(PreflightError::InvalidSpan { offset });
        }
        edits.push(Patch {
            range: offset + span.start as u64..offset + span.end as u64,
            expected: expected.to_vec(),
            replacement: DEFINER_REPLACEMENT.to_vec(),
        });
    }
    Ok(edits)
}

fn name_patch(
    source: &[u8],
    offset: u64,
    span: Range<usize>,
    target: &str,
) -> Result<Patch, PreflightError> {
    let expected = source
        .get(span.clone())
        .ok_or(PreflightError::InvalidSpan { offset })?;
    Ok(Patch {
        range: offset + span.start as u64..offset + span.end as u64,
        expected: expected.to_vec(),
        replacement: format!("`{target}`").into_bytes(),
    })
}

pub fn is_system_database(name: &str) -> bool {
    ["mysql", "sys", "performance_schema", "information_schema"]
        .iter()
        .any(|system| name.eq_ignore_ascii_case(system))
}

fn unsupported(offset: u64, error: impl std::fmt::Display) -> PreflightError {
    PreflightError::Unsupported {
        offset,
        message: error.to_string(),
    }
}
