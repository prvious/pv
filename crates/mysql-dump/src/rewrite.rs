use std::io::{self, BufReader, Read, Write};
use std::ops::Range;

use thiserror::Error;

/// Source-verified replacement for one parsed identifier span.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Patch {
    pub range: Range<u64>,
    pub expected: Vec<u8>,
    pub replacement: Vec<u8>,
}

/// A verified identifier patch or a complete frame to omit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Edit {
    Patch(Patch),
    Skip(Range<u64>),
}

impl Edit {
    fn range(&self) -> &Range<u64> {
        match self {
            Self::Patch(patch) => &patch.range,
            Self::Skip(range) => range,
        }
    }
}

#[derive(Debug, Error)]
pub enum RewriteError {
    #[error("could not read or write dump: {0}")]
    Io(#[from] io::Error),
    #[error("edit at byte {start} has an invalid range or overlaps a previous edit")]
    InvalidRange { start: u64 },
    #[error("source bytes changed at patch byte {start}")]
    SourceMismatch { start: u64 },
    #[error("source ended before edit byte {start}")]
    TruncatedSource { start: u64 },
}

/// Copy a source dump while replacing verified, ordered identifier spans.
///
/// The input and patch iterator can both be streamed. A caller must first
/// preflight the entire source and use an immutable private snapshot here.
pub fn write_patched<R, W, I>(source: R, output: W, patches: I) -> Result<(), RewriteError>
where
    R: Read,
    W: Write,
    I: IntoIterator<Item = Patch>,
{
    write_transformed(source, output, patches.into_iter().map(Edit::Patch))
}

/// Stream verified patches and whole-frame omissions from a private snapshot.
/// Keep line breaks in omitted frames so client errors still name source lines.
/// Edits must be ordered and non-overlapping, after complete preflight.
pub fn write_transformed<R, W, I>(source: R, output: W, edits: I) -> Result<(), RewriteError>
where
    R: Read,
    W: Write,
    I: IntoIterator<Item = Edit>,
{
    write_checked_edits(source, output, edits.into_iter().map(Ok))
}

/// Store one verified insert patch, or mark the completed stream at EOF.
/// The insert prefix was checked as UTF-8 before collecting references.
pub(crate) fn spool_insert_patch(output: &mut dyn Write, patch: Option<&Patch>) -> io::Result<()> {
    let record = if let Some(patch) = patch {
        let expected = std::str::from_utf8(&patch.expected).map_err(io::Error::other)?;
        let replacement = std::str::from_utf8(&patch.replacement).map_err(io::Error::other)?;
        Some((patch.range.start, expected, replacement))
    } else {
        None
    };
    serde_json::to_writer(&mut *output, &record)?;
    output.write_all(b"\n")
}

/// Replay edits from preflight in source order. The insert patch file is read
/// incrementally and must belong to the same private snapshot as the plan.
pub fn write_transformed_with_insert_patches(
    source: impl Read,
    output: impl Write,
    insert_patches: impl Read,
    edits: impl IntoIterator<Item = Edit>,
) -> Result<(), RewriteError> {
    let mut records = serde_json::Deserializer::from_reader(BufReader::new(insert_patches))
        .into_iter::<Option<(u64, String, String)>>();
    let mut inserts = std::iter::from_fn(move || match records.next() {
        Some(Ok(record)) => record.map(Ok),
        Some(Err(error)) => Some(Err(io::Error::from(error))),
        None => Some(Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "import insert patches ended before the completion marker",
        ))),
    })
    .fuse()
    .peekable();
    let mut edits = edits.into_iter().peekable();
    let merged = std::iter::from_fn(move || {
        let insert_first = match inserts.peek() {
            Some(Ok((offset, _, _))) => {
                edits.peek().is_none_or(|edit| *offset < edit.range().start)
            }
            Some(Err(_)) => true,
            None => false,
        };
        if !insert_first {
            return edits.next().map(Ok);
        }
        inserts.next().map(|record| {
            let (start, expected, replacement) = record?;
            let end = start
                .checked_add(expected.len() as u64)
                .ok_or(RewriteError::InvalidRange { start })?;
            Ok(Edit::Patch(Patch {
                range: start..end,
                expected: expected.into_bytes(),
                replacement: replacement.into_bytes(),
            }))
        })
    });
    write_checked_edits(source, output, merged)
}

fn write_checked_edits(
    mut source: impl Read,
    mut output: impl Write,
    edits: impl IntoIterator<Item = Result<Edit, RewriteError>>,
) -> Result<(), RewriteError> {
    let mut offset = 0_u64;
    let mut buffer = [0; 8192];
    for edit in edits {
        let edit = edit?;
        let range = edit.range();
        let start = range.start;
        let end = range.end;
        let Some(length) = end.checked_sub(start) else {
            return Err(RewriteError::InvalidRange { start });
        };
        if start < offset || length == 0 {
            return Err(RewriteError::InvalidRange { start });
        }
        let gap = start - offset;
        let copied = io::copy(&mut source.by_ref().take(gap), &mut output)?;
        if copied != gap {
            return Err(RewriteError::TruncatedSource { start });
        }
        match edit {
            Edit::Patch(patch) => {
                if length != patch.expected.len() as u64 {
                    return Err(RewriteError::InvalidRange { start });
                }
                // A DEFINER can span arbitrary amounts of whitespace.
                for expected in patch.expected.chunks(buffer.len()) {
                    let observed = &mut buffer[..expected.len()];
                    source.read_exact(observed)?;
                    if observed != expected {
                        return Err(RewriteError::SourceMismatch { start });
                    }
                }
                output.write_all(&patch.replacement)?;
            }
            Edit::Skip(_) => {
                let mut skipped = source.by_ref().take(length);
                while skipped.limit() > 0 {
                    let read = skipped.read(&mut buffer)?;
                    if read == 0 {
                        return Err(RewriteError::TruncatedSource { start });
                    }
                    let lines = buffer[..read].iter().filter(|byte| **byte == b'\n').count();
                    buffer[..lines].fill(b'\n');
                    output.write_all(&buffer[..lines])?;
                }
            }
        }
        offset = end;
    }
    io::copy(&mut source, &mut output)?;
    Ok(())
}
