#!/usr/bin/env bash
# Shared by the release jobs. Keep the old staging credentials out of this path.
export R2_BUCKET=pv-main
export R2_PUBLIC_BASE_URL=https://blob.pv.prvious.dev
export R2_ENDPOINT="https://${CLOUDFLARE_ACCOUNT_ID:?}.r2.cloudflarestorage.com"
export AWS_DEFAULT_REGION=auto

# Only the first release of a channel is allowed to have no previous manifest.
read_app_channel() {
  local channel=$1 destination=$2
  if aws s3api get-object --endpoint-url "$R2_ENDPOINT" --bucket "$R2_BUCKET" \
      --key "channels/$channel/app.json" "$destination" >/dev/null 2>"$destination.err"; then
    return
  fi
  if ! grep -q '(NoSuchKey)' "$destination.err"; then
    cat "$destination.err" >&2
    return 1
  fi
}

# Mutable entrypoints should be visible immediately, including after recovery.
publish_entrypoint() {
  local file=$1 key=$2 type=${3:-application/json}
  aws s3api put-object --endpoint-url "$R2_ENDPOINT" --bucket "$R2_BUCKET" \
    --key "$key" --body "$file" --content-type "$type" --cache-control no-store >/dev/null
  curl --fail --silent --show-error --retry 3 "$R2_PUBLIC_BASE_URL/$key" | cmp "$file" -
  echo "- Verified [$key]($R2_PUBLIC_BASE_URL/$key)" >> "$GITHUB_STEP_SUMMARY"
}

publish_candidate() {
  local kind=$1 stage=$2 path key
  local plan="$stage/publication-plan.json"
  jq -r '.immutable_uploads[], .versioned_manifest | [.local_path, .object_key] | @tsv' "$plan" |
    while IFS=$'\t' read -r path key; do
      bash scripts/release/upload-immutable-object.sh "$stage/$path" "$key"
    done
  path=$(jq -er '.versioned_manifest.local_path' "$plan")
  publish_entrypoint "$stage/$path" "channels/beta/$kind.json"
  echo "- Saved $kind candidate $GITHUB_RUN_ID · SHA-256 $(shasum -a 256 "$stage/$path" | cut -d' ' -f1)" >> "$GITHUB_STEP_SUMMARY"
}
