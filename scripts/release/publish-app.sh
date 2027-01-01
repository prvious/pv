#!/usr/bin/env bash
set -euo pipefail
# shellcheck source=/dev/null
source scripts/release/storage.sh

version=${GITHUB_REF_NAME#v}
minimum=$(jq -er '.minimum_pv_version' release/app.json)
# 0.2.6 is the release that moves runtimes onto monitors.
if [ "$(printf '%s\n' 0.2.6 "$minimum" | sort -V | head -n 1)" != 0.2.6 ]; then
  echo 'minimum_pv_version must be at least 0.2.6' >&2
  exit 1
fi
helper_changed_in=$(jq -er '.helper_changed_in' release/app.json)

beta="$RUNNER_TEMP/beta.json"
stable="$RUNNER_TEMP/stable.json"
root="$RUNNER_TEMP/release"
stage="$RUNNER_TEMP/stage"
read_channel beta app "$beta"
read_channel stable app "$stable"
set --
if [ -f "$beta" ]; then set -- --current-app-manifest "$beta"; fi
mkdir -p "$root/pv/$version"
targets=$(jq -r 'map(.platform) | join(",")' release/targets.json)
while read -r platform; do
  binary="pv/$version/pv-$platform"
  helper="pv/$version/pv-helper-$platform"
  record="$root/records/$platform.json"
  cp "$RUNNER_TEMP/builds/$platform/pv" "$root/$binary"
  target/debug/pv-release write-app-release-record \
    --record "$record" --binary "$root/$binary" --helper-binary "$RUNNER_TEMP/builds/$platform/pv-helper" \
    --version "$version" --minimum-pv-version "$minimum" --published-at "$PUBLISHED_AT" \
    --platform "$platform" --object-key "$binary" --helper-object-key "$helper" \
    --helper-changed-in "$helper_changed_in" "$@" \
    --source-url "https://github.com/$GITHUB_REPOSITORY/archive/$GITHUB_SHA.tar.gz" \
    --source-sha256 "$SOURCE_SHA256" --recipe .github/workflows/app-release.yml \
    --pv-commit "$GITHUB_SHA" --build-run-id "$GITHUB_RUN_ID"
  # Fetch the exact helper selected by the record, including on a retry.
  previous=
  if [ -f "$beta" ]; then
    previous=$(jq -r --slurpfile record "$record" '
      $record[0] as $next | .assets[]
      | select(.platform == $next.platform and .helper.version == $next.helper.version)
      | .helper.url
    ' "$beta")
  fi
  if [ -n "$previous" ]; then
    curl --proto '=https' --fail --silent --show-error --retry 3 --output "$root/$helper" "$previous"
  else
    cp "$RUNNER_TEMP/builds/$platform/pv-helper" "$root/$helper"
  fi
done < <(jq -r '.[].platform' release/targets.json)

drops=$(jq -r '.drop_platforms | join(",")' release/app.json)
if [ -n "$drops" ]; then set -- "$@" --drop-platform "$drops"; fi
target/debug/pv-release stage-app-publication \
  --source-binaries "$root" --candidate-records "$root/records" --stage "$stage" \
  --run-id "$GITHUB_RUN_ID" --base-url "$R2_PUBLIC_BASE_URL" --targets "$targets" "$@"
set --
if [ -f "$stable" ]; then set -- --stable "$stable"; fi
target/debug/pv-release generate-channel-installer \
  --beta "$stage/$(jq -er '.versioned_manifest' "$stage/publication-plan.json")" "$@" --output "$stage/install"
publish_candidate app "$stage"
publish_entrypoint "$stage/install" install 'text/plain; charset=utf-8'
