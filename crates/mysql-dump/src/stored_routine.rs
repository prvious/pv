use std::collections::BTreeSet;
use std::ops::Range;

use squonk::dialect::{BuiltinDialect, tokenize_with_builtin};
use squonk::tokenizer::{LexError, Token, TokenKind};
use squonk::{ParseConfig, ast::Statement, dialect::MySql};
use thiserror::Error;

pub(crate) const MAX_ROUTINE_BYTES: usize = 8 * 1024 * 1024;
const UPDATE_JOIN: &str = " CROSS JOIN ";
/// MySQL also accepts these with empty parentheses, which the parser rejects.
/// All are reserved words, so a bare one is never a table or stored routine.
const OPTIONAL_PARENTHESES: [&str; 9] = [
    "CURRENT_DATE",
    "CURRENT_TIME",
    "CURRENT_TIMESTAMP",
    "CURRENT_USER",
    "LOCALTIME",
    "LOCALTIMESTAMP",
    "UTC_DATE",
    "UTC_TIME",
    "UTC_TIMESTAMP",
];

#[derive(Debug, Error)]
pub enum StoredRoutineError {
    #[error("stored routine is too large to inspect")]
    TooLarge,
    #[error("stored routine does not end with its declared delimiter")]
    MissingDelimiter,
    #[error("statement is not a CREATE FUNCTION or CREATE PROCEDURE")]
    WrongStatement,
    #[error("could not tokenize stored routine: {message}")]
    Lexical { message: String },
    #[error("unsupported SELECT INTO target in stored routine")]
    UnsupportedSelectInto,
    #[error("stored routine analysis changed UTF-8 boundaries")]
    InvalidNormalization,
    #[error("unsupported stored routine syntax: {message}")]
    UnsupportedSyntax { message: String },
}

impl From<LexError> for StoredRoutineError {
    fn from(error: LexError) -> Self {
        Self::Lexical {
            message: error.to_string(),
        }
    }
}

/// Analysis SQL and a map back to the original routine's byte offsets.
#[derive(Debug, PartialEq, Eq)]
pub struct StoredRoutineAnalysis {
    pub sql: String,
    /// The explicit collation of a function's return type, which `sql` omits.
    /// The server must have it to create the function.
    pub return_collation: Option<String>,
    /// Each respelled range of `sql`, in order, and the source range it replaced.
    replacements: Vec<(Range<usize>, Range<usize>)>,
}

impl StoredRoutineAnalysis {
    /// Map an unchanged identifier span in analysis SQL to its source bytes.
    pub fn source_span(&self, span: Range<usize>) -> Option<Range<usize>> {
        if span.start >= span.end || self.sql.get(span.clone()).is_none() {
            return None;
        }
        // Text after a replacement keeps its distance from the end of it.
        let (mut analysis_end, mut source_end) = (0, 0);
        for (replacement, original) in &self.replacements {
            if span.start < replacement.end && span.end > replacement.start {
                return None;
            }
            if replacement.end > span.start {
                break;
            }
            (analysis_end, source_end) = (replacement.end, original.end);
        }
        Some(source_end + span.start - analysis_end..source_end + span.end - analysis_end)
    }
}

/// A statement's tokens, read by position. There is no text past the last
/// token, so nothing matches there.
pub(crate) struct Tokens<'a> {
    sql: &'a str,
    tokens: Vec<Token>,
}

impl<'a> Tokens<'a> {
    pub(crate) fn new(sql: &'a str) -> Result<Self, LexError> {
        let tokens = tokenize_with_builtin(sql, BuiltinDialect::MySql)?;
        Ok(Self { sql, tokens })
    }

    pub(crate) fn len(&self) -> usize {
        self.tokens.len()
    }

    pub(crate) fn span(&self, index: usize) -> Range<usize> {
        self.tokens.get(index).map_or(0..0, |token| {
            token.span.start() as usize..token.span.end() as usize
        })
    }

