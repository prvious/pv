use std::io::{self, BufRead, Read};

use memchr::memchr3;
use thiserror::Error;

use crate::policy::validate_parsed_statement;
use crate::reference::{StatementReferences, analyze_statement};

pub(crate) const MAX_PREFIX_BYTES: u64 = 64 * 1024;

#[derive(Debug, Error)]
pub enum InsertError {
    #[error("could not inspect large INSERT: {0}")]
    Io(#[from] io::Error),
    #[error("large statement is not a supported literal-only INSERT")]
    Unsupported,
}

/// Check literal values directly in the frame or stream its oversized tail.
/// The caller must check the returned references against the target map.
pub(crate) fn literal_insert_references<'a>(
    source: &'a [u8],
    tail: Option<impl BufRead>,
    delimiter: &[u8],
    last_prefix: &mut Option<(String, StatementReferences)>,
) -> Result<(&'a str, StatementReferences), InsertError> {
    let preview = &source[..source.len().min(MAX_PREFIX_BYTES as usize)];
    if delimiter != b";" || (tail.is_none() && !starts_with_insert(preview)) {
        return Err(InsertError::Unsupported);
    }
    for (index, keyword) in preview.windows(6).enumerate() {
        if !keyword.eq_ignore_ascii_case(b"VALUES") {
            continue;
        }
        if index > 0 && identifier_byte(preview[index - 1]) {
            continue;
        }
        if preview
            .get(index + 6)
            .is_some_and(|byte| identifier_byte(*byte))
        {
            continue;
        }
        let Some(prefix) = preview
            .get(..index + 6)
            .and_then(|bytes| std::str::from_utf8(bytes).ok())
        else {
            continue;
        };
        // Single-row dumps often repeat a byte-identical header. Cache just
        // its source spans, never values or decisions about the active database.
        let references = if let Some((previous, references)) = last_prefix
            && previous == prefix
        {
            references.clone()
        } else {
            let synthetic = format!("{prefix} (NULL);");
            let Ok((references, _, parsed)) = analyze_statement(&synthetic) else {
                continue;
            };
            if validate_parsed_statement(&parsed).is_err() {
                continue;
            }
            *last_prefix = Some((prefix.to_owned(), references.clone()));
            references
        };
        let values = &source[prefix.len()..];
        if let Some(tail) = tail {
            ValueReader {
                input: values.chain(tail),
            }
            .validate()?;
        } else {
            ValueReader { input: values }.validate()?;
        }
        return Ok((prefix, references));
    }
    Err(InsertError::Unsupported)
}

/// Whether a statement's first word is `INSERT` or `REPLACE`, past whitespace
/// and ordinary comments. An executable comment first is not.
fn starts_with_insert(mut rest: &[u8]) -> bool {
    loop {
        rest = rest.trim_ascii_start();
        if let Some(comment) = rest.strip_prefix(b"--").or_else(|| rest.strip_prefix(b"#")) {
            match comment.iter().position(|byte| *byte == b'\n') {
                Some(end) => rest = &comment[end..],
                None => return false,
            }
        } else if rest.starts_with(b"/*") && !rest.starts_with(b"/*!") {
            match rest.windows(2).position(|pair| pair == b"*/") {
                Some(end) => rest = &rest[end + 2..],
                None => return false,
            }
        } else {
            break;
        }
    }
    [b"INSERT".as_slice(), b"REPLACE"].iter().any(|word| {
        rest.get(..word.len())
            .is_some_and(|start| start.eq_ignore_ascii_case(word))
            && rest
                .get(word.len())
                .is_some_and(|byte| byte.is_ascii_whitespace())
    })
}

fn identifier_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_'
}

struct ValueReader<R> {
    input: R,
}

impl<R: BufRead> ValueReader<R> {
    fn peek(&mut self) -> Result<Option<u8>, InsertError> {
        Ok(self.input.fill_buf()?.first().copied())
    }

    fn next(&mut self) -> Result<Option<u8>, InsertError> {
        let value = self.peek()?;
        if value.is_some() {
            self.input.consume(1);
        }
        Ok(value)
    }

    /// Consume a run of bytes matching `class` and return its length.
    fn run(&mut self, class: impl Fn(u8) -> bool) -> Result<usize, InsertError> {
        let mut length = 0;
        loop {
            let buffer = self.input.fill_buf()?;
            let matched = buffer
                .iter()
                .position(|byte| !class(*byte))
                .unwrap_or(buffer.len());
            let ended = matched < buffer.len() || buffer.is_empty();
            self.input.consume(matched);
            length += matched;
            if ended {
                return Ok(length);
            }
        }
    }

    fn whitespace(&mut self) -> Result<(), InsertError> {
        self.run(|byte| byte.is_ascii_whitespace()).map(|_| ())
    }

