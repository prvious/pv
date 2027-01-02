use std::time::{Duration, SystemTime};

use anyhow::{Context, Result};
use camino::{Utf8Path, Utf8PathBuf};
use insta::{Settings, assert_debug_snapshot};
use pv_fake::write_fixture;
use resources::testing::write_php_extensions;
use resources::{ensure_php_runtime_overlay, resolve_persisted_php_extension_modules};
use rustix::fs::{AtFlags, CWD, Timespec, Timestamps, utimensat};
use serde_json::json;
use state::testing::{initialized_home, project_input, resource_only_input};
use state::{
    Database, JobStatus, PvPaths, ResourceTrack, RuntimeObservedStatus, RuntimeSubject, fs,
    php_runtime_input,
};

use crate::daemon_fixture::{wait_for_jobs, with_daemon};
use crate::host::daemon_log_events;

/// PV deletes leftovers once they are more than a day old.
const EXPIRED: Duration = Duration::from_secs(24 * 60 * 60 + 60);

#[tokio::test]
async fn daemon_start_removes_expired_leftovers_of_interrupted_work() -> Result<()> {
    let (tempdir, paths) = initialized_home()?;
    let root = paths.root();
    let leftover_directories = [
        ".removing-composer",
        "config/gateway/projects.previous.123.4.tmp",
        "resources/postgres/.removing-17",
        "resources/redis/8.2/.installing-8.2.1-pv1-123-0",
        "resources/redis/8.2/.installing-8.2.1-pv1.a1B2c3.tmp",
        "resources/redis/8.2/.removing-releases",
    ];
    let leftover_files = [
        "bin/releases/1.2.3/pv.a1B2c3.tmp",
        "certificates/ca.pem.a1B2c3.tmp",
        "certificates/projects/project/tls.key.a1B2c3.tmp",
        "config/gateway/Caddyfile.candidate.123.4.tmp",
        "downloads/0000000000000000000000000000000000000000000000000000000000000000-redis.tar.gz",
        "downloads/pv-app-1.2.3-123-0.tmp",
        "downloads/pv-helper-1.2.3-beta.1-123-0.tmp",
        "env.zsh.a1B2c3.tmp",
        "run/resources/redis/8.2.json.a1B2c3.tmp",
    ];
    let leftover_link = root.join("resources/redis/8.2/.tmpa1B2c3.tmp");
    let kept = [
        "config/gateway/Caddyfile.old.tmp",
        "config/gateway/projects/app.Caddyfile",
        // PV points the user to this one after a failed rollback.
        "downloads/pv-helper-rollback-123-0.tmp",
        "resources/postgres/18/etc/postgresql.conf.a1B2c3.tmp",
        "resources/redis/8.2/data/dump.rdb.a1B2c3.tmp",
        "resources/redis/8.2/releases/8.2.1-pv1/notes.a1B2c3.tmp",
    ];
    for directory in leftover_directories {
        write_fixture(&root.join(directory).join("file"), "")?;
    }
    for file in leftover_files.iter().chain(&kept) {
        write_fixture(&root.join(file), "")?;
    }
    fs::symlink_file(Utf8Path::new("releases/8.2.1-pv1"), &leftover_link)?;
    let outside = tempdir.path().join("outside/state.a1B2c3.tmp");
    write_fixture(&outside, "")?;
    fs::symlink_file(&tempdir.path().join("outside"), &root.join("run/outside"))?;

    let mut leftovers = leftover_directories
        .iter()
        .chain(&leftover_files)
        .map(|path| root.join(path))
        .collect::<Vec<_>>();
    leftovers.push(leftover_link);
    let mut survivors = kept.map(|path| root.join(path)).to_vec();
    survivors.push(outside);

    // One cleanup that fails must not stop the others.
    write_fixture(&root.join("config/php-runtimes"), "not a directory\n")?;

    restart_daemon(&paths).await?;
    assert_eq!(missing(&leftovers)?, [] as [&Utf8PathBuf; 0]);

    for path in leftovers.iter().chain(&survivors) {
        expire(path)?;
    }
    restart_daemon(&paths).await?;
    assert_eq!(missing(&leftovers)?, leftovers.iter().collect::<Vec<_>>());
    assert_eq!(missing(&survivors)?, [] as [&Utf8PathBuf; 0]);
    let failures = daemon_log_events(&paths)?
        .into_iter()
        .filter(|event| event["event"] == "leftover_cleanup_failed")
        .map(|event| (event["level"].clone(), event["subject"].clone()))
        .collect::<Vec<_>>();
    assert_eq!(failures, vec![(json!("warn"), json!("php_overlays")); 2]);
    Ok(())
}

