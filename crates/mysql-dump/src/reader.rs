use std::io::{self, BufRead, BufReader, Read};
use std::ops::Range;

use memchr::{memchr, memchr2};
use thiserror::Error;

const MAX_DIRECTIVE_LINE: usize = 128;
const SCAN_BUFFER_BYTES: usize = 256 * 1024;

/// Byte range of one complete SQL statement, including its current delimiter.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Frame {
    pub range: Range<u64>,
    pub delimiter: Vec<u8>,
}

/// Dump framing error. No SQL is safe to execute after this error.
#[derive(Debug, Error)]
pub enum ReaderError {
    #[error("could not read dump: {0}")]
    Io(#[from] io::Error),
    #[error("invalid DELIMITER directive at byte {offset}")]
    InvalidDelimiter { offset: u64 },
    #[error("unterminated quoted string or comment at end of dump")]
    Unterminated,
    #[error(
        "final statement is missing its delimiter. Check that the export is complete before importing"
    )]
    MissingDelimiter { offset: u64 },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    Normal,
    Single,
    Double,
    Backtick,
    QuotedAfter(u8),
    Escape(u8),
    Dash,
    DoubleDash,
    Slash,
    LineComment,
    BlockFirst,
    BlockComment,
    BlockStar,
}

struct Scanner<F> {
    callback: F,
    state: State,
    delimiter: Vec<u8>,
    tail: Vec<u8>,
    start: u64,
    has_code: bool,
    line_start: bool,
}

/// Frame a dump without retaining a complete statement in memory.
///
/// The callback receives source byte ranges. Callers can parse small statement
/// ranges and stream long `INSERT` values from the original file in a second
/// pass. The callback must reject `SET` statements that change string/identifier
/// lexing (notably `NO_BACKSLASH_ESCAPES` and `ANSI_QUOTES`) before scanning the
/// next statement. This reader does not classify SQL effects or authorize execution.
pub fn scan<R, F, E>(input: R, callback: F) -> Result<(), E>
where
    R: Read,
    F: FnMut(Frame) -> Result<(), E>,
    E: From<ReaderError>,
{
    let mut scanner = Scanner {
        callback,
        state: State::Normal,
        delimiter: vec![b';'],
        tail: Vec::new(),
        start: 0,
        has_code: false,
        line_start: true,
    };
    let mut reader = BufReader::with_capacity(SCAN_BUFFER_BYTES, input);
    let mut offset = 0_u64;
    let mut directive_candidate = Vec::with_capacity(MAX_DIRECTIVE_LINE);

    loop {
        let chunk = reader.fill_buf().map_err(ReaderError::from)?;
        if chunk.is_empty() {
            break;
        }
        let chunk_length = chunk.len();
        let mut index = 0;
        while index < chunk_length {
            let current = chunk[index];
            index += 1;
            offset += 1;
            if scanner.line_start && scanner.state == State::Normal && !scanner.has_code {
                // Leave the scanner at the start of the line until we know
                // whether this is a client command or SQL.
                directive_candidate.push(current);
                if current != b'\n' && directive_candidate.len() < MAX_DIRECTIVE_LINE {
                    continue;
                }
                scanner.directive_or_sql(&directive_candidate, offset)?;
                directive_candidate.clear();
            } else {
                scanner.feed(current, offset - 1)?;
            }

            let rest = &chunk[index..];
            // Skip string data up to the next closing quote or escape.
            let next = if let Some(marker) = scanner.state.quote() {
                if marker == b'`' {
                    memchr(marker, rest)
                } else {
                    memchr2(marker, b'\\', rest)
                }
            } else if scanner.state == State::Normal
                && scanner.has_code
                && let [delimiter] = scanner.delimiter[..]
            {
                // Outside strings, stop at quotes, comments and the delimiter.
                rest.iter().position(|byte| {
                    matches!(byte, b'\'' | b'"' | b'`' | b'-' | b'/' | b'#') || *byte == delimiter
                })
            } else {
                continue;
            };
            let run = next.unwrap_or(rest.len());
            if let Some(last) = rest[..run].last() {
                scanner.line_start = *last == b'\n';
            }
            index += run;
            offset += run as u64;
        }
        reader.consume(chunk_length);
    }

    if !directive_candidate.is_empty() {
        scanner.directive_or_sql(&directive_candidate, offset)?;
    }
    match scanner.state {
        State::Dash | State::Slash => {
            scanner.has_code = true;
            scanner.push_tail(
                if scanner.state == State::Dash {
                    b'-'
                } else {
                    b'/'
                },
                offset - 1,
            )?;
            scanner.state = State::Normal;
        }
        State::DoubleDash => {
            scanner.has_code = true;
            scanner.push_tail(b'-', offset - 2)?;
            scanner.push_tail(b'-', offset - 1)?;
            scanner.state = State::Normal;
        }
        _ => {}
    }
    match scanner.state {
        State::Single
        | State::Double
        | State::Backtick
        | State::Escape(_)
        | State::BlockFirst
        | State::BlockComment
        | State::BlockStar => return Err(ReaderError::Unterminated.into()),
        _ => {}
    }
    // Only a delimiter matched outside quotes and comments ends SQL.
    // Even an omitted system section can hide a cut before later databases.
    if scanner.has_code {
        return Err(ReaderError::MissingDelimiter {
            offset: scanner.start,
        }
        .into());
    }
    Ok(())
}

