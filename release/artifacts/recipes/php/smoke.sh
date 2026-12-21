#!/bin/sh
set -eu

artifact_root=$1
expected_extensions=${PV_EXPECTED_EXTENSIONS:-}
upstream_version=${PV_UPSTREAM_VERSION:-}

need() {
  command -v "$1" >/dev/null 2>&1 || {
    printf '%s\n' "missing required command: $1" >&2
    exit 42
  }
}

check_extensions() {
  required_extensions=$1
  shift

  expected_extensions_sorted=$(printf '%s' "$required_extensions" | tr ',' '\n' | awk '
    {
      sub(/^[[:space:]]+/, "")
      sub(/[[:space:]]+$/, "")
      if ($0 != "") {
        print tolower($0)
      }
    }
  ' | sort -u | tr '\n' ',')
  actual_extensions=$("$@" | awk '
    BEGIN {
      ignored_runtime_modules = "^(core|date|random|reflection|spl|standard|mysqlnd)$"
    }
    {
      sub(/^[[:space:]]+/, "")
      sub(/[[:space:]]+$/, "")
      extension = tolower($0)
      if (extension == "zend opcache") {
        extension = "opcache"
      }
      if (extension == "" || extension ~ /^\[[^]]+\]$/) {
        next
      }
      if (extension ~ ignored_runtime_modules) {
        next
      }
      print extension
    }
  ' | sort -u | tr '\n' ',')
  old_ifs=$IFS
  IFS=,
  for extension in $expected_extensions_sorted; do
    [ -n "$extension" ] || continue
    case ",$actual_extensions" in
      *,"$extension",*) ;;
      *)
        printf '%s\n' "missing PHP extension: $extension" >&2
        exit 43
        ;;
    esac
  done
  IFS=$old_ifs
}

check_mbregex() {
  "$@" -r 'exit(function_exists("mb_split") ? 0 : 1);' || {
    printf '%s\n' "missing mbstring regex function: mb_split" >&2
    exit 47
  }
}

check_default_capabilities() {
  # shellcheck disable=SC2016
  "$@" -r '
$gd = gd_info();
$gdCodecs = ["FreeType Support", "JPEG Support", "AVIF Support", "WebP Support"];
$valid = class_exists("SQLite3") && function_exists("ftp_connect")
  && function_exists("imagecreatetruecolor");
foreach ($gdCodecs as $codec) {
  $valid = $valid && !empty($gd[$codec]);
}
exit($valid ? 0 : 1);
' || {
    printf '%s\n' "missing required PHP runtime capability: SQLite3, FTP, or GD codecs" >&2
    exit 48
  }
}

check_optional_extensions() {
  optional_extensions=
  metadata="$artifact_root/share/pv/php-extensions.json"
  [ -f "$metadata" ] || return 0
  need python3
  scan_dir="$smoke_dir/conf.d"
  mkdir "$scan_dir"
  optional_extensions=$(python3 - "$metadata" "$artifact_root" "$scan_dir" <<'PY'
import json
import pathlib
import sys

metadata = pathlib.Path(sys.argv[1])
artifact_root = pathlib.Path(sys.argv[2])
scan_dir = pathlib.Path(sys.argv[3])
extension_names = []
for index, module in enumerate(json.loads(metadata.read_text())):
    extension_names.append(module["name"])
    directive = module["load_kind"]
    path = artifact_root / module["path"]
    prefix = 10 + index * 10
    (scan_dir / f"{prefix}-{module['name']}.ini").write_text(f"{directive}={path}\n")
print(",".join(extension_names))
PY
)
  export PHP_INI_SCAN_DIR="$scan_dir"
  check_extensions "$optional_extensions" "$@" -r "foreach (get_loaded_extensions() as \$extension) { echo \$extension, PHP_EOL; }"
  case ",$optional_extensions," in
    *,rar,*)
      "$@" -r 'exit(class_exists("RarArchive") ? 0 : 1);' || {
        printf '%s\n' "missing optional PHP runtime capability: RarArchive" >&2
        exit 49
      }
      ;;
  esac
}

