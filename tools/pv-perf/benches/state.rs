use std::hint::black_box;
use std::io::{self, Write};

use anyhow::Result;
use camino_tempfile::{Utf8TempDir, tempdir};
use pv_perf::{
    FixtureInfo, Snapshot, open_production, open_raw_read_only, resolve_ancestors, resolve_scan,
};
use state::{Database, PvPaths};

fn main() {
    divan::main();
}

/// A benchmark error fails the run instead of becoming a fast successful sample.
fn checked<T>(result: Result<T>) -> T {
    match result {
        Ok(value) => value,
        Err(error) => {
            let _ = writeln!(io::stderr().lock(), "benchmark failed: {error:#}");
            std::process::exit(1);
        }
    }
}

#[expect(
    clippy::disallowed_methods,
    reason = "benchmark-only boundary selects fixture scale from the runner environment"
)]
fn project_counts() -> &'static [usize] {
    if std::env::var_os("PV_PERF_FULL").is_some() {
        &[1, 32, 256]
    } else {
        &[32]
    }
}

struct Fixture {
    _temporary: Utf8TempDir,
    info: FixtureInfo,
    paths: PvPaths,
}

impl Fixture {
    fn new(count: usize) -> Self {
        checked(Self::try_new(count))
    }

    fn try_new(count: usize) -> Result<Self> {
        let temporary = tempdir()?;
        let info = pv_perf::seed(temporary.path(), count)?;
        let paths = pv_perf::paths(&info.root);
        let mut database = open_production(&paths)?;
        let expected = resolve_scan(&database, &info.query)?;
        anyhow::ensure!(expected.is_some(), "fixture must resolve a project");
        anyhow::ensure!(
            resolve_ancestors(&mut database, &info.query)? == expected,
            "ancestor parity"
        );
        anyhow::ensure!(
            Snapshot::read(&info.snapshot)?.resolve(&info.query) == expected,
            "snapshot parity"
        );
        drop(database);
        Ok(Self {
            _temporary: temporary,
            info,
            paths,
        })
    }
}

// One iteration per sample is deliberate. Divan defers returned-value drops and
// generates inputs before timing. Batching would retain multiple connections,
// changing the last-connection/checkpoint semantics of these SQLite benchmarks.
// Setup, correctness checks, and fixture teardown are outside every timed loop.

#[divan::bench(args = project_counts(), sample_size = 1, sample_count = 30, min_time = 0.1, max_time = 2)]
fn production_open_close(bencher: divan::Bencher, count: usize) {
    let fixture = Fixture::new(count);
    bencher.bench_local(|| {
        drop(black_box(checked(open_production(black_box(
            &fixture.paths,
        )))))
    });
}

#[divan::bench(args = project_counts(), sample_size = 1, sample_count = 30, min_time = 0.1, max_time = 2)]
fn production_open_only(bencher: divan::Bencher, count: usize) {
    let fixture = Fixture::new(count);
    // Returned Database is dropped after timing, before the next sample.
    bencher.bench_local(|| checked(open_production(black_box(&fixture.paths))));
}

#[divan::bench(args = project_counts(), sample_size = 1, sample_count = 30, min_time = 0.1, max_time = 2)]
fn rw_clean_close_only(bencher: divan::Bencher, count: usize) {
    let fixture = Fixture::new(count);
    bencher
        .with_inputs(|| checked(Database::open(&fixture.paths).map_err(Into::into)))
        .bench_local_values(drop);
}

#[divan::bench(args = project_counts(), sample_size = 1, sample_count = 30, min_time = 0.1, max_time = 2)]
fn rw_dirty_wal_close_only(bencher: divan::Bencher, count: usize) {
    let fixture = Fixture::new(count);
    let mut use_new_track = false;
    bencher
        .with_inputs(|| {
            let mut database = checked(Database::open(&fixture.paths).map_err(Into::into));
            use_new_track = !use_new_track;
            checked(
                database
                    .record_global_php_default_track(if use_new_track { "8.4" } else { "8.5" })
                    .map_err(Into::into),
            );
            database
        })
        .bench_local_values(drop);
}

