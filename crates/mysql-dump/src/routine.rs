use std::ops::Range;

use thiserror::Error;

use crate::stored_routine::{MAX_ROUTINE_BYTES, Tokens, analyze_stored_routine, with_semicolon};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RoutineAction {
    Create,
    Drop,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum RoutineKind {
    Function,
    Procedure,
}

/// Name of a routine definition or drop in a framed dump statement.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RoutineReference {
    pub action: RoutineAction,
    pub kind: RoutineKind,
    /// Decoded source database qualifier, or `None` for an unqualified name.
    pub database: Option<String>,
    /// Decoded routine identifier, without backticks.
    pub name: String,
    /// Byte range of the raw routine identifier within the original frame.
    pub name_span: Range<usize>,
}

/// Decoded source database and routine name. Routine names match without
/// regard to case, as in MySQL; database names match exactly.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct RoutineName {
    pub database: String,
    pub name: String,
}

#[derive(Debug, Error)]
pub enum RoutineError {
    #[error("routine statement is too large to inspect")]
    TooLarge,
    #[error("statement does not end with its declared delimiter")]
    MissingDelimiter,
    #[error("could not tokenize routine statement: {message}")]
    Lexical { message: String },
    #[error("routine name or statement boundary is unsupported")]
    InvalidName,
    #[error("routine frame contains an unsupported body boundary or trailing SQL")]
    InvalidBoundary,
}

/// Identify a routine in one framed statement without authorizing its body.
/// This lets preflight omit an explicitly skipped routine even when its body uses
/// syntax the SQL parser cannot inspect. The caller must skip the entire frame.
/// Other statements return `None`; the complete frame is still tokenized.
pub fn routine_reference(
    source: &str,
    delimiter: &[u8],
) -> Result<Option<RoutineReference>, RoutineError> {
    if source.len() > MAX_ROUTINE_BYTES {
        return Err(RoutineError::TooLarge);
    }
    let sql = with_semicolon(source, delimiter).ok_or(RoutineError::MissingDelimiter)?;
    let tokens = Tokens::new(&sql).map_err(|error| RoutineError::Lexical {
        message: error.to_string(),
    })?;
    let (action, exists): (_, &[&str]) = if tokens.is(0, "CREATE") {
        (RoutineAction::Create, &["IF", "NOT", "EXISTS"])
    } else if tokens.is(0, "DROP") {
        (RoutineAction::Drop, &["IF", "EXISTS"])
    } else {
        return Ok(None);
    };
    let mut next = 1;
    if action == RoutineAction::Create && tokens.is(next, "DEFINER") {
        next = after_definer(&tokens, next)?;
    }
    let kind = if tokens.is(next, "PROCEDURE") {
        RoutineKind::Procedure
    } else if tokens.is(next, "FUNCTION") {
        RoutineKind::Function
    } else {
        return Ok(None);
    };
    next += 1;
    if tokens.is(next, "IF") {
        for word in exists {
            if !tokens.is(next, word) {
                return Err(RoutineError::InvalidName);
            }
            next += 1;
        }
    }
    let mut database = None;
    if tokens.is(next + 1, ".") {
        database = Some(tokens.identifier(next).ok_or(RoutineError::InvalidName)?);
        next += 2;
    }
    let name = tokens.identifier(next).ok_or(RoutineError::InvalidName)?;
    let name_span = tokens.span(next);
    next += 1;
    match action {
        RoutineAction::Create if tokens.is(next, "(") => {
            // Let the parser settle boundaries the token scan cannot prove.
            if !ends_with_body(&tokens, next) && analyze_stored_routine(source, delimiter).is_err()
            {
                return Err(RoutineError::InvalidBoundary);
            }
        }
        RoutineAction::Drop if only_semicolons(&tokens, next) => {}
        _ => return Err(RoutineError::InvalidName),
    }
    Ok(Some(RoutineReference {
        action,
        kind,
        database,
        name,
        name_span,
    }))
}

/// The position after `DEFINER = account`. The tokenizer reads `@host` as one
/// token or two.
fn after_definer(tokens: &Tokens<'_>, definer: usize) -> Result<usize, RoutineError> {
    let account = definer + 2;
    if !tokens.is(definer + 1, "=") {
        return Err(RoutineError::InvalidName);
    }
    if tokens.is(account, "CURRENT_USER") && tokens.is(account + 1, "(") {
        return if tokens.is(account + 2, ")") {
            Ok(account + 3)
        } else {
            Err(RoutineError::InvalidName)
        };
    }
    Ok(match tokens.text(account + 1) {
        "@" => account + 3,
        host if host.starts_with('@') => account + 2,
        _ => account + 1,
    })
}

/// Whether a routine the parser cannot read is the only statement in its
/// frame. Omitting the frame must not silently drop SQL that follows it.
fn ends_with_body(tokens: &Tokens<'_>, parameters: usize) -> bool {
    let Some(begin) =
        (parameters..tokens.len()).find(|index| tokens.is_any(*index, &["BEGIN", ";"]))
    else {
        return false;
    };
    if tokens.is(begin, ";") {
        return only_semicolons(tokens, begin);
    }
    // `BEGIN` and `CASE` nest, and each closes with its own `END`.
    let mut depth = 0_usize;
    for index in begin..tokens.len() {
        if tokens.is(index, "BEGIN") || (tokens.is(index, "CASE") && !tokens.is(index - 1, "END")) {
            depth += 1;
        } else if tokens.is(index, "END")
            && !tokens.is_any(index + 1, &["IF", "LOOP", "WHILE", "REPEAT"])
        {
            depth -= 1;
            if depth == 0 {
                let labels = tokens
                    .identifier(begin - 2)
                    .filter(|_| tokens.is(begin - 1, ":"))
                    .zip(tokens.identifier(index + 1));
                let end = match labels {
                    Some((opening, closing)) if opening.eq_ignore_ascii_case(&closing) => index + 2,
                    _ => index + 1,
                };
                return only_semicolons(tokens, end);
            }
        }
    }
    false
}

/// Whether nothing but a statement's end follows. A script can write its own
/// `;` before a custom delimiter, which adds an empty statement.
fn only_semicolons(tokens: &Tokens<'_>, start: usize) -> bool {
    (start..tokens.len()).all(|index| tokens.is(index, ";"))
}