    pub(crate) fn text(&self, index: usize) -> &'a str {
        self.sql.get(self.span(index)).unwrap_or_default()
    }

    /// Whether a token is this punctuation or unquoted word, in any case.
    pub(crate) fn is(&self, index: usize, expected: &str) -> bool {
        self.text(index).eq_ignore_ascii_case(expected)
    }

    pub(crate) fn is_any(&self, index: usize, expected: &[&str]) -> bool {
        expected.iter().any(|expected| self.is(index, expected))
    }

    /// A decoded name. Keywords such as `count` or `name` are valid names.
    pub(crate) fn identifier(&self, index: usize) -> Option<String> {
        let raw = self.text(index);
        match self.tokens.get(index)?.kind {
            TokenKind::Word | TokenKind::Keyword(_) => Some(raw.to_owned()),
            TokenKind::QuotedIdent => raw
                .strip_prefix('`')
                .and_then(|name| name.strip_suffix('`'))
                .map(|name| name.replace("``", "`")),
            _ => None,
        }
    }
}

/// Make a generated MySQL routine parseable for analysis while keeping every
/// byte offset unchanged. The original SQL must be retained for output. This
/// does not by itself authorize the routine's effects or database references.
pub fn normalize_stored_routine_for_analysis(
    source: &str,
    delimiter: &[u8],
) -> Result<String, StoredRoutineError> {
    let (normalized, _) = mask_for_parser(source, delimiter)?;
    validate_routine(&normalized)?;
    Ok(normalized)
}

/// Also respell statements the parser rejects in their MySQL form. The
/// original SQL is never replaced by this SQL, and an identifier it reports
/// maps back through [`StoredRoutineAnalysis::source_span`].
pub fn analyze_stored_routine(
    source: &str,
    delimiter: &[u8],
) -> Result<StoredRoutineAnalysis, StoredRoutineError> {
    let (masked, return_collation) = mask_for_parser(source, delimiter)?;
    if validate_routine(&masked).is_ok() {
        return Ok(StoredRoutineAnalysis {
            sql: masked,
            return_collation,
            replacements: Vec::new(),
        });
    }
    let mut sql = String::with_capacity(masked.len());
    let mut replacements = Vec::new();
    let mut cursor = 0;
    for (range, replacement) in respellings(&Tokens::new(&masked)?) {
        sql.push_str(
            masked
                .get(cursor..range.start)
                .ok_or(StoredRoutineError::InvalidNormalization)?,
        );
        let start = sql.len();
        sql.push_str(replacement);
        cursor = range.end;
        replacements.push((start..sql.len(), range));
    }
    sql.push_str(
        masked
            .get(cursor..)
            .ok_or(StoredRoutineError::InvalidNormalization)?,
    );
    validate_routine(&sql)?;
    Ok(StoredRoutineAnalysis {
        sql,
        return_collation,
        replacements,
    })
}

/// A trigger or event masked like a routine, or `None` for any other
/// statement or an unmaskable `INTO` target.
pub(crate) fn stored_object_analysis(statement: &str) -> Option<String> {
    // A longer delimiter leaves padding after the `;`.
    let (masked, _) = mask_for_parser(statement.trim_end(), b";").ok()?;
    Some(masked)
}

/// The statement with `;` in place of a delimiter the parser cannot read,
/// padded to keep every byte offset.
pub(crate) fn with_semicolon(source: &str, delimiter: &[u8]) -> Option<String> {
    let padding = delimiter.len().checked_sub(1)?;
    let end = source.as_bytes().strip_suffix(delimiter)?.len();
    Some(format!("{};{}", source.get(..end)?, " ".repeat(padding)))
}

