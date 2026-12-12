//! Benchmark fixtures for PV's SQLite state and real shim entry points.
//! JSON/map backends are immutable-fixture experiments, not live-cache implementations.

use std::collections::BTreeMap;

use anyhow::{Context, Result, bail, ensure};
use camino::{Utf8Path, Utf8PathBuf};
use rusqlite::OptionalExtension;
use serde::{Deserialize, Serialize};
use state::{Database, LinkProjectInput, ProjectRecord, PvPaths};

pub mod shim_fixture;

/// A serializable, complete projection of the inspected ProjectRecord.
/// Includes runtime extension decisions, not merely the path or project ID.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ProjectProjection {
    pub id: String,
    pub slug: String,
    pub mode: String,
    pub path: Utf8PathBuf,
    pub original_path: Utf8PathBuf,
    pub primary_hostname: Option<String>,
    pub config_path: Utf8PathBuf,
    pub desired_php_track: Option<String>,
    pub track: Option<String>,
    pub requested_extensions: Vec<String>,
    pub loaded_extensions: Vec<String>,
    pub ignored_extensions: Vec<String>,
    pub created_at: String,
    pub updated_at: String,
}

impl From<ProjectRecord> for ProjectProjection {
    fn from(project: ProjectRecord) -> Self {
        Self {
            id: project.id,
            slug: project.slug,
            mode: format!("{:?}", project.mode),
            path: project.path,
            original_path: project.original_path,
            primary_hostname: project.primary_hostname,
            config_path: project.config_path,
            desired_php_track: project.desired_php_track,
            track: project.php_runtime.track,
            requested_extensions: project.php_runtime.requested_extensions,
            loaded_extensions: project.php_runtime.loaded_extensions,
            ignored_extensions: project.php_runtime.ignored_extensions,
            created_at: project.created_at,
            updated_at: project.updated_at,
        }
    }
}

#[derive(Debug, Deserialize, Serialize)]
pub struct Snapshot {
    pub format: u32,
    pub immutable_fixture_only: bool,
    pub projects: BTreeMap<Utf8PathBuf, ProjectProjection>,
}

impl Snapshot {
    pub fn read(path: &Utf8Path) -> Result<Self> {
        let snapshot: Self = serde_json::from_str(&state::fs::read_to_string(path)?)?;
        ensure!(snapshot.format == 1, "unsupported snapshot format");
        ensure!(
            snapshot.immutable_fixture_only,
            "this backend only accepts frozen fixtures"
        );
        for (path, project) in &snapshot.projects {
            ensure!(path == &project.path, "snapshot key/path mismatch");
            validate_projection(project)?;
        }
        Ok(snapshot)
    }

    pub fn resolve(&self, query: &Utf8Path) -> Option<ProjectProjection> {
        query
            .ancestors()
            .find_map(|ancestor| self.projects.get(ancestor).cloned())
    }
}

#[derive(Debug, Serialize)]
pub struct FixtureInfo {
    pub root: Utf8PathBuf,
    pub home: Utf8PathBuf,
    pub query: Utf8PathBuf,
    pub projects: Utf8PathBuf,
    pub database: Utf8PathBuf,
    pub snapshot: Utf8PathBuf,
    pub project_count: usize,
    pub project_root: Utf8PathBuf,
    pub php_target: Utf8PathBuf,
    pub php_wrapper: Utf8PathBuf,
    pub composer_wrapper: Utf8PathBuf,
}

pub fn paths(root: &Utf8Path) -> PvPaths {
    PvPaths::for_home(root.join("home"))
}

