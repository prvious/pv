use mysql_dump::{Frame, ReaderError, scan};

fn frames(source: &[u8]) -> Result<Vec<Frame>, ReaderError> {
    let mut found = Vec::new();
    scan(source, |frame| {
        found.push(frame);
        Ok::<_, ReaderError>(())
    })?;
    Ok(found)
}

#[test]
fn delimiters_inside_literals_comments_and_routines_do_not_split() -> Result<(), ReaderError> {
    let source = b"-- header ;\r\nDELIMITER $$\r\nCREATE PROCEDURE p() BEGIN SELECT 'a;$$', `a$$`; /* $$ */ SELECT 2; END$$\r\nDELIMITER ;\r\nINSERT INTO t VALUES ('a\\'; b', 'x'';y');\r\n";
    let found = frames(source)?;
    assert_eq!(found.len(), 2);
    assert_eq!(found[0].delimiter, b"$$");
    assert_eq!(found[1].delimiter, b";");
    assert!(source[..found[0].range.end as usize].ends_with(b"END$$"));
    assert!(source[..found[1].range.end as usize].ends_with(b"'x'';y');"));
    Ok(())
}

#[test]
fn unterminated_quote_is_rejected() {
    for source in [
        b"INSERT INTO t VALUES ('unfinished;".as_slice(),
        b"SELECT \"unfinished".as_slice(),
        b"SELECT `unfinished".as_slice(),
        b"/* unfinished".as_slice(),
        b"SELECT 'escaped\\".as_slice(),
    ] {
        assert!(matches!(frames(source), Err(ReaderError::Unterminated)));
    }
}

#[test]
fn final_delimiter_after_a_comment() -> Result<(), ReaderError> {
    for delimiter in ["//", "$$"] {
        let prefix = format!("/* generated! */\nDELIMITER {delimiter}   \n");
        let source = format!("{prefix}CREATE PROCEDURE p() BEGIN SELECT 1; END{delimiter}");
        assert_eq!(
            frames(source.as_bytes())?,
            [Frame {
                range: prefix.len() as u64..source.len() as u64,
                delimiter: delimiter.as_bytes().to_vec(),
            }]
        );
    }
    Ok(())
}

#[test]
fn dash_comment_requires_following_whitespace() -> Result<(), ReaderError> {
    let found = frames(b"-- comment;\nSELECT 1;--not-a-comment;\n")?;
    assert_eq!(found.len(), 2);
    Ok(())
}

#[test]
fn malformed_delimiters_fail_preflight() {
    for delimiter in [
        "",
        "--",
        "/*",
        "#",
        "'",
        "\"",
        "`",
        "\\",
        "a b",
        "a\tb",
        &"a".repeat(33),
    ] {
        let source = format!("DELIMITER {delimiter}\nSELECT 1{delimiter}\n");
        assert!(
            matches!(
                frames(source.as_bytes()),
                Err(ReaderError::InvalidDelimiter { offset: 0 })
            ),
            "{source:?}"
        );
    }
}

#[test]
fn final_sql_requires_a_delimiter_outside_comments() {
    for source in [
        "SELECT 1 -- trailing comment",
        "SELECT 1 -- trailing comment;",
        "SELECT 1 # trailing comment;",
    ] {
        assert!(
            matches!(
                frames(source.as_bytes()),
                Err(ReaderError::MissingDelimiter { offset: 0 })
            ),
            "{source}"
        );
    }
}
