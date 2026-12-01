use anyhow::{Context, Result};
use camino::Utf8Path;
use camino_tempfile::tempdir;
use pv_perf::{ProjectProjection, Snapshot};
use state::{Database, LinkProjectInput, ProjectMode, ProjectPhpRuntimeInput};

fn assert_frozen_parity(
    root: &Utf8Path,
    query: &Utf8Path,
    expected: Option<&ProjectProjection>,
) -> Result<()> {
    for backend in ["production", "rw", "ro", "ancestors", "json"] {
        let actual = pv_perf::resolve(root, query, backend)?;
        assert_eq!(actual.as_ref(), expected, "{backend} at {query}");
    }
    Ok(())
}

#[test]
fn nested_projects_preserve_full_records_and_component_boundaries() -> Result<()> {
    let temporary = tempdir()?;
    let fixture = pv_perf::seed(temporary.path(), 2)?;
    let mut database = Database::open(&pv_perf::paths(&fixture.root))?;
    let parent = ProjectProjection::from(
        database
            .project_by_path(&fixture.project_root)?
            .context("parent fixture")?,
    );
    let nested_path = fixture.project_root.join("nested");
    state::fs::ensure_user_dir(&nested_path)?;
    let nested = database
        .link_project_with_mode(
            LinkProjectInput {
                path: nested_path.clone(),
                original_path: fixture.root.join("original-nested-project"),
                primary_hostname: String::new(),
                config_path: nested_path.join("custom.yml"),
                desired_php_track: Some("8.5".to_owned()),
            },
            ProjectMode::ResourceOnly,
        )?
        .project;
    let nested = ProjectProjection::from(database.replace_project_php_runtime(
        &nested.id,
        Some(&ProjectPhpRuntimeInput {
            track: "8.5".to_owned(),
            requested_extensions: vec!["redis".to_owned(), "not available".to_owned()],
            loaded_extensions: vec!["redis".to_owned()],
            ignored_extensions: vec!["not available".to_owned()],
        }),
    )?);
    assert!(nested.primary_hostname.is_none());
    drop(database);
    pv_perf::refresh_frozen_snapshot(&fixture.root)?;

    for query in [&nested_path, &nested_path.join("deep/child")] {
        assert_frozen_parity(&fixture.root, query, Some(&nested))?;
    }
    assert_frozen_parity(&fixture.root, &fixture.project_root, Some(&parent))?;
    assert_frozen_parity(
        &fixture.root,
        &fixture.project_root.join("nested-sibling"),
        Some(&parent),
    )?;
    for query in [
        fixture.projects.join("app-0000-sibling"),
        fixture.root.join("missing"),
    ] {
        assert_frozen_parity(&fixture.root, &query, None)?;
    }
    Ok(())
}

#[test]
fn live_resolvers_observe_committed_updates_while_snapshot_is_frozen() -> Result<()> {
    let temporary = tempdir()?;
    let fixture = pv_perf::seed(temporary.path(), 2)?;
    let frozen = Snapshot::read(&fixture.snapshot)?;
    let previous = frozen.resolve(&fixture.query).context("frozen fixture")?;
    let updated = pv_perf::write_track(&fixture.root, &fixture.query, "8.5")?;
    assert_ne!(updated.desired_php_track, previous.desired_php_track);
    for backend in ["production", "rw", "ro", "ancestors"] {
        assert_eq!(
            pv_perf::resolve(&fixture.root, &fixture.query, backend)?.as_ref(),
            Some(&updated)
        );
    }
    assert_eq!(frozen.resolve(&fixture.query).as_ref(), Some(&previous));
    assert_eq!(
        pv_perf::resolve(&fixture.root, &fixture.query, "json")?.as_ref(),
        Some(&previous)
    );
    Ok(())
}

#[test]
fn invalid_selected_extension_metadata_is_an_error_not_a_fast_miss() -> Result<()> {
    let temporary = tempdir()?;
    let fixture = pv_perf::seed(temporary.path(), 1)?;
    let mut database = Database::open(&pv_perf::paths(&fixture.root))?;
    state::testing::transaction(&mut database, |transaction| {
        transaction.execute(
            "UPDATE projects SET desired_php_loaded_extensions_json = ?1 WHERE path = ?2",
            [r#"["invalid-name"]"#, fixture.project_root.as_str()],
        )?;
        Ok(())
    })?;
    drop(database);
    for backend in ["production", "rw", "ro", "ancestors"] {
        assert!(
            pv_perf::resolve(&fixture.root, &fixture.query, backend).is_err(),
            "{backend}"
        );
    }
    Ok(())
}

#[test]
fn checked_opener_creates_missing_state_and_rejects_corruption() -> Result<()> {
    let temporary = tempdir()?;
    let paths = pv_perf::paths(temporary.path());
    assert!(Database::open_current_read_only(&paths)?.is_none());
    drop(pv_perf::open_production(&paths)?);
    assert!(Database::open_current_read_only(&paths)?.is_some());
    let mut current = pv_perf::open_production(&paths)?;
    assert!(current.record_global_php_default_track("8.4").is_err());
    drop(current);

    state::fs::write_sensitive_file(paths.db(), "not a SQLite database")?;
    assert!(pv_perf::open_production(&paths).is_err());
    assert_eq!(
        state::fs::read_to_string(paths.db())?,
        "not a SQLite database"
    );
    Ok(())
}

#[test]
fn overlay_reset_requires_the_persisted_extension_requirement() -> Result<()> {
    let temporary = tempdir()?;
    let fixture = pv_perf::seed(temporary.path(), 1)?;
    let paths = pv_perf::paths(&fixture.root);
    pv_perf::shim_fixture::seed_shim_fixture(
        &paths,
        Utf8Path::new(env!("CARGO_BIN_EXE_pv-perf-target")),
    )?;
    pv_perf::shim_fixture::seed_redis_overlay(&paths, &fixture.project_root)?;
    let overlay = paths.config().join("php-runtimes/8.4+redis/conf.d");
    assert!(state::fs::path_is_directory(&overlay)?);
    pv_perf::shim_fixture::reset_redis_overlay(&paths, &fixture.project_root)?;
    assert!(!state::fs::path_entry_exists(&overlay)?);

    pv_perf::shim_fixture::seed_redis_overlay(&paths, &fixture.project_root)?;
    pv_perf::write_track(&fixture.root, &fixture.query, "8.5")?;
    // Returning to the old track still leaves extensions cleared by write-track.
    pv_perf::write_track(&fixture.root, &fixture.query, "8.4")?;
    assert!(pv_perf::shim_fixture::reset_redis_overlay(&paths, &fixture.project_root).is_err());
    assert!(state::fs::path_is_directory(&overlay)?);
    Ok(())
}