/// Blank what the parser cannot read, keeping every byte offset: the local
/// variables a SELECT writes `INTO`, the empty parentheses of
/// [`OPTIONAL_PARENTHESES`], and a function's return collation, which is
/// returned for the caller to check. Expressions, names and calls stay.
fn mask_for_parser(
    source: &str,
    delimiter: &[u8],
) -> Result<(String, Option<String>), StoredRoutineError> {
    if source.len() > MAX_ROUTINE_BYTES {
        return Err(StoredRoutineError::TooLarge);
    }
    let sql = with_semicolon(source, delimiter).ok_or(StoredRoutineError::MissingDelimiter)?;
    let tokens = Tokens::new(&sql)?;
    let kind = (0..tokens.len())
        .take_while(|index| !tokens.is(*index, ";"))
        .find(|index| tokens.is_any(*index, &["FUNCTION", "PROCEDURE", "TRIGGER", "EVENT"]))
        .filter(|_| tokens.is(0, "CREATE"))
        .ok_or(StoredRoutineError::WrongStatement)?;
    let locals = local_names(&tokens);

    let mut masked = sql.clone().into_bytes();
    let mut blank = |range: Range<usize>| {
        for byte in &mut masked[range] {
            if !matches!(*byte, b'\n' | b'\r') {
                *byte = b' ';
            }
        }
    };
    let return_collation = return_collate(&tokens, kind).and_then(|collate| {
        let name = tokens.identifier(collate + 1)?;
        blank(tokens.span(collate));
        blank(tokens.span(collate + 1));
        Some(name)
    });
    // Parenthesis depth of the SELECT whose INTO list may follow. A SELECT ends
    // at its statement's semicolon or at the parenthesis closing its subquery.
    let mut select_depth = None;
    let mut depth = 0_usize;
    for index in 0..tokens.len() {
        if tokens.is(index, ";") {
            select_depth = None;
        } else if tokens.is(index, "(") {
            depth += 1;
        } else if tokens.is(index, ")") {
            depth = depth.saturating_sub(1);
            if select_depth.is_some_and(|select| depth < select) {
                select_depth = None;
            }
        } else if tokens.is(index, "SELECT") {
            select_depth.get_or_insert(depth);
        } else if select_depth.is_some() && tokens.is(index, "INTO") {
            let end = into_locals_end(&tokens, index + 1, &locals)
                .ok_or(StoredRoutineError::UnsupportedSelectInto)?;
            blank(tokens.span(index).start..end);
        } else if index > kind
            && tokens.is_any(index, &OPTIONAL_PARENTHESES)
            // `admin.current_date()` calls a stored function in that database.
            && !tokens.is(index - 1, ".")
            && tokens.is(index + 1, "(")
            && tokens.is(index + 2, ")")
        {
            // Before the kind this is the definer, whose span must stay whole.
            blank(tokens.span(index + 1));
            blank(tokens.span(index + 2));
        }
    }
    let masked = String::from_utf8(masked).map_err(|_| StoredRoutineError::InvalidNormalization)?;
    Ok((masked, return_collation))
}

/// The `COLLATE` in a function's `RETURNS type CHARSET name COLLATE name`,
/// which MySQL exports when the collation is not the character set's default.
/// The parser reads, and so checks, everything before it.
fn return_collate(tokens: &Tokens<'_>, kind: usize) -> Option<usize> {
    if !tokens.is(kind, "FUNCTION") {
        return None;
    }
    // Only the end of the parameters can come before `RETURNS`; a parameter
    // may itself be named `returns`.
    let returns = (kind + 1..tokens.len())
        .find(|index| tokens.is(*index, "RETURNS") && tokens.is(index - 1, ")"))?;
    let mut next = returns + 2;
    if tokens.is(next, "(") {
        // A length or a list of strings, so nothing nests.
        next = (next..tokens.len()).find(|index| tokens.is(*index, ")"))? + 1;
    }
    next += if tokens.is(next, "CHARSET") {
        2
    } else if tokens.is(next, "CHARACTER") && tokens.is(next + 1, "SET") {
        3
    } else {
        return None;
    };
    tokens.is(next, "COLLATE").then_some(next)
}

