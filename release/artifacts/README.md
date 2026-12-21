# PV Managed Resource Artifact Releases

See [RELEASING.md](../../RELEASING.md) for beta builds, withdrawals and stable promotion.

The release jobs build and validate archives, then combine their records with the published catalog and the withdrawal list.

## Directories

- `records/` stores immutable artifact release records.
- `withdrawn.toml` lists withdrawn builds and the reasons PV shows.
- `manifests/` stores generated local manifests.

## Local Commands

Generate a local manifest:

```shell
cargo run -p pv-release -- generate-manifest \
  --records release/artifacts/records \
  --output release/artifacts/manifests/manifest.json \
  --base-url https://artifacts.example.test
```

Validate a local archive against a release record:

```shell
cargo run -p pv-release -- validate-archive \
  --archive path/to/artifact.tar.gz \
  --record release/artifacts/records/path/to/record.json
```

## Recipes

Recipe TOML files use a shared `[recipe]` plus `[[tracks]]` schema. Resource-specific sections are only used when the resource family needs extra build metadata.

`recipes/php/tracks.toml` is the data source for paired PHP and FrankenPHP artifact builds. Each selected PHP track/platform is built once with StaticPHP v3, producing both the standalone `php` binary and the matched `frankenphp` binary from the same buildroot. The recipe pins PHP tracks `8.3`, `8.4`, and `8.5`; source URLs; checksums; the default loaded extension set; the optional bundled extension catalog; the expected runtime extension set; the macOS deployment target; and the FrankenPHP source version used by the pair. Generated release records and manifests include optional PHP extension metadata so PV can load bundled modules through runtime ini overlays.

`recipes/composer/composer.toml` is the data source for Composer track `2`. Composer is packaged as a `platform: "any"` artifact.

The native Managed Resource recipes cover the PV-managed Caddy track `2` plus MySQL tracks `8.0`, `8.4`, and `9.7`; Postgres tracks `17` and `18`; Redis track `8.8`; Mailpit track `1`; and RustFS track `1`.

[Default tracks](default-tracks.toml) select what a new installation gets.
Publish the new track first. Once the binaries exist, change the default and
refresh the catalog. Change PHP and FrankenPHP together.

## Local Validation

Run the cheap recipe checks from the repository root:

```shell
shellcheck release/artifacts/recipes/common.sh release/artifacts/recipes/*/*.sh
```

```shell
rm -rf /tmp/pv-recipe-fixtures
cargo run -p pv-release -- generate-recipe-fixtures \
  --php release/artifacts/recipes/php/tracks.toml \
  --composer release/artifacts/recipes/composer/composer.toml \
  --redis release/artifacts/recipes/redis/recipe.toml \
  --mysql release/artifacts/recipes/mysql/recipe.toml \
  --postgres release/artifacts/recipes/postgres/recipe.toml \
  --mailpit release/artifacts/recipes/mailpit/recipe.toml \
  --caddy release/artifacts/recipes/caddy/recipe.toml \
  --rustfs release/artifacts/recipes/rustfs/recipe.toml \
  --archives /tmp/pv-recipe-fixtures/archives \
  --records /tmp/pv-recipe-fixtures/records \
  --pv-commit "$(git rev-parse HEAD)" \
  --build-run-id local
cargo run -p pv-release -- generate-manifest \
  --records /tmp/pv-recipe-fixtures/records \
  --defaults release/artifacts/default-tracks.toml \
  --output /tmp/pv-recipe-fixtures/manifest.json \
  --base-url https://artifacts.example.test
```

These local checks validate recipe shell syntax, recipe metadata, generated fixture records, and manifest generation. They do not build real managed-resource artifacts. Real native artifacts, including Caddy, are built only by the manual `Artifact Recipes` GitHub Actions workflow on native macOS and Linux runners.

In **Artifact Recipes**, `resource=php` builds both `php` and `frankenphp` for each selected track and platform. A full build reads tracks from the recipes with Python 3.11+ and uses the platforms and runners in [targets.json](../targets.json) for every native recipe. It builds portable Composer once. Every platform runs the recipe checks before publication. **Test published beta** exercises the public downloads across all supported systems. Choose `all-linux` to skip native Mac builds or a specific resource, track and platform for a targeted build.

## Publishing resources

Run **Artifact Recipes** from `main`. The default `build` only produces GitHub artifacts. Choose `publish` to build the selection, run its checks, and publish to beta in the same run. Use a full first build. For later releases choose only the new builds and bump the recipe revision if the same upstream version needs rebuilding. An existing archive or record must match byte for byte.

The publisher merges the new records with `pv-main/records/`, reading the defaults and `withdrawn.toml` from current `main`. It uploads the archives, records and `candidates/resources/<sha256>.json` before updating `channels/beta/resources.json`. The digest identifies the exact beta manifest. A retry with changed defaults or withdrawals saves a new candidate. Retry a failed publish job with the same build outputs.

To withdraw or restore a build, edit `withdrawn.toml` and run `refresh` on `main` after merging. This recomputes the catalog without any builds. A withdrawn build remains identifiable, even when it was the last build on a track. Stable promotion requires a usable default on every supported target.