check_profile() {
  directory=$1
  cli=$2
  shift 2
  # A response can arrive before RSHUTDOWN publishes the metadata.
  # shellcheck disable=SC2016
  PV_SMOKE_REPORTS="$directory" PV_SMOKE_CLI="$cli" "$@" -r '
$directory = getenv("PV_SMOKE_REPORTS");
$cli = (int) getenv("PV_SMOKE_CLI");
for ($i = 0; $i < 100; $i++) {
    $reports = glob($directory . "/*.json");
    if ($reports) break;
    usleep(20000);
}
if (count($reports) !== 1) exit(1);
$metadata = json_decode(file_get_contents($reports[0]), true, 512, JSON_THROW_ON_ERROR);
$key = basename($reports[0], ".json");
$trace = gzdecode(file_get_contents($directory . "/" . $key . ".txt.gz"));
[$rows, $functions] = explode("[functions]\n", $trace);
$events = explode("\n", trim($rows));
if (array_shift($events) !== "[events]" || count($events) !== 2 * $metadata["recorded_call_count"]) exit(1);
$wall = $cpu = $idle = $allocated = $freed = 0;
foreach ($events as $event) {
    $parts = explode(" ", $event);
    if (count($parts) !== 8 || $parts[2] < $wall || $parts[3] < $cpu || $parts[4] < $idle) exit(1);
    [, , $wall, $cpu, $idle, $memory, $allocated, $freed] = $parts;
    if ($wall != $cpu + $idle || $memory != $allocated - $freed) exit(1);
}
exit($metadata["key"] === $key && $metadata["cli"] === $cli &&
    $metadata["enabled_metrics"] === ["wt", "ct", "it", "zm", "zmab", "zmfb"] &&
    $allocated >= 53248 && $freed >= 53248 &&
    ($cli || ($key === "spx-full-1" && $metadata["http_method"] === "GET" &&
        $metadata["http_host"] === getenv("PV_SMOKE_ADDRESS") &&
        $metadata["http_request_uri"] === "/?SPX_ENABLED=0&SPX_UI_URI=/data/reports")) &&
    str_contains($functions, "pv_profile_smoke") && str_contains($functions, "usleep") ? 0 : 1);
' || {
    printf '%s\n' "missing or incomplete SPX report" >&2
    exit 50
  }
}

available_port() {
  python3 - <<'PY'
import socket

with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as sock:
    sock.bind(("127.0.0.1", 0))
    print(sock.getsockname()[1])
PY
}

[ -n "$expected_extensions" ] || {
  printf '%s\n' "PV_EXPECTED_EXTENSIONS is required for PHP smoke" >&2
  exit 42
}
[ -n "$upstream_version" ] || {
  printf '%s\n' "PV_UPSTREAM_VERSION is required for PHP smoke" >&2
  exit 42
}

need awk
need curl
need grep
need mktemp
need sort
need tr

expected_version=${upstream_version%%-frankenphp*}
smoke_dir=$(mktemp -d)
trap 'rm -rf "$smoke_dir"' 0
spx="$artifact_root/lib/php/extensions/spx.so"
reports_dir="$smoke_dir/reports"
mkdir "$reports_dir"

check_static_file() {
  code=$(curl --silent --show-error --max-time 5 --write-out '%{http_code}' \
    --output "$smoke_dir/static-body" "http://$PV_SMOKE_ADDRESS/$1")
  if [ "$code" != "$2" ] || [ "$(cat "$smoke_dir/static-body")" != "$3" ]; then
    printf '%s\n' "unexpected response for /$1 (HTTP $code, expected $2)" >&2
    exit 50
  fi
}

