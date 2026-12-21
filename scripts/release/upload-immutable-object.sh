#!/usr/bin/env bash
set -euo pipefail

local_path=$1
object_key=$2
scratch=$(mktemp -d "$RUNNER_TEMP/pv-immutable-upload.XXXXXX")
trap 'rm -rf "$scratch"' EXIT
error_file="$scratch/put-object.err"

if aws s3api put-object \
  --bucket "$R2_BUCKET" \
  --key "$object_key" \
  --body "$local_path" \
  --endpoint-url "$R2_ENDPOINT" \
  --cache-control 'public, max-age=31536000, immutable' \
  --if-none-match '*' \
  > /dev/null 2>"$error_file"; then
  exit 0
fi

if ! grep -Eiq 'ObjectLockedByBucketPolicy|PreconditionFailed|Precondition Failed|412' "$error_file"; then
  printf '%s\n' "failed to upload immutable object: $object_key" >&2
  cat "$error_file" >&2
  exit 1
fi

existing_file="$scratch/existing-object"
if ! aws s3api get-object \
  --bucket "$R2_BUCKET" \
  --key "$object_key" \
  --endpoint-url "$R2_ENDPOINT" \
  "$existing_file" \
  > /dev/null; then
  printf '%s\n' "failed to read existing immutable object: $object_key" >&2
  exit 1
fi

if cmp -s "$local_path" "$existing_file"; then
  printf '%s\n' "immutable object already exists with matching content: $object_key"
else
  printf '%s\n' "immutable object already exists with different content: $object_key" >&2
  exit 1
fi
