use std::io::{self, Write};

use anyhow::{Context, Result, bail};
use camino::{Utf8Path, Utf8PathBuf};

fn main() -> Result<()> {
    let args = std::env::args().skip(1).collect::<Vec<_>>();
    let output = match args.as_slice() {
        [command, root, count] if command == "seed" => {
            serde_json::to_value(pv_perf::seed(Utf8Path::new(root), count.parse()?)?)?
        }
        [command, root, count, target] if command == "seed" => {
            let info = pv_perf::seed(Utf8Path::new(root), count.parse()?)?;
            pv_perf::shim_fixture::seed_shim_fixture(
                &pv_perf::paths(&info.root),
                Utf8Path::new(target),
            )?;
            serde_json::to_value(info)?
        }
        [command, root, count, target, pv] if command == "seed" => {
            let info = pv_perf::seed(Utf8Path::new(root), count.parse()?)?;
            let paths = pv_perf::paths(&info.root);
            pv_perf::shim_fixture::seed_shim_fixture(&paths, Utf8Path::new(target))?;
            pv_perf::shim_fixture::install_shell_shims(&paths, Utf8Path::new(pv))?;
            serde_json::to_value(info)?
        }
        [command, root, query, backend] if matches!(command.as_str(), "resolve" | "cycle") => {
            serde_json::to_value(pv_perf::resolve(
                Utf8Path::new(root),
                Utf8Path::new(query),
                backend,
            )?)?
        }
        [command, root, query, track] if command == "write-track" => serde_json::to_value(
            pv_perf::write_track(Utf8Path::new(root), Utf8Path::new(query), track)?,
        )?,
        [command, root, project] if command == "seed-redis" => {
            pv_perf::shim_fixture::seed_redis_overlay(
                &pv_perf::paths(Utf8Path::new(root)),
                Utf8Path::new(project),
            )?;
            pv_perf::refresh_frozen_snapshot(Utf8Path::new(root))?;
            serde_json::json!({"seeded": true})
        }
        [command, root] if command == "overlay" => {
            let root = Utf8Path::new(root);
            pv_perf::shim_fixture::seed_redis_overlay(
                &pv_perf::paths(root),
                &root.join("projects/app-0000"),
            )?;
            pv_perf::refresh_frozen_snapshot(root)?;
            serde_json::json!({"seeded": true})
        }
        [command, root] if command == "reset-overlay" => {
            let root = Utf8Path::new(root);
            pv_perf::shim_fixture::reset_redis_overlay(
                &pv_perf::paths(root),
                &root.join("projects/app-0000"),
            )?;
            serde_json::json!({"reset": true})
        }
        [command, root] if command == "refresh" => {
            pv_perf::refresh_frozen_snapshot(Utf8Path::new(root))?;
            serde_json::json!({"refreshed_frozen_fixture": true})
        }
        [command, root] if command == "inspect" => {
            let paths = pv_perf::paths(Utf8Path::new(root));
            let mut database = pv_perf::open_raw_read_only(&paths)?;
            let inspection = database.inspect()?;
            let compile_options = state::testing::transaction(&mut database, |transaction| {
                let mut statement = transaction.prepare("PRAGMA compile_options")?;
                let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
                rows.collect::<rusqlite::Result<Vec<_>>>()
            })?;
            serde_json::json!({
                "sqlite_version": rusqlite::version(),
                "sqlite_version_number": rusqlite::version_number(),
                "sqlite_compile_options": compile_options,
                "inspection_connection": "raw read-only, metadata only",
                "production_opener": "current-ro-with-fallback",
                "journal_mode": inspection.journal_mode,
                "busy_timeout_ms": inspection.busy_timeout_ms,
                "foreign_keys": inspection.foreign_keys_enabled,
                "migrations": inspection.migrations,
                "tables": inspection.tables,
                "synchronous": state::testing::query_i64(&database, "PRAGMA synchronous")?,
                "page_size": state::testing::query_i64(&database, "PRAGMA page_size")?,
                "cache_size": state::testing::query_i64(&database, "PRAGMA cache_size")?,
                "wal_autocheckpoint": state::testing::query_i64(&database, "PRAGMA wal_autocheckpoint")?,
                "wal_bytes": file_size(&paths.db().with_file_name("pv.db-wal"))?,
                "shm_bytes": file_size(&paths.db().with_file_name("pv.db-shm"))?,
            })
        }
        [command, root] if command == "verify" => {
            let root = Utf8PathBuf::from(root);
            let snapshot = pv_perf::Snapshot::read(&root.join("snapshot.json"))?;
            for project in snapshot.projects.values() {
                for query in [project.path.clone(), project.path.join("nested/deep")] {
                    let expected = pv_perf::resolve(&root, &query, "production")?;
                    for backend in ["rw", "ro", "ancestors", "json"] {
                        let actual = pv_perf::resolve(&root, &query, backend)?;
                        anyhow::ensure!(actual == expected, "{backend} differs at {query}");
                    }
                }
            }
            // Component-boundary negative controls: these must not match app-0000.
            for query in [root.join("projects/app-0000-sibling"), root.join("missing")] {
                for backend in ["production", "rw", "ro", "ancestors", "json"] {
                    anyhow::ensure!(
                        pv_perf::resolve(&root, &query, backend)?.is_none(),
                        "false prefix hit"
                    );
                }
            }
            serde_json::json!({"verified": true, "projects": snapshot.projects.len()})
        }
        _ => bail!(
            "usage: pv-perf seed ROOT COUNT [NATIVE_TARGET [PV_EXECUTABLE]] | resolve ROOT QUERY BACKEND | cycle ROOT QUERY BACKEND | write-track ROOT QUERY TRACK | verify ROOT | inspect ROOT | refresh ROOT | overlay ROOT | reset-overlay ROOT | seed-redis ROOT PROJECT"
        ),
    };
    let mut stdout = io::stdout().lock();
    serde_json::to_writer(&mut stdout, &output).context("write worker JSON")?;
    writeln!(stdout)?;
    Ok(())
}

fn file_size(path: &Utf8Path) -> Result<Option<u64>> {
    state::fs::open_read_file(path)?
        .map(|file| file.metadata().map(|metadata| metadata.len()))
        .transpose()
        .map_err(Into::into)
}
