#!/usr/bin/env bash
# Requires pv, jq, and sqlite3 (for SQL catalogs on running tracks).
set +x
set -euo pipefail
umask 077

if [[ $# != 2 || -z $2 || ( $1 != snapshot && $1 != compare ) ]]; then
  printf 'Usage: %s snapshot <dir> | compare <dir>\n' "$0" >&2
  exit 2
fi

mode=$1
directory=$2
[[ $directory = /* ]] || directory=./$directory
baseline=$directory/snapshot.json
if [[ $mode == compare && ! -f $baseline ]]; then
  printf 'Missing baseline %s. Run snapshot before reinstalling.\n' "$baseline" >&2
  exit 2
fi

# Status returns 1 for a valid report with failures, even when its daemon is healthy.
status_exit=0
status_report=$(pv status --json) || status_exit=$?
if ! jq -e '.daemon.socket == "healthy"' <<< "$status_report" > /dev/null; then
  printf "PV's daemon is not running or its socket is unhealthy. Start it with 'pv daemon:restart'.\n" >&2
  exit 2
fi
if [[ $status_exit != 0 ]]; then
  jq -e '.overall == "failed"' <<< "$status_report" > /dev/null
fi
if [[ $mode == compare ]] && ! jq -e '.status.daemon.socket == "healthy"' "$baseline" > /dev/null; then
  printf 'The baseline lacks a healthy daemon report. Run snapshot with PV running before reinstalling.\n' >&2
  exit 2
fi

if [[ $mode == snapshot ]]; then
  if [[ -d $baseline ]]; then
    printf 'Expected a snapshot file at %s.\n' "$baseline" >&2
    exit 2
  fi
  mkdir -p -- "$directory"
  scratch=$(mktemp -d "$directory/.pv-reinstall.XXXXXX")
else
  scratch=$(mktemp -d "${TMPDIR:-/tmp}/pv-reinstall.XXXXXX")
fi
trap 'rm -rf -- "$scratch"' EXIT

printf '%s\n' "$status_report" > "$scratch/status.json"
pv list --json > "$scratch/projects.json"
pv mysql:list --json > "$scratch/mysql.json"
pv postgres:list --json > "$scratch/postgres.json"

sql_contexts='[]'
if jq -es 'any(.[].tracks[]; .status == "running")' \
    "$scratch/mysql.json" "$scratch/postgres.json" > /dev/null; then
  # PV list output omits credentials. Read only the connection fields the SQL clients need.
  sql_contexts=$(sqlite3 -readonly -batch -bail "$HOME/.pv/pv.db" "
    SELECT json_group_array(json_object(
      'resource', resource_name, 'track', track,
      'username', json_extract(env_json, '$.username'),
      'password', json_extract(env_json, '$.password')
    ))
    FROM managed_resource_tracks WHERE resource_name IN ('mysql', 'postgres');")
fi

list_databases() {
  local engine=$1 item track port artifact credentials username password databases
  jq -c '.tracks[] | select(.status == "running")' "$scratch/$engine.json" |
    while IFS= read -r item; do
      track=$(jq -er '.track' <<< "$item")
      port=$(jq -er --arg engine "$engine" '.ports[$engine]' <<< "$item")
      artifact=$(jq -er '.path' <<< "$item")
      credentials=$(jq -ec --arg engine "$engine" --arg track "$track" \
        '.[] | select(.resource == $engine and .track == $track)' <<< "$sql_contexts")
      username=$(jq -er '.username' <<< "$credentials")
      password=$(jq -er '.password' <<< "$credentials")
      case $engine in
        mysql)
          databases=$(MYSQL_PWD=$password "$artifact/bin/mysql" --no-defaults --batch \
            --skip-column-names --raw --connect-timeout=5 --protocol=TCP \
            -h 127.0.0.1 -P "$port" -u "$username" -e \
            'SELECT COALESCE(JSON_ARRAYAGG(SCHEMA_NAME), JSON_ARRAY()) FROM information_schema.SCHEMATA')
          ;;
        postgres)
          databases=$(PGPASSWORD=$password PGCONNECT_TIMEOUT=5 "$artifact/bin/psql" \
            -XAtw -h 127.0.0.1 -p "$port" -U "$username" -d postgres -v ON_ERROR_STOP=1 -c \
            "SELECT COALESCE(json_agg(datname), '[]'::json) FROM pg_database")
          ;;
      esac
      jq -n --arg track "$track" --argjson databases "$databases" \
        '{track: $track, databases: ($databases | sort)}'
    done | jq -s 'sort_by(.track)'
}

list_databases mysql > "$scratch/mysql-catalogs.json"
list_databases postgres > "$scratch/postgres-catalogs.json"

count_running='def count_running: [.runtimes[], .managed_resources[] | select(.status == "running")] | length;'
jq -nS \
  --slurpfile projects "$scratch/projects.json" \
  --slurpfile status "$scratch/status.json" \
  --slurpfile mysql "$scratch/mysql.json" \
  --slurpfile mysql_catalogs "$scratch/mysql-catalogs.json" \
  --slurpfile postgres "$scratch/postgres.json" \
  --slurpfile postgres_catalogs "$scratch/postgres-catalogs.json" \
  "$count_running"'{
    projects: $projects[0].projects,
    status: $status[0],
    running_services: ($status[0] | count_running),
    mysql: {tracks: $mysql[0].tracks, catalogs: $mysql_catalogs[0]},
    postgres: {tracks: $postgres[0].tracks, catalogs: $postgres_catalogs[0]}
  }' > "$scratch/snapshot.json"

report_unchecked_databases() {
  jq -r --arg label "$1" '
    (.mysql.tracks[], .postgres.tracks[])
    | select(.status != "running")
    | "\($label)\(.resource) \(.track): not checked (\(if .status == "not-running" then "stopped" else .status end))"
  ' "$2"
}

if [[ $mode == snapshot ]]; then
  mv -f -- "$scratch/snapshot.json" "$baseline"
  printf 'Saved snapshot to %s\n' "$baseline"
  report_unchecked_databases '' "$baseline"
else
  normalize="$count_running"'
    def database_summary: {tracks: (.tracks | map({resource, track, status}) | sort_by(.resource, .track)), catalogs};
    {
      projects: (.projects | map({slug, hostname, mode, php, status, env, resources: (.resources | sort_by(.resource, .track))}) | sort_by(.slug)),
      status: (.status | {
        overall,
        daemon: (.daemon | {state, registration, socket}),
        integrations: (.integrations | {dns, ca}),
        managed_resources: (.managed_resources | map({name, track, desired, status}) | sort_by(.name, .track)),
        runtimes: (.runtimes | map({subject, status}) | sort_by(.subject)),
        projects: (.projects | map({slug, hostname, mode, env_status}) | sort_by(.slug))
      }),
      running_services: (.status | count_running),
      mysql: (.mysql | database_summary),
      postgres: (.postgres | database_summary)
    }'
  jq -S "$normalize" "$baseline" > "$scratch/before.json"
  jq -S "$normalize" "$scratch/snapshot.json" > "$scratch/after.json"
  report_unchecked_databases 'Before: ' "$baseline"
  report_unchecked_databases 'After: ' "$scratch/snapshot.json"
  diff -u -L before -L after "$scratch/before.json" "$scratch/after.json"
  printf 'PV snapshots match.\n'
fi
