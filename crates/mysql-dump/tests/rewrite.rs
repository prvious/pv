use mysql_dump::{Edit, Patch, RewriteError, write_transformed};

const NO_INSERTS: &[u8] = b"null\n";

#[test]
fn changed_source_is_rejected_before_success() {
    let result = write_transformed(
        b"USE `other`;".as_slice(),
        Vec::new(),
        NO_INSERTS,
        [Edit::Patch(Patch {
            range: 4..11,
            expected: b"`admin`".to_vec(),
            replacement: b"`google_admin`".to_vec(),
        })],
    );
    assert!(matches!(
        result,
        Err(RewriteError::SourceMismatch { start: 4 })
    ));
}

#[test]
fn whole_frame_omission_streams_and_keeps_lines() -> Result<(), Box<dyn std::error::Error>> {
    let body = "x".repeat(16_000) + "\r\nskipped\n";
    let source = format!("before;{body}after;");
    let mut output = Vec::new();
    write_transformed(
        source.as_bytes(),
        &mut output,
        NO_INSERTS,
        [Edit::Skip(7..(7 + body.len() as u64))],
    )?;
    assert_eq!(output, b"before;\n\nafter;");
    assert!(matches!(
        write_transformed(
            b"short".as_slice(),
            Vec::new(),
            NO_INSERTS,
            [Edit::Skip(0..8)]
        ),
        Err(RewriteError::TruncatedSource { start: 0 })
    ));
    Ok(())
}

#[test]
fn overlapping_omission_and_patch_are_rejected() {
    let result = write_transformed(
        b"USE `admin`;".as_slice(),
        Vec::new(),
        NO_INSERTS,
        [
            Edit::Skip(0..4),
            Edit::Patch(Patch {
                range: 3..10,
                expected: b" `admin".to_vec(),
                replacement: b"x".to_vec(),
            }),
        ],
    );
    assert!(matches!(
        result,
        Err(RewriteError::InvalidRange { start: 3 })
    ));
}