#[divan::bench(args = project_counts(), sample_size = 1, sample_count = 30, min_time = 0.1, max_time = 2)]
fn rw_open_close(bencher: divan::Bencher, count: usize) {
    let fixture = Fixture::new(count);
    bencher.bench_local(|| {
        drop(black_box(checked(
            Database::open(black_box(&fixture.paths)).map_err(Into::into),
        )))
    });
}

#[divan::bench(args = project_counts(), sample_size = 1, sample_count = 30, min_time = 0.1, max_time = 2)]
fn raw_ro_open_close(bencher: divan::Bencher, count: usize) {
    let fixture = Fixture::new(count);
    bencher.bench_local(|| {
        drop(black_box(checked(open_raw_read_only(black_box(
            &fixture.paths,
        )))))
    });
}

#[divan::bench(args = project_counts(), sample_size = 1, sample_count = 30, min_time = 0.1, max_time = 2)]
fn checked_ro_open_close(bencher: divan::Bencher, count: usize) {
    let fixture = Fixture::new(count);
    bencher.bench_local(|| {
        drop(black_box(checked(pv_perf::open_checked_read_only(
            black_box(&fixture.paths),
        ))))
    });
}

#[divan::bench(args = project_counts(), sample_size = 1, sample_count = 30, min_time = 0.1, max_time = 2)]
fn production_open_resolve_close(bencher: divan::Bencher, count: usize) {
    let fixture = Fixture::new(count);
    bencher.bench_local(|| {
        let database = checked(open_production(&fixture.paths));
        let result = checked(resolve_scan(&database, black_box(&fixture.info.query)));
        drop(database);
        black_box(result)
    });
}

// A preopened connection shares SQLite's page cache. These cases model repeated
// queries within a process, not separate CLI invocations sharing a connection.

#[divan::bench(args = project_counts(), sample_size = 1, sample_count = 30, min_time = 0.1, max_time = 2)]
fn scan_preopened(bencher: divan::Bencher, count: usize) {
    let fixture = Fixture::new(count);
    let database = checked(open_production(&fixture.paths));
    black_box(checked(resolve_scan(&database, &fixture.info.query)));
    bencher.bench_local(|| checked(resolve_scan(&database, black_box(&fixture.info.query))));
}

#[divan::bench(args = project_counts(), sample_size = 1, sample_count = 30, min_time = 0.1, max_time = 2)]
fn ancestor_transaction_preopened(bencher: divan::Bencher, count: usize) {
    let fixture = Fixture::new(count);
    let mut database = checked(open_production(&fixture.paths));
    black_box(checked(resolve_ancestors(
        &mut database,
        &fixture.info.query,
    )));
    bencher.bench_local(|| {
        checked(resolve_ancestors(
            &mut database,
            black_box(&fixture.info.query),
        ))
    });
}

#[divan::bench(args = project_counts(), sample_size = 1, sample_count = 30, min_time = 0.1, max_time = 2)]
fn map_preloaded_frozen_lower_bound(bencher: divan::Bencher, count: usize) {
    let fixture = Fixture::new(count);
    let snapshot = checked(Snapshot::read(&fixture.info.snapshot));
    bencher.bench_local(|| snapshot.resolve(black_box(&fixture.info.query)));
}

#[divan::bench(args = project_counts(), sample_size = 1, sample_count = 30, min_time = 0.1, max_time = 2)]
fn json_read_parse_frozen(bencher: divan::Bencher, count: usize) {
    let fixture = Fixture::new(count);
    bencher.bench_local(|| {
        let snapshot = checked(Snapshot::read(black_box(&fixture.info.snapshot)));
        snapshot.resolve(black_box(&fixture.info.query))
    });
}