check_worker() (
  worker_reports="$reports_dir/$1"
  site_dir="$smoke_dir/site-$1"
  capture_id=0123456789abcdef0123456789abcdef
  mkdir -p "$site_dir" "$worker_reports/$capture_id" "$smoke_dir/conf.d"
  export PHP_INI_SCAN_DIR="$smoke_dir/conf.d"
  cat >"$PHP_INI_SCAN_DIR/99-spx.ini" <<EOF
extension="$spx"
spx.data_dir="$worker_reports"
spx.http_enabled=1
spx.http_key=smoke
spx.http_ip_whitelist=127.0.0.1
variables_order=$1
auto_globals_jit=On
register_argc_argv=Off
EOF
  cat >"$site_dir/index.php" <<'PHP'
<?php
header("Content-Type: text/plain");
// Check lazy globals before compiling a file that references $_SERVER.
echo "server-loaded=", (int) array_key_exists("_SERVER", $GLOBALS), PHP_EOL;
require __DIR__ . "/smoke.php";
PHP
  cat >"$site_dir/smoke.php" <<'PHP'
<?php
if ((ini_get("variables_order") === "GPC") !== empty($_SERVER)) exit(1);
function pv_profile_smoke() { usleep(1); str_repeat("x", 53248); echo "pv-frankenphp-ok\n"; }
pv_profile_smoke();
echo implode(PHP_EOL, get_loaded_extensions()), PHP_EOL;
echo "PHP_CONFIG_FILE_PATH=", PHP_CONFIG_FILE_PATH, PHP_EOL;
echo "PHP_CONFIG_FILE_SCAN_DIR=", PHP_CONFIG_FILE_SCAN_DIR, PHP_EOL;
echo "php_ini_loaded_file=", php_ini_loaded_file(), PHP_EOL;
PHP
  port=$(available_port)
  cat >"$smoke_dir/Caddyfile" <<EOF
{
  admin "unix/$smoke_dir/admin.sock|0600"
  auto_https off
  persist_config off
  frankenphp
}
http://{\$PV_SMOKE_ADDRESS} {
  bind 127.0.0.1
  root * "$site_dir"
  @capture pv_profile smoke
  route {
    php_server @capture {
      env PV_SPX_ID {pv.profile.id}
      env PV_SPX_INDEX {pv.profile.index}
      env PV_SPX_METRICS {pv.profile.metrics}
      env PV_SPX_BUILTINS {pv.profile.builtins}
      file_server {
        fs pv_public
      }
    }
    php_server {
      file_server {
        fs pv_public
      }
    }
  }
}
EOF
  export PV_SMOKE_ADDRESS="127.0.0.1:$port"
  PV_SPX_DIRECTORY="$worker_reports" XDG_CONFIG_HOME="$smoke_dir/config" XDG_DATA_HOME="$smoke_dir/data" \
    "$frankenphp_binary" run --config "$smoke_dir/Caddyfile" &
  pid=$!
  trap 'kill "$pid" 2>/dev/null || true; wait "$pid" 2>/dev/null || true' 0
  for _ in 1 2 3 4 5 6 7 8 9 10; do
    # Browser inputs must neither arm SPX nor divert the request to its web UI.
    response=$(curl --fail --silent --max-time 5 \
      -H 'SPX-Enabled: 1' -H 'SPX-Key: smoke' -H 'SPX-UI-URI: /data/reports' \
      -H "PV-SPX-ID: $capture_id" -H 'PV-SPX-Index: 1' \
      --cookie 'SPX_ENABLED=1; SPX_KEY=smoke; SPX_UI_URI=/data/reports' \
      "http://127.0.0.1:$port/?SPX_ENABLED=1&SPX_KEY=smoke&SPX_UI_URI=/data/reports" || true)
    if printf '%s' "$response" | grep -F pv-frankenphp-ok >/dev/null; then
      if [ -n "$(find "$worker_reports" -type f -print -quit)" ]; then
        printf '%s\n' "browser input started an unarmed SPX capture" >&2
        exit 50
      fi
      if printf '%s' "$response" | grep -F '/usr/local/etc/php' >/dev/null; then
        printf '%s\n' "FrankenPHP artifact reports unsafe /usr/local/etc/php ini fallback" >&2
        exit 46
      fi
      check_extensions "$expected_extensions,$optional_extensions,spx" printf '%s\n' "$response"
      printf 'public' >"$site_dir/asset.txt"
      printf 'private' >"$worker_reports/$capture_id/raw.txt"
      ln -s "$worker_reports/$capture_id/raw.txt" "$site_dir/report.txt"
      check_static_file asset.txt 200 public
      check_static_file report.txt 404 ''
      curl --unix-socket "$smoke_dir/admin.sock" --fail --silent --show-error --max-time 5 \
        -H 'Content-Type: application/json' \
        --data "{\"id\":\"$capture_id\",\"project\":\"smoke\",\"limit\":1,\"seconds\":10,\"metrics\":\"wt,ct,it,zm,zmab,zmfb\",\"builtins\":true}" \
        http://localhost/pv/profile >/dev/null
      # Neither static request may consume the one slot checked by check_profile.
      check_static_file asset.txt 200 public
      check_static_file report.txt 404 ''
      profiled=$(curl --fail --silent --show-error --max-time 5 \
        "http://127.0.0.1:$port/?SPX_ENABLED=0&SPX_UI_URI=/data/reports")
      if [ "$response" != "$profiled" ]; then
        printf '%s\n' "SPX changed the PHP response" >&2
        exit 50
      fi
      check_profile "$worker_reports/$capture_id" 0 "$frankenphp_binary" php-cli
      exit 0
    fi
    sleep 1
  done
  printf '%s\n' "FrankenPHP loopback smoke failed" >&2
  exit 44
)