pub fn seed(root: &Utf8Path, count: usize) -> Result<FixtureInfo> {
    ensure!(root.is_absolute(), "fixture root must be absolute");
    ensure!(count > 0, "at least one project is required");
    state::fs::ensure_user_dir(root)?;
    let canonical_root = state::fs::canonicalize(root)?;
    let root = &canonical_root;
    let paths = paths(root);
    ensure!(
        !paths.db().exists(),
        "refusing to overwrite an existing fixture/database"
    );
    let projects = root.join("projects");
    let mut database = Database::open(&paths)?;
    for index in 0..count {
        let project_root = projects.join(format!("app-{index:04}"));
        state::fs::ensure_user_dir(&project_root)?;
        state::fs::write_sensitive_file(
            &project_root.join("pv.yml"),
            "php:\n  version: \"8.4\"\n",
        )?;
        database.link_project(LinkProjectInput {
            path: project_root.clone(),
            original_path: project_root.clone(),
            primary_hostname: format!("app-{index:04}.test"),
            config_path: project_root.join("pv.yml"),
            desired_php_track: Some("8.4".to_owned()),
        })?;
    }
    let query = projects.join("app-0000/nested/deep");
    state::fs::ensure_user_dir(&query)?;
    let snapshot_path = root.join("snapshot.json");
    let snapshot = Snapshot {
        format: 1,
        immutable_fixture_only: true,
        projects: database
            .projects()?
            .into_iter()
            .map(|project| (project.path.clone(), ProjectProjection::from(project)))
            .collect(),
    };
    state::fs::write_sensitive_file(&snapshot_path, &serde_json::to_string(&snapshot)?)?;
    drop(database); // Fixture construction and checkpoint are never timed.
    Ok(FixtureInfo {
        root: root.to_owned(),
        home: paths.home().to_owned(),
        query,
        projects: projects.clone(),
        database: paths.db().to_owned(),
        snapshot: snapshot_path,
        project_count: count,
        project_root: projects.join("app-0000"),
        php_target: shim_fixture::php_release(&paths, "8.4").join("bin/php"),
        php_wrapper: paths.bin().join("php"),
        composer_wrapper: paths.bin().join("composer"),
    })
}

/// Only invoke during fixture setup, never as a live cache freshness mechanism.
pub fn refresh_frozen_snapshot(root: &Utf8Path) -> Result<()> {
    let database = open_production(&paths(root))?;
    let snapshot = Snapshot {
        format: 1,
        immutable_fixture_only: true,
        projects: database
            .projects()?
            .into_iter()
            .map(|project| (project.path.clone(), ProjectProjection::from(project)))
            .collect(),
    };
    state::fs::write_sensitive_file(
        &root.join("snapshot.json"),
        &serde_json::to_string(&snapshot)?,
    )?;
    Ok(())
}

pub fn open_production(paths: &PvPaths) -> Result<Database> {
    // Same admission/fallback cases as PR #522's private CLI helper.
    // Unexpected read errors must NOT be hidden by a writable-open retry.
    match Database::open_current_read_only(paths) {
        Ok(Some(database)) => return Ok(database),
        Ok(None) => {}
        Err(error) if error.is_write_denied() => {}
        Err(error) => return Err(error.into()),
    }
    Database::open(paths).context("PV state requires writable creation/migration or WAL repair")
}

pub fn open_raw_read_only(paths: &PvPaths) -> Result<Database> {
    Database::open_read_only(paths)?.context("fixture database is absent")
}

pub fn open_checked_read_only(paths: &PvPaths) -> Result<Database> {
    Database::open_current_read_only(paths)?.context("fixture database is absent or outdated")
}

pub fn resolve_scan(database: &Database, query: &Utf8Path) -> Result<Option<ProjectProjection>> {
    Ok(database
        .nearest_project_for_path(query)?
        .map(ProjectProjection::from))
}

