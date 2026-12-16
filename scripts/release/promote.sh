#!/usr/bin/env bash
set -euo pipefail
# shellcheck source=/dev/null
source scripts/release/storage.sh

if [[ ! $CANDIDATE =~ ^[0-9]+$ ]]; then
  echo 'Use the numeric run ID from the beta publication summary' >&2
  exit 1
fi
saved="$RUNNER_TEMP/candidate.json"
stable="$RUNNER_TEMP/stable.json"
aws s3api get-object --bucket "$R2_BUCKET" --endpoint-url "$R2_ENDPOINT" \
  --key "candidates/$KIND/$CANDIDATE.json" "$saved" >/dev/null
target/debug/pv-release promote-candidate --kind "$KIND" --manifest "$saved" \
  --targets "$(jq -r 'map(.platform) | join(",")' release/targets.json)" --output "$stable"

if [ "$KIND" = app ]; then
  # Keep today's beta available even if we are promoting an earlier candidate.
  read_app_channel beta "$RUNNER_TEMP/beta.json"
  target/debug/pv-release generate-channel-installer --stable "$stable" \
    --beta "$RUNNER_TEMP/beta.json" --output "$RUNNER_TEMP/install"
fi
publish_entrypoint "$stable" "channels/stable/$KIND.json"
if [ "$KIND" = app ]; then
  publish_entrypoint "$RUNNER_TEMP/install" install 'text/plain; charset=utf-8'
fi
echo "- Promoted $KIND candidate $CANDIDATE · SHA-256 $(shasum -a 256 "$saved" | cut -d' ' -f1)" >> "$GITHUB_STEP_SUMMARY"
