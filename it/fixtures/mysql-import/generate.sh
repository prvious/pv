#!/bin/sh
set -eu

fixture_dir=$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd)

dump() {
  docker exec "$container" mysqldump -uroot -pfixture-only \
    --default-character-set=utf8mb4 --hex-blob --routines --events --triggers \
    --set-gtid-purged=OFF --column-statistics=0 --skip-dump-date "$@"
}

work=$(mktemp -d)
container=
trap '
  if [ -n "$container" ]; then
    docker rm -f "$container" >/dev/null 2>&1 || true
  fi
  rm -rf "$work"
' EXIT
trap 'exit 1' INT TERM

for version in 8.4.9 8.0.46 9.7.0; do
  output_dir="$work/$version"
  mkdir -p "$output_dir"
  container=$(docker run --rm -d -e MYSQL_ROOT_PASSWORD=fixture-only "mysql:$version")

  attempt=0
  until docker exec "$container" mysql -uroot -pfixture-only -N -e 'SELECT 1' >/dev/null 2>&1; do
    attempt=$((attempt + 1))
    if [ "$attempt" -ge 60 ]; then
      docker logs "$container" >&2
      exit 1
    fi
    sleep 1
  done

  docker exec -i "$container" mysql -uroot -pfixture-only \
    --default-character-set=utf8mb4 --batch < "$fixture_dir/source.sql"
  dump admin > "$output_dir/plain.sql"
  dump --databases admin analytics 'Mixed-Name' > "$output_dir/databases.sql"

  docker rm -f "$container" >/dev/null
  container=

  # Keep a separate fixture only if an exporter starts writing different SQL.
  for file in plain.sql databases.sql; do
    sed -E '1s/(Distrib )[0-9.]+,/\1VERSION,/;5s/^(-- Server version[[:space:]]+)[0-9.]+$/\1VERSION/' \
      "$output_dir/$file" > "$output_dir/$file.normalized"
    diff -u "$work/8.4.9/$file.normalized" "$output_dir/$file.normalized"
  done
done

cp "$work/8.4.9/plain.sql" "$work/8.4.9/databases.sql" "$fixture_dir/"