fn parse_delimiter(line: &[u8], offset: u64) -> Result<Option<Vec<u8>>, ReaderError> {
    let trimmed = line.strip_suffix(b"\n").unwrap_or(line);
    let trimmed = trimmed.strip_suffix(b"\r").unwrap_or(trimmed);
    let trimmed = trimmed
        .iter()
        .copied()
        .skip_while(|byte| *byte == b' ' || *byte == b'\t');
    let content: Vec<u8> = trimmed.collect();
    if content.len() < 10 || !content[..9].eq_ignore_ascii_case(b"DELIMITER") {
        return Ok(None);
    }
    if content[9] != b' ' && content[9] != b'\t' {
        return Ok(None);
    }
    let mut value: Vec<u8> = content[10..]
        .iter()
        .copied()
        .skip_while(|byte| *byte == b' ' || *byte == b'\t')
        .collect();
    while value
        .last()
        .is_some_and(|byte| *byte == b' ' || *byte == b'\t')
    {
        value.pop();
    }
    if value.is_empty()
        || value.len() > 32
        || value.iter().any(|byte| {
            !byte.is_ascii_graphic() || matches!(*byte, b'\\' | b'#' | b'\'' | b'"' | b'`')
        })
        || value.windows(2).any(|pair| pair == b"--" || pair == b"/*")
    {
        return Err(ReaderError::InvalidDelimiter { offset });
    }
    Ok(Some(value))
}

impl State {
    /// The closing quote of the string this state is inside, if any.
    fn quote(self) -> Option<u8> {
        match self {
            Self::Single => Some(b'\''),
            Self::Double => Some(b'"'),
            Self::Backtick => Some(b'`'),
            _ => None,
        }
    }
}