#[tokio::test]
async fn daemon_start_removes_expired_logs_of_retired_runtimes() -> Result<()> {
    let (tempdir, paths) = initialized_home()?;
    let mut database = Database::open(&paths)?;
    // An unreadable configuration keeps the Project on what PV last applied.
    let project_path = tempdir.path().join("app");
    write_fixture(&project_path.join("pv.yml"), "php: [\n")?;
    let project = database
        .link_project(project_input(&project_path, "app.test", Some("8.4")))?
        .project;
    database
        .replace_project_managed_resources(&project.id, &[ResourceTrack::new("mailpit", "1")])?;
    for worker in ["8.3", "8.3+redis", "8.4"] {
        database.record_runtime_observed_snapshot(
            RuntimeSubject::php_worker(worker),
            RuntimeObservedStatus::Stopped,
            None,
        )?;
    }
    database.record_runtime_observed_snapshot(
        RuntimeSubject::resource("redis", "8.2"),
        RuntimeObservedStatus::Stopped,
        None,
    )?;
    let logs = [
        "workers/php-8.3.log",
        "workers/php-8.3-20260101-000000-000.log",
        "workers/.php-8.3.log.rotating",
        "resources/redis/8.2.log",
        "resources/redis/8.2-20260101-000000-000.log",
        // A Project still needs these runtimes.
        "workers/php-8.4.log",
        "workers/php-8.4-20260101-000000-000.log",
        "resources/mailpit/1.log",
        // PV has not proven that this runtime stopped.
        "resources/rustfs/1.log",
        "workers/notes.log",
    ]
    .map(|log| paths.logs().join(log));
    for log in &logs {
        write_fixture(log, "output\n")?;
        expire(log)?;
    }
    write_fixture(&paths.resource_runtime_config("rustfs", "1"), "{}\n")?;
    write_fixture(&paths.worker_log("8.3+redis"), "recent output\n")?;

    restart_daemon(&paths).await?;

    let remaining = (
        file_names(&paths.logs().join("workers"))?,
        file_names(&paths.logs().join("resources/redis"))?,
        file_names(&paths.logs().join("resources/mailpit"))?,
        file_names(&paths.logs().join("resources/rustfs"))?,
        database
            .runtime_observed_states()?
            .into_iter()
            .map(|observation| observation.subject)
            .filter(|subject| *subject != RuntimeSubject::Gateway)
            .collect::<Vec<_>>(),
    );
    assert_debug_snapshot!(remaining);
    Ok(())
}

