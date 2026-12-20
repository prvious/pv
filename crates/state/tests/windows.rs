#![cfg(windows)]

use anyhow::Result;
use state::testing::initialized_home;
use state::{
    Database, MonitorReservation, RuntimeLifecycleLock, StateError, UpdateLock, app_release, fs,
};

#[test]
fn powershell_needs_fresh_approval_for_a_command_approved_in_sh() -> Result<()> {
    let (_temp, paths) = initialized_home()?;
    let mut database = Database::open(&paths)?;
    let commands = ["echo $HOME".to_owned()];
    state::testing::execute(
        &mut database,
        "INSERT INTO hook_approvals(folder, command, approved_at) VALUES (?1, ?2, 'previous')",
        [paths.home().as_str(), &commands[0]],
    )?;
    assert_eq!(
        database.unapproved_hook_commands(paths.home(), &commands)?,
        commands
    );
    database.approve_hook_commands(paths.home(), &commands)?;
    assert!(
        database
            .unapproved_hook_commands(paths.home(), &commands)?
            .is_empty()
    );
    Ok(())
}

#[test]
fn database_and_logs_are_private_and_reject_extra_links() -> Result<()> {
    let (_temp, paths) = initialized_home()?;
    let db = Database::open(&paths)?;
    assert!(Database::open_current_read_only(&paths)?.is_some());
    assert!(pv_fs::windows::inspect(paths.db())?.private);
    drop(db);

    let log = paths.daemon_log();
    let file = fs::open_private_append_file(&log)?;
    assert_eq!(
        fs::file_identity(&log)?,
        Some(pv_fs::windows::identity(&file)?)
    );
    fs_err::hard_link(&log, paths.home().join("alias"))?;
    assert!(fs::open_private_append_file(&log).is_err());
    Ok(())
}

#[test]
fn exclusive_locks_and_monitor_handles_live_until_the_last_owner_exits() -> Result<()> {
    let (_temp, paths) = initialized_home()?;
    let shared = RuntimeLifecycleLock::acquire_shared(&paths)?;
    drop(RuntimeLifecycleLock::acquire_shared(&paths)?);
    assert!(matches!(
        RuntimeLifecycleLock::acquire_exclusive(&paths),
        Err(StateError::CoordinationLockHeld { .. })
    ));
    drop(shared);
    drop(RuntimeLifecycleLock::acquire_exclusive(&paths)?);

    let update = UpdateLock::acquire(&paths)?;
    assert!(matches!(
        UpdateLock::require_no_update_in_progress(&paths),
        Err(StateError::CoordinationLockHeld { .. })
    ));
    drop(update);
    UpdateLock::require_no_update_in_progress(&paths)?;

    let reservation = MonitorReservation::acquire(&paths, "gateway")?;
    let reader = pv_fs::open_file(&paths.monitor_lock("gateway"))?;
    assert!(MonitorReservation::adopt(&paths, "gateway", reader).is_err());
    let inherited = reservation.child_stdio()?;
    drop(reservation);
    assert!(matches!(
        MonitorReservation::acquire(&paths, "gateway"),
        Err(StateError::CoordinationLockHeld { .. })
    ));
    assert!(MonitorReservation::require_none_held(&paths).is_err());
    drop(inherited);
    MonitorReservation::require_none_held(&paths)?;
    Ok(())
}

#[test]
fn switching_and_rolling_back_a_release_keeps_open_files_on_the_old_version() -> Result<()> {
    let (_temp, paths) = initialized_home()?;
    let source = paths.home().join("build café.exe");
    for version in ["1.0.0", "1.1.0"] {
        fs_err::write(&source, version)?;
        app_release::install_binary(&paths, version, &source)?;
    }
    assert_eq!(app_release::active_version(&paths)?, None);
    app_release::activate(&paths, "1.0.0")?;
    let active = paths.active_pv_binary();
    let open = pv_fs::open_file(&active)?;
    let original = pv_fs::windows::identity(&open)?;
    for version in ["1.1.0", "1.1.0", "1.0.0"] {
        app_release::activate(&paths, version)?;
        assert_eq!(
            app_release::active_version(&paths)?.as_deref(),
            Some(version)
        );
        assert_eq!(fs::read_to_string(&active)?, version);
        for shim in ["php.exe", "composer.exe"] {
            assert_eq!(fs::read_to_string(&active.with_file_name(shim))?, version);
        }
        assert_eq!(pv_fs::windows::identity(&open)?, original);
    }
    assert_eq!(fs::file_identity(&active)?, Some(original));
    Ok(())
}
