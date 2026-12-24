use std::io::{self, Read};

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
    let mut offset = 0;
    let mut statement_ends = None;
    while let Some(line) = source[offset..]
        .split_inclusive(|&byte| byte == b'\n')
        .next()
    {
        let start = offset;
        offset += line.len();
        let trimmed = line.trim_ascii();
        if trimmed.is_empty() {
            continue;
        }
        let Some(comment) = trimmed.strip_prefix(b"--") else {
            if trimmed.eq_ignore_ascii_case(br"/*M!999999\- enable the sandbox mode */") {
                continue;
            }
            // phpMyAdmin writes its connection setup before the database comment.
            if connection_setup(trimmed) {
                let ends = statement_ends.get_or_insert_with(|| {
                    let mut ends = Vec::new();
                    // The bounded prefix can end inside SQL. Only complete
                    // statements can be skipped when looking for a header.
                    let _ = scan(source, |frame| {
                        if let Frame::Sql { range, .. } = frame {
                            ends.push(range.end as usize);
                        }
                        Ok(())
                    });
                    ends.into_iter()
                });
                if let Some(end) = ends.find(|&end| end > start) {
                    offset = end;
                    continue;
                }
            }
            break;
        };
        if !comment.is_empty() && !comment[0].is_ascii_whitespace() {
            break;
        }
        // A trailing comment on a setup statement is not a header line.
        if start != 0 && source[start - 1] != b'\n' {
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
        if truncated && offset == source.len() && !line.ends_with(b"\n") {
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

fn connection_setup(line: &[u8]) -> bool {
    let line = line.to_ascii_uppercase();
    line.starts_with(b"SET ")
        || line.starts_with(b"START TRANSACTION")
        || (line.starts_with(b"/*!") && line.windows(5).any(|word| word == b" SET "))
}
