use std::io::{self, Write};

use camino_tempfile::tempdir;
use pv_fs::{Error, read_to_string, replace_atomically, write_with_mode};

#[test]
fn failed_write_leaves_the_old_file_and_a_concurrent_sibling_intact() {
    let directory = tempdir().unwrap();
    let pid = directory.path().join("runtime.pid");
    let metadata = directory.path().join("runtime.json");
    write_with_mode(&pid, "123", 0o600).unwrap();
    let result: pv_fs::Result<()> = replace_atomically(&pid, |file| {
        file.write_all(b"4").unwrap();
        assert_eq!(read_to_string(&pid)?, "123");
        write_with_mode(&metadata, "{}", 0o600)?;
        Err(Error::new(&pid, io::Error::other("interrupted write")))
    });

    assert!(result.is_err());
    assert_eq!(read_to_string(&pid).unwrap(), "123");
    assert_eq!(read_to_string(&metadata).unwrap(), "{}");
    assert_eq!(directory.path().read_dir().unwrap().count(), 2);
}