#[tokio::test]
async fn php_overlays_stay_while_a_project_uses_them() -> Result<()> {
    let (tempdir, paths) = initialized_home()?;
    let apply_xdebug = |name: &str, track: &str| -> Result<()> {
        // An unreadable configuration keeps the Project on what PV last applied.
        let path = tempdir.path().join(name);
        write_fixture(&path.join("pv.yml"), "php: [\n")?;
        let mut database = Database::open(&paths)?;
        let project = database
            .link_project(resource_only_input(&path, None))?
            .project;
        database
            .replace_project_php_runtime(&project.id, &php_runtime_input(track, &["xdebug"]))?;
        Ok(())
    };
    apply_xdebug("app", "8.4")?;
    let release = paths.home().join("php-release");
    // The overlay of an artifact that an update has since pruned.
    let pruned = paths.home().join("pruned-php-release");
    for (track, extension, release) in [
        ("8.4", "xdebug", &release),
        ("8.4", "xdebug", &pruned),
        ("8.5", "redis", &release),
        ("8.5", "xdebug", &release),
    ] {
        write_php_extensions(release, "lib/php/extensions", &["redis", "xdebug"])?;
        let extensions = [extension.to_owned()];
        let modules = resolve_persisted_php_extension_modules(release, &extensions)?;
        let runtime_key = state::php_runtime_key(track, &extensions)?;
        ensure_php_runtime_overlay(&paths, &runtime_key, release, &modules)?;
    }
    fs::delete_dir_all(&pruned)?;

    restart_daemon(&paths).await?;
    let marked = overlays(&paths)?;

    for marker in overlay_directories(&paths)?
        .iter()
        .map(|overlay| overlay.join("unneeded"))
    {
        if fs::path_is_file(&marker)? {
            expire(&marker)?;
        }
    }
    apply_xdebug("returning", "8.5")?;
    restart_daemon(&paths).await?;

    let mut settings = Settings::clone_current();
    settings.add_filter(paths.home().as_str(), "<home>");
    let remaining = overlays(&paths)?;
    settings.bind(|| assert_debug_snapshot!((marked, remaining)));
    assert_eq!(
        file_names(&paths.config().join("php-runtimes"))?,
        ["8.4+xdebug", "8.5+xdebug"]
    );
    Ok(())
}

/// Runs the System reconciliation that every daemon start schedules.
async fn restart_daemon(paths: &PvPaths) -> Result<()> {
    let earlier = Database::open(paths)?.recent_jobs()?;
    with_daemon(paths, async {
        wait_for_jobs(paths, 1, |job| {
            job.scope == "system"
                && job.status != JobStatus::Running
                && !earlier.iter().any(|earlier| earlier.id == job.id)
        })
        .await
        .map(drop)
    })
    .await
}

/// Each overlay's runtime and directives, and whether PV found it unneeded.
fn overlays(paths: &PvPaths) -> Result<Vec<(String, String, bool)>> {
    let mut overlays = overlay_directories(paths)?
        .iter()
        .map(|overlay| {
            let runtime = overlay.parent().and_then(Utf8Path::file_name);
            Ok((
                runtime.context("overlay has no runtime")?.to_owned(),
                fs::read_to_string(&overlay.join("conf.d/50-pv-extensions.ini"))?,
                fs::path_is_file(&overlay.join("unneeded"))?,
            ))
        })
        .collect::<Result<Vec<_>>>()?;
    overlays.sort();
    Ok(overlays)
}

fn overlay_directories(paths: &PvPaths) -> Result<Vec<Utf8PathBuf>> {
    let mut overlays = Vec::new();
    for runtime in fs::read_dir_paths(&paths.config().join("php-runtimes"))? {
        overlays.extend(fs::read_dir_paths(&runtime)?);
    }
    Ok(overlays)
}

fn file_names(directory: &Utf8Path) -> Result<Vec<String>> {
    let mut names = fs::read_dir_paths(directory)?
        .iter()
        .filter_map(|path| path.file_name().map(str::to_owned))
        .collect::<Vec<_>>();
    names.sort();
    Ok(names)
}

fn missing(paths: &[Utf8PathBuf]) -> Result<Vec<&Utf8PathBuf>> {
    let mut missing = Vec::new();
    for path in paths {
        if !fs::path_entry_exists(path)? {
            missing.push(path);
        }
    }
    Ok(missing)
}

/// Backdates `path` itself, even when it is a symlink.
fn expire(path: &Utf8Path) -> Result<()> {
    let modified = (SystemTime::now() - EXPIRED).duration_since(SystemTime::UNIX_EPOCH)?;
    let modified = Timespec::try_from(modified)?;
    utimensat(
        CWD,
        path.as_std_path(),
        &Timestamps {
            last_access: modified,
            last_modification: modified,
        },
        AtFlags::SYMLINK_NOFOLLOW,
    )
    .with_context(|| format!("backdating {path}"))
}