impl<F, E> Scanner<F>
where
    F: FnMut(Frame) -> Result<(), E>,
    E: From<ReaderError>,
{
    fn directive_or_sql(&mut self, line: &[u8], end: u64) -> Result<(), E> {
        let start = end - line.len() as u64;
        if let Some(delimiter) = parse_delimiter(line, start)? {
            self.delimiter = delimiter;
            self.start = end;
            self.tail.clear();
        } else {
            for (index, &byte) in line.iter().enumerate() {
                self.feed(byte, start + index as u64)?;
            }
        }
        Ok(())
    }

    fn feed(&mut self, byte: u8, offset: u64) -> Result<(), E> {
        let mut again = true;
        while again {
            again = false;
            match self.state {
                State::Normal => match byte {
                    b'\'' => self.open_quote(State::Single),
                    b'"' => self.open_quote(State::Double),
                    b'`' => self.open_quote(State::Backtick),
                    b'-' => self.state = State::Dash,
                    b'/' => self.state = State::Slash,
                    b'#' => self.open_comment(State::LineComment),
                    _ => {
                        if !byte.is_ascii_whitespace() {
                            self.has_code = true;
                        }
                        self.push_tail(byte, offset)?;
                    }
                },
                State::Dash => {
                    if byte == b'-' {
                        self.state = State::DoubleDash;
                    } else {
                        self.has_code = true;
                        self.state = State::Normal;
                        self.push_tail(b'-', offset - 1)?;
                        again = true;
                    }
                }
                State::DoubleDash => {
                    if byte.is_ascii_whitespace() {
                        self.open_comment(State::LineComment);
                        if byte == b'\n' {
                            self.state = State::Normal;
                        }
                    } else {
                        self.has_code = true;
                        self.state = State::Normal;
                        self.push_tail(b'-', offset - 2)?;
                        self.push_tail(b'-', offset - 1)?;
                        again = true;
                    }
                }
                State::Slash => {
                    if byte == b'*' {
                        self.open_comment(State::BlockFirst);
                    } else {
                        self.has_code = true;
                        self.state = State::Normal;
                        self.push_tail(b'/', offset - 1)?;
                        again = true;
                    }
                }
                State::LineComment => {
                    if byte == b'\n' {
                        self.state = State::Normal;
                    }
                }
                State::BlockFirst => {
                    if byte == b'!' {
                        self.has_code = true;
                    }
                    self.state = if byte == b'*' {
                        State::BlockStar
                    } else {
                        State::BlockComment
                    };
                }
                State::BlockComment => {
                    if byte == b'*' {
                        self.state = State::BlockStar;
                    }
                }
                State::BlockStar => {
                    if byte == b'/' {
                        self.state = State::Normal;
                    } else if byte != b'*' {
                        self.state = State::BlockComment;
                    }
                }
                State::Single | State::Double | State::Backtick => {
                    let marker = match self.state {
                        State::Single => b'\'',
                        State::Double => b'"',
                        _ => b'`',
                    };
                    if byte == b'\\' && marker != b'`' {
                        self.state = State::Escape(marker);
                    } else if byte == marker {
                        self.state = State::QuotedAfter(marker);
                    }
                }
                State::Escape(marker) => {
                    self.state = match marker {
                        b'\'' => State::Single,
                        b'"' => State::Double,
                        _ => State::Backtick,
                    };
                }
                State::QuotedAfter(marker) => {
                    if byte == marker {
                        self.state = match marker {
                            b'\'' => State::Single,
                            b'"' => State::Double,
                            _ => State::Backtick,
                        };
                    } else {
                        self.state = State::Normal;
                        again = true;
                    }
                }
            }
        }
        self.line_start = byte == b'\n';
        Ok(())
    }

    fn open_quote(&mut self, state: State) {
        self.has_code = true;
        self.tail.clear();
        self.state = state;
    }

    fn open_comment(&mut self, state: State) {
        self.tail.clear();
        self.state = state;
    }

    fn push_tail(&mut self, byte: u8, offset: u64) -> Result<(), E> {
        let ends = if let [delimiter] = self.delimiter.as_slice() {
            // The usual `;` needs no history.
            byte == *delimiter
        } else {
            self.tail.push(byte);
            if self.tail.len() > self.delimiter.len() {
                self.tail.remove(0);
            }
            self.tail == self.delimiter
        };
        if ends {
            (self.callback)(Frame {
                range: self.start..offset + 1,
                delimiter: self.delimiter.clone(),
            })?;
            self.start = offset + 1;
            self.has_code = false;
            self.tail.clear();
        }
        Ok(())
    }
}