/// Lowercase names a SELECT can write `INTO`: the routine's parameters and
/// everything it declares.
fn local_names(tokens: &Tokens<'_>) -> BTreeSet<String> {
    let mut names = BTreeSet::new();
    let parameters = (0..tokens.len())
        .find(|index| tokens.is_any(*index, &["FUNCTION", "PROCEDURE"]))
        .and_then(|kind| (kind + 1..tokens.len()).find(|index| tokens.is(*index, "(")));
    if let Some(open) = parameters {
        let mut depth = 0_usize;
        for index in open..tokens.len() {
            if tokens.is(index, "(") {
                depth += 1;
            } else if tokens.is(index, ")") {
                depth -= 1;
                if depth == 0 {
                    break;
                }
            }
            // A type such as `DECIMAL(10,2)` has commas one level deeper.
            if depth == 1 && tokens.is_any(index, &["(", ","]) {
                let mode = tokens.is_any(index + 1, &["IN", "OUT", "INOUT"]);
                names.extend(tokens.identifier(index + 1 + usize::from(mode)));
            }
        }
    }
    for index in 0..tokens.len() {
        if tokens.is(index, "DECLARE") {
            let mut name_index = index + 1;
            while let Some(name) = tokens.identifier(name_index) {
                names.insert(name);
                if !tokens.is(name_index + 1, ",") {
                    break;
                }
                name_index += 2;
            }
        }
    }
    names
        .into_iter()
        .map(|name| name.to_ascii_lowercase())
        .collect()
}

/// Where a SELECT's list of local variables ends, or `None` when a target is
/// anything else, such as a server file.
fn into_locals_end(
    tokens: &Tokens<'_>,
    mut target: usize,
    locals: &BTreeSet<String>,
) -> Option<usize> {
    loop {
        let name = tokens.identifier(target)?.to_ascii_lowercase();
        if matches!(name.as_str(), "outfile" | "dumpfile")
            || !locals.contains(&name)
            || tokens.is(target + 1, ".")
        {
            return None;
        }
        if !tokens.is(target + 1, ",") {
            return Some(tokens.span(target).end);
        }
        target += 2;
    }
}

/// Edits, in order, that respell statements the parser rejects without
/// changing which objects they name.
fn respellings(tokens: &Tokens<'_>) -> Vec<(Range<usize>, &'static str)> {
    let mut edits = Vec::new();
    // Parenthesis depth inside the table list of an UPDATE.
    let mut update_depth = None;
    // The first token is `CREATE`.
    for index in 1..tokens.len() {
        let delete_target = tokens.is(index, "DELETE")
            && tokens.identifier(index + 1).is_some()
            && tokens.is(index + 2, "FROM");
        let drop_temporary = tokens.is(index, "DROP")
            && tokens.is(index + 1, "TEMPORARY")
            && tokens.is(index + 2, "TABLE");
        if delete_target || drop_temporary {
            edits.push((tokens.span(index + 1), " "));
        } else if tokens.is(index, "INSERT") {
            let mut table = index + 1;
            if tokens.is_any(table, &["LOW_PRIORITY", "HIGH_PRIORITY", "DELAYED"]) {
                edits.push((tokens.span(table), " "));
                table += 1;
            }
            if tokens.is(table, "IGNORE") {
                table += 1;
            }
            if tokens.identifier(table).is_some() && !tokens.is(table, "INTO") {
                let end = tokens.span(table - 1).end;
                edits.push((end..end, " INTO"));
            }
        } else if tokens.is(index, "UPDATE") {
            // Not `FOR UPDATE` or `ON DUPLICATE KEY UPDATE`.
            if !tokens.is_any(index - 1, &["FOR", "KEY"]) {
                update_depth = Some(0_usize);
            }
        } else if let Some(depth) = update_depth {
            update_depth = match tokens.text(index) {
                "(" => Some(depth + 1),
                ")" => Some(depth.saturating_sub(1)),
                ";" => None,
                word if depth == 0 && word.eq_ignore_ascii_case("SET") => None,
                text => {
                    if depth == 0 && text == "," {
                        edits.push((tokens.span(index), UPDATE_JOIN));
                    }
                    Some(depth)
                }
            };
        }
    }
    edits
}

fn validate_routine(sql: &str) -> Result<(), StoredRoutineError> {
    let parsed = squonk::parse_with(sql, ParseConfig::new(MySql)).map_err(|error| {
        StoredRoutineError::UnsupportedSyntax {
            message: error.to_string(),
        }
    })?;
    if !matches!(
        parsed.statements(),
        [Statement::CreateFunction { .. } | Statement::CreateProcedure { .. }]
    ) {
        return Err(StoredRoutineError::WrongStatement);
    }
    Ok(())
}
