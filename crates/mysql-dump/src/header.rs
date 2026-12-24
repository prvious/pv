use std::io::{self, Read};

use memchr::memmem;
use thiserror::Error;

use crate::reader::{Frame, scan};

const MAX_HEADER_BYTES: u64 = 64 * 1024;

#[derive(Debug, Error)]
pub enum HeaderError {
    #[error("could not read dump header: {0}")]
    Io(#[from] io::Error),
    #[error("dump header is not UTF-8")]
    InvalidUtf8,
    #[error("dump header names conflicting source databases")]
    ConflictingDatabases,
    #[error("database header extends beyond the first 64 KiB of the dump")]
    TruncatedDatabase,
}

/// Read the optional database name from the leading `mysqldump` or phpMyAdmin
/// comments. Only the first 64 KiB can supply a name. At the boundary, check
/// for EOF so a longer database name never becomes a truncated one.
pub fn source_database_header(input: impl Read) -> Result<Option<String>, HeaderError> {
    let mut prefix = Vec::new();
    input.take(MAX_HEADER_BYTES + 1).read_to_end(&mut prefix)?;
    let truncated = prefix.len() as u64 > MAX_HEADER_BYTES;
    prefix.truncate(MAX_HEADER_BYTES as usize);
    let source = prefix.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&prefix);
    let mut database: Option<String> = None;
    let mut statement_ends = None;
    let mut rest = source;
    loop {
        rest = rest.trim_ascii_start();
        let start = source.len() - rest.len();
        if let Some(tail) = rest.strip_prefix(b";") {
            rest = tail;
            continue;
        }
        if let Some(block) = rest
            .strip_prefix(b"/*")
            .filter(|block| !block.starts_with(b"!"))
        {
            let Some(end) = memmem::find(block, b"*/") else {
                break;
            };
            rest = &block[end + 2..];
            continue;
        }
        // phpMyAdmin writes its connection setup before the database comment.
        if connection_setup(rest) {
            let ends = statement_ends.get_or_insert_with(|| {
                let mut ends = Vec::new();
                // Only complete statements can be skipped. The bounded
                // prefix can end inside SQL.
                let _ = scan(source, |frame| {
                    if let Frame::Sql { range, .. } = frame {
                        ends.push(range.end as usize);
                    }
                    Ok(())
                });
                ends.into_iter()
            });
            let Some(end) = ends.find(|&end| end > start) else {
                break;
            };
            rest = &source[end..];
            continue;
        }
        let Some(line) = rest.split_inclusive(|&byte| byte == b'\n').next() else {
            break;
        };
        rest = &rest[line.len()..];
        if line.starts_with(b"#") {
            continue;
        }
        let Some(comment) = line.trim_ascii_end().strip_prefix(b"--") else {
            break;
        };
        if !comment.is_empty() && !comment[0].is_ascii_whitespace() {
            break;
        }
        // A trailing comment on a setup statement is not a header line.
        if source[..start]
            .rsplit(|&byte| byte == b'\n')
            .next()
            .is_some_and(|before| !before.trim_ascii().is_empty())
        {
            continue;
        }
        let comment = std::str::from_utf8(comment.trim_ascii_start())
            .map_err(|_| HeaderError::InvalidUtf8)?;
        let candidate = if let Some(rest) = comment.strip_prefix("Host:") {
            rest.split_once("Database:").map(|(_, name)| name.trim())
        } else {
            comment.strip_prefix("Database:").map(str::trim)
        };
        let Some(candidate) = candidate.filter(|name| !name.is_empty()) else {
            continue;
        };
        if truncated && rest.is_empty() && !line.ends_with(b"\n") {
            return Err(HeaderError::TruncatedDatabase);
        }
        let candidate = candidate
            .strip_prefix('`')
            .and_then(|name| name.strip_suffix('`'))
            .unwrap_or(candidate)
            .replace("``", "`");
        if database
            .as_ref()
            .is_some_and(|previous| previous != &candidate)
        {
            return Err(HeaderError::ConflictingDatabases);
        }
        database = Some(candidate);
    }
    Ok(database)
}

fn connection_setup(source: &[u8]) -> bool {
    let (code, versioned) = if let Some(body) = source.strip_prefix(b"/*!") {
        let version_length = body.iter().take_while(|byte| byte.is_ascii_digit()).count();
        (body[version_length..].trim_ascii_start(), true)
    } else {
        (source, false)
    };
    let starts = |prefix: &[u8]| {
        code.get(..prefix.len())
            .is_some_and(|start| start.eq_ignore_ascii_case(prefix))
    };
    starts(b"SET ") || (!versioned && starts(b"START TRANSACTION"))
}