/// Candidate algorithm: exact ancestor matches within ONE read transaction.
/// `state::testing::transaction` is an existing helper; adoption would move this
/// algorithm into state rather than exposing a new production testing hook.
pub fn resolve_ancestors(
    database: &mut Database,
    query: &Utf8Path,
) -> Result<Option<ProjectProjection>> {
    let result = state::testing::transaction(database, |transaction| {
        for ancestor in query.ancestors() {
            let row = transaction
                .query_row(
                    "SELECT id, project_slug, serves_http, path, original_path,
                 primary_hostname, config_path, desired_php_track, created_at, updated_at,
                 desired_php_requested_extensions_json, desired_php_loaded_extensions_json,
                 desired_php_ignored_extensions_json
                 FROM projects WHERE path = ?1",
                    [ancestor.as_str()],
                    |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, String>(1)?,
                            row.get::<_, i64>(2)?,
                            row.get::<_, String>(3)?,
                            row.get::<_, Option<String>>(4)?,
                            row.get::<_, String>(5)?,
                            row.get::<_, Option<String>>(6)?,
                            row.get::<_, Option<String>>(7)?,
                            row.get::<_, String>(8)?,
                            row.get::<_, String>(9)?,
                            row.get::<_, String>(10)?,
                            row.get::<_, String>(11)?,
                            row.get::<_, String>(12)?,
                        ))
                    },
                )
                .optional()?;
            if row.is_some() {
                return Ok(row);
            }
        }
        Ok(None)
    })?;
    let Some((
        id,
        slug,
        served,
        path,
        original,
        hostname,
        config,
        track,
        created,
        updated,
        requested,
        loaded,
        ignored,
    )) = result
    else {
        return Ok(None);
    };
    let path = Utf8PathBuf::from(path);
    let projection = ProjectProjection {
        id,
        slug,
        mode: match served {
            1 => "Served",
            0 => "ResourceOnly",
            other => bail!("unknown project mode {other}"),
        }
        .to_owned(),
        original_path: original
            .map(Utf8PathBuf::from)
            .unwrap_or_else(|| path.clone()),
        primary_hostname: (!hostname.ends_with(".invalid")).then_some(hostname),
        config_path: config
            .map(Utf8PathBuf::from)
            .unwrap_or_else(|| path.join("pv.yml")),
        path,
        desired_php_track: track.clone(),
        track,
        requested_extensions: serde_json::from_str(&requested)?,
        loaded_extensions: serde_json::from_str(&loaded)?,
        ignored_extensions: serde_json::from_str(&ignored)?,
        created_at: created,
        updated_at: updated,
    };
    validate_projection(&projection)?;
    Ok(Some(projection))
}

fn validate_projection(project: &ProjectProjection) -> Result<()> {
    // Match the inspected state's requested/ignored and loaded-extension checks.
    ensure!(
        matches!(project.mode.as_str(), "Served" | "ResourceOnly"),
        "invalid mode"
    );
    for extension in project
        .requested_extensions
        .iter()
        .chain(&project.ignored_extensions)
    {
        ensure!(
            !extension.trim().is_empty(),
            "empty requested/ignored extension"
        );
    }
    for extension in &project.loaded_extensions {
        ensure!(
            !extension.is_empty()
                && extension
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_'),
            "invalid loaded extension"
        );
    }
    Ok(())
}

pub fn resolve(
    root: &Utf8Path,
    query: &Utf8Path,
    backend: &str,
) -> Result<Option<ProjectProjection>> {
    ensure!(query.is_absolute(), "query path must be absolute");
    if backend == "json" {
        // Intentionally no claim of live freshness. Never run this backend with writers.
        return Ok(Snapshot::read(&root.join("snapshot.json"))?.resolve(query));
    }
    let paths = paths(root);
    let mut database = match backend {
        "production" | "ancestors" => open_production(&paths)?,
        "rw" => Database::open(&paths)?,
        "ro" => open_raw_read_only(&paths)?,
        other => bail!("unknown backend: {other}"),
    };
    let result = if backend == "ancestors" {
        resolve_ancestors(&mut database, query)?
    } else {
        resolve_scan(&database, query)?
    };
    drop(database); // Included in externally timed complete-cycle command.
    Ok(result)
}

pub fn write_track(root: &Utf8Path, query: &Utf8Path, track: &str) -> Result<ProjectProjection> {
    ensure!(
        matches!(track, "8.4" | "8.5"),
        "fixture writer only accepts 8.4 or 8.5"
    );
    let mut database = Database::open(&paths(root))?;
    let project = database
        .nearest_project_for_path(query)?
        .context("no project to update")?;
    database.replace_project_desired_php_track(&project.id, Some(track))?;
    let output = database
        .project_by_id(&project.id)?
        .context("updated project disappeared")?;
    drop(database);
    Ok(ProjectProjection::from(output))
}