if [ -x "$artifact_root/bin/frankenphp" ]; then
  frankenphp_binary="$artifact_root/bin/frankenphp"
  "$frankenphp_binary" php-cli -r 'printf("PHP %s\n", PHP_VERSION);' | grep -F "PHP $expected_version" >/dev/null
  check_extensions "$expected_extensions" "$frankenphp_binary" php-cli -r "foreach (get_loaded_extensions() as \$extension) { echo \$extension, PHP_EOL; }"
  check_mbregex "$frankenphp_binary" php-cli
  check_default_capabilities "$frankenphp_binary" php-cli
  check_optional_extensions "$frankenphp_binary" php-cli
  need python3
  need find
  need ln
  check_worker GPCS
  check_worker GPC
  exit 0
fi

if [ -x "$artifact_root/bin/php" ]; then
  php_binary="$artifact_root/bin/php"
  "$php_binary" -v | grep -F "PHP $expected_version" >/dev/null
  check_extensions "$expected_extensions" "$php_binary" -m
  check_mbregex "$php_binary"
  check_default_capabilities "$php_binary"
  if "$php_binary" --ini 2>&1 | grep -F '/usr/local/etc/php' >/dev/null; then
    printf '%s\n' "PHP artifact reports unsafe /usr/local/etc/php ini fallback" >&2
    exit 46
  fi
  check_optional_extensions "$php_binary"
  # A process supervisor must still observe signal termination while profiling.
  # shellcheck disable=SC2016
  PV_SPX_DIRECTORY="$reports_dir" SPX_ENABLED=1 SPX_REPORT=full SPX_METRICS=wt,ct,it,zm,zmab,zmfb SPX_BUILTINS=1 \
    "$php_binary" -n -d "extension=$spx" -d "spx.data_dir=$smoke_dir/redirect" \
    -r '
function pv_profile_smoke() { usleep(1); str_repeat("x", 53248); }
pv_profile_smoke();
$pid = pcntl_fork();
if ($pid === 0) { posix_kill(getmypid(), SIGTERM); exit(1); }
if ($pid < 0 || pcntl_waitpid($pid, $status) !== $pid ||
    !pcntl_wifsignaled($status) || pcntl_wtermsig($status) !== SIGTERM) exit(1);
'
  check_profile "$reports_dir" 1 "$php_binary"
  # Overflow must discard the capture while PHP finishes the application.
  mkdir "$smoke_dir/deep"
  # shellcheck disable=SC2016
  SPX_ENABLED=1 SPX_REPORT=full "$php_binary" -n -d "extension=$spx" -d "spx.data_dir=$smoke_dir/deep" \
    -r 'function recurse($n) { return $n ? recurse($n - 1) + 1 : 0; } exit(recurse(2100) === 2100 ? 0 : 1);'
  # shellcheck disable=SC2016
  PV_SMOKE_REPORTS="$smoke_dir/deep" "$php_binary" -n -r '
$directory = getenv("PV_SMOKE_REPORTS");
$errors = glob($directory . "/*.error");
exit(count($errors) === 1 && trim(file_get_contents($errors[0])) === "SPX call depth exceeded" &&
    (fileperms($errors[0]) & 0777) === 0600 && !glob($directory . "/*.json") ? 0 : 1);
'
  exit 0
fi

printf '%s\n' "artifact root has neither bin/php nor bin/frankenphp" >&2
exit 45
