#!/usr/bin/env bash
set -euo pipefail
# shellcheck source=/dev/null
source scripts/release/storage.sh

if [[ ! $CANDIDATE =~ ^[0-9a-f]{64}$ ]]; then
  echo 'Use the SHA-256 from the successful Test published beta run' >&2
  exit 1
fi
saved="$RUNNER_TEMP/candidate.json"
stable="$RUNNER_TEMP/stable.json"
aws s3api get-object --bucket "$R2_BUCKET" --endpoint-url "$R2_ENDPOINT" \
  --key "candidates/$KIND/$CANDIDATE.json" "$saved" >/dev/null
printf '%s  %s\n' "$CANDIDATE" "$saved" | shasum -a 256 -c -

# Check the two files a fresh stable install will actually use, including on rollback.
if [ "$KIND" = app ]; then
  catalog="$RUNNER_TEMP/resources.json"
  read_channel stable resources "$catalog"
  if [ ! -f "$catalog" ]; then
    echo 'Promote stable resources before the app' >&2
    exit 1
  fi
  set -- --stable-resources "$catalog"
else
  app="$RUNNER_TEMP/app.json"
  read_channel stable app "$app"
  # Bootstrap resources before the first app promotion, using the tested beta app.
  if [ ! -f "$app" ]; then read_channel beta app "$app"; fi
  set -- --app-version "$(jq -er '.version' "$app")"
fi
target/debug/pv-release promote-candidate --kind "$KIND" --manifest "$saved" "$@" \
  --targets "$(jq -r 'map(.platform) | join(",")' release/targets.json)" --output "$stable"

if [ "$KIND" = app ]; then
  # Keep today's beta available even if we are promoting an earlier candidate.
  read_channel beta app "$RUNNER_TEMP/beta.json"
  target/debug/pv-release generate-channel-installer --stable "$stable" \
    --beta "$RUNNER_TEMP/beta.json" --output "$RUNNER_TEMP/install"
fi
publish_entrypoint "$stable" "channels/stable/$KIND.json"
if [ "$KIND" = app ]; then
  publish_entrypoint "$RUNNER_TEMP/install" install 'text/plain; charset=utf-8'
fi
echo "- Promoted $KIND candidate $CANDIDATE" >> "$GITHUB_STEP_SUMMARY"
