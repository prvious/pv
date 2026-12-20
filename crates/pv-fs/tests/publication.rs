use std::io::{self, Write};

use camino_tempfile::tempdir;
use pv_fs::{Error, read_to_string, replace_atomically, write_with_mode};
#[cfg(windows)]
use std::os::windows::fs::OpenOptionsExt;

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

#[cfg(windows)]
#[test]
fn a_release_junction_outside_the_store_is_never_adopted_or_overwritten() {
    let root = tempdir().unwrap();
    let releases = root.path().join("releases");
    let outside = root.path().join("other");
    let link = root.path().join("current");
    pv_fs::create_dir_all(&releases.join("1.2.3")).unwrap();
    pv_fs::create_dir_all(&outside).unwrap();
    junction::create(&outside, &link).unwrap();
    assert!(pv_fs::windows::activate_release(&link, camino::Utf8Path::new("1.2.3")).is_err());
    assert_eq!(junction::get_target(&link).unwrap(), outside.as_std_path());
}

#[cfg(windows)]
#[test]
fn a_private_replacement_keeps_the_original_when_the_destination_denies_deletion() {
    let root = tempdir().unwrap();
    let target = root.path().join("credentials");
    write_with_mode(&target, "old", 0o600).unwrap();
    #[expect(
        clippy::disallowed_types,
        reason = "simulate another program denying delete sharing"
    )]
    let reader = std::fs::OpenOptions::new()
        .read(true)
        .share_mode(1)
        .open(&target)
        .unwrap();
    assert!(write_with_mode(&target, "new", 0o600).is_err());
    assert_eq!(read_to_string(&target).unwrap(), "old");
    assert_eq!(root.path().read_dir().unwrap().count(), 1);
    drop(reader);
    write_with_mode(&target, "new", 0o600).unwrap();
    assert_eq!(read_to_string(&target).unwrap(), "new");
    assert!(pv_fs::windows::inspect(&target).unwrap().private);
}

#[cfg(windows)]
#[test]
fn pruning_retries_an_in_use_release_after_the_last_reader_exits() -> pv_fs::Result<()> {
    let directory = tempdir().unwrap();
    let obsolete = directory.path().join("old");
    let program = obsolete.join("bin/php.exe");
    pv_fs::create_dir_all(program.parent().unwrap())?;
    write_with_mode(&program, "in use", 0o600)?;
    #[expect(clippy::disallowed_types, reason = "simulate an in-use executable")]
    let reader = std::fs::OpenOptions::new()
        .read(true)
        .share_mode(1)
        .open(&program)
        .unwrap();
    pv_fs::prune_release(&obsolete)?;
    assert!(program.exists());
    drop(reader);
    pv_fs::prune_release(&obsolete)?;
    assert!(!obsolete.exists());
    Ok(())
}
