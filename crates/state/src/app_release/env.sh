pv_activate() {
  local root bin vendor item entry
  local -a entries
  root="$(cygpath -u "$USERPROFILE")/.pv" || return
  bin="$root/bin/current"
  vendor="$root/composer/vendor/bin"
  export COMPOSER_HOME="$root/composer"
  export COMPOSER_CACHE_DIR="$COMPOSER_HOME/cache"
  IFS=: read -r -a entries <<< "$PATH"
  PATH="$bin:$vendor"
  for item in "${entries[@]}"; do
    entry="${item%/}"
    if [[ "${entry,,}" != "${bin,,}" && "${entry,,}" != "${vendor,,}" ]]; then
      PATH="$PATH:$item"
    fi
  done
  export PATH
}
pv_activate
unset -f pv_activate
