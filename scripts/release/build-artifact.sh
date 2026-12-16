#!/bin/sh
set -eu

ROOT=$(CDPATH='' cd -- "$(dirname -- "$0")/../.." && pwd)
cd "$ROOT"

: "${PV_RECIPE_RESOURCE:?}" "${PV_RECIPE_TRACK:?}" "${PV_RECIPE_PLATFORM:?}"
: "${PV_ARTIFACT_OUT_DIR:?}" "${PV_ARTIFACT_RECORD_DIR:?}"
case "$PV_RECIPE_RESOURCE" in
  php | composer | redis | mysql | postgres | mailpit | rustfs | caddy) ;;
  *) printf 'unsupported resource: %s\n' "$PV_RECIPE_RESOURCE" >&2; exit 1 ;;
esac
case "$PV_RECIPE_PLATFORM:$(uname -s):$(uname -m)" in
  linux-amd64:Linux:x86_64 | linux-arm64:Linux:aarch64 | darwin-amd64:Darwin:x86_64 | darwin-arm64:Darwin:arm64) ;;
  any:*) PV_COMPOSER_SMOKE_PHP=$(command -v php); export PV_COMPOSER_SMOKE_PHP ;;
  *) printf 'recipe requires a native runner for %s\n' "$PV_RECIPE_PLATFORM" >&2; exit 1 ;;
esac

mkdir -p "$HOME" "$PV_ARTIFACT_OUT_DIR" "$PV_ARTIFACT_RECORD_DIR"
"release/artifacts/recipes/$PV_RECIPE_RESOURCE/build.sh"

defaults="$PV_ARTIFACT_OUT_DIR/defaults.toml"
resources="$PV_RECIPE_RESOURCE"
if [ "$PV_RECIPE_RESOURCE" = php ]; then resources='php frankenphp'; fi
for resource in $resources; do
  printf '[[resource]]\nname = "%s"\ndefault_track = "%s"\n\n' "$resource" "$PV_RECIPE_TRACK"
done >"$defaults"
cargo run --locked -p pv-release -- generate-manifest \
  --records "$PV_ARTIFACT_RECORD_DIR" --revocations release/artifacts/revocations \
  --defaults "$defaults" --output "$PV_ARTIFACT_OUT_DIR/manifest.json" \
  --base-url https://artifacts.example.test

if [ -d "$PV_ARTIFACT_OUT_DIR/work" ]; then chmod -R u+w "$PV_ARTIFACT_OUT_DIR/work"; fi
rm -rf "$PV_ARTIFACT_OUT_DIR/sources" "$PV_ARTIFACT_OUT_DIR/work"
