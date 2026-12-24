use std::collections::BTreeMap;
use std::io::Cursor;

use mysql_dump::{ImportPlan, PreflightError, preflight_dump, write_transformed};

/// Run the CLI's two passes using byte buffers for the snapshot and patch stream.
pub fn replay(
    source: &[u8],
    targets: &BTreeMap<String, String>,
    header: Option<&str>,
) -> Result<(ImportPlan, Vec<u8>), PreflightError> {
    let mut inserts = Vec::new();
    let plan = preflight_dump(
        source,
        &mut Cursor::new(source),
        targets,
        header,
        &mut inserts,
    )?;
    let mut output = Vec::new();
    write_transformed(source, &mut output, inserts.as_slice(), plan.edits.clone())
        .expect("a preflighted snapshot must replay against its own patch stream");
    Ok((plan, output))
}