    fn expect(&mut self, expected: u8) -> Result<(), InsertError> {
        if self.next()? == Some(expected) {
            Ok(())
        } else {
            Err(InsertError::Unsupported)
        }
    }

    fn validate(&mut self) -> Result<(), InsertError> {
        self.whitespace()?;
        loop {
            self.expect(b'(')?;
            self.whitespace()?;
            loop {
                self.literal()?;
                self.whitespace()?;
                match self.next()? {
                    Some(b',') => self.whitespace()?,
                    Some(b')') => break,
                    _ => return Err(InsertError::Unsupported),
                }
            }
            self.whitespace()?;
            match self.next()? {
                Some(b',') => self.whitespace()?,
                Some(b';') => {
                    return if self.next()?.is_none() {
                        Ok(())
                    } else {
                        Err(InsertError::Unsupported)
                    };
                }
                _ => return Err(InsertError::Unsupported),
            }
        }
    }

    fn literal(&mut self) -> Result<(), InsertError> {
        match self.peek()? {
            Some(b'\'' | b'"') => {
                let quote = self.next()?.ok_or(InsertError::Unsupported)?;
                self.quoted(quote)
            }
            Some(b'+' | b'-' | b'.' | b'0'..=b'9') => self.number(),
            Some(byte) if byte.is_ascii_alphabetic() || byte == b'_' => self.word(),
            _ => Err(InsertError::Unsupported),
        }
    }

    fn quoted(&mut self, quote: u8) -> Result<(), InsertError> {
        loop {
            // Most of a dump is string data, so skip ordinary bytes in bulk.
            let buffer = self.input.fill_buf()?;
            let ordinary = memchr3(quote, b'\\', 0, buffer).unwrap_or(buffer.len());
            self.input.consume(ordinary);
            match self.next()? {
                Some(b'\\') => {
                    self.next()?.ok_or(InsertError::Unsupported)?;
                }
                Some(byte) if byte == quote => {
                    if self.peek()? == Some(quote) {
                        self.next()?;
                    } else {
                        return Ok(());
                    }
                }
                Some(0) | None => return Err(InsertError::Unsupported),
                Some(_) => {}
            }
        }
    }

    fn word(&mut self) -> Result<(), InsertError> {
        // Every NULL is a word, so keep it off the heap.
        let mut buffer = [0; 32];
        let mut length = 0;
        while self.peek()?.is_some_and(identifier_byte) {
            if length == buffer.len() {
                return Err(InsertError::Unsupported);
            }
            buffer[length] = self.next()?.ok_or(InsertError::Unsupported)?;
            length += 1;
        }
        let word = &buffer[..length];
        if [b"NULL".as_slice(), b"TRUE", b"FALSE", b"DEFAULT"]
            .iter()
            .any(|candidate| word.eq_ignore_ascii_case(candidate))
        {
            return Ok(());
        }
        if [
            b"_binary".as_slice(),
            b"_utf8mb4",
            b"_utf8mb3",
            b"_latin1",
            b"x",
            b"b",
        ]
        .iter()
        .any(|candidate| word.eq_ignore_ascii_case(candidate))
        {
            if word.starts_with(b"_") {
                self.whitespace()?;
            }
            if let Some(quote @ (b'\'' | b'"')) = self.next()? {
                return self.quoted(quote);
            }
        }
        Err(InsertError::Unsupported)
    }

    fn digits(&mut self) -> Result<usize, InsertError> {
        self.run(|byte| byte.is_ascii_digit())
    }

    fn number(&mut self) -> Result<(), InsertError> {
        if self
            .peek()?
            .is_some_and(|byte| byte == b'+' || byte == b'-')
        {
            self.next()?;
        }
        let first_digit = self.peek()?;
        let integer_digits = self.digits()?;
        if integer_digits == 1
            && first_digit == Some(b'0')
            && self
                .peek()?
                .is_some_and(|byte| byte == b'x' || byte == b'X')
        {
            self.next()?;
            return if self.run(|byte| byte.is_ascii_hexdigit())? > 0 {
                Ok(())
            } else {
                Err(InsertError::Unsupported)
            };
        }
        let fraction_digits = if self.peek()? == Some(b'.') {
            self.next()?;
            self.digits()?
        } else {
            0
        };
        if integer_digits + fraction_digits == 0 {
            return Err(InsertError::Unsupported);
        }
        if self
            .peek()?
            .is_some_and(|byte| byte == b'e' || byte == b'E')
        {
            self.next()?;
            if self
                .peek()?
                .is_some_and(|byte| byte == b'+' || byte == b'-')
            {
                self.next()?;
            }
            if self.digits()? == 0 {
                return Err(InsertError::Unsupported);
            }
        }
        Ok(())
    }
}
