#!/bin/bash
set -u
source "$(dirname "$(readlink -f "$0")")/../env.sh"
server=$deps/wineserver/server/wineserver
wine_cmd="${WINE_BIN:-wine}"
wineserver_cmd="${WINESERVER_BIN:-wineserver}"
if [ -z "${PROTON_DIR:-}" ] && [ "${LARP_WINE_VIEW_TREE:-1}" != 0 ] && [ -x "$server" ]; then
  if [ "$("$wine_cmd" --version)" = "$(cat "$deps/wineserver/version" 2>/dev/null)" ]; then
    if ! mount --bind "$server" "$(command -v wineserver)" 2>/dev/null; then
      echo "note: could not bind the patched wineserver (run under unshare -rnm or ./setup.sh wine)" >&2
    fi
  else
    echo "the system wine changed: run $root/setup.sh wine to get the patched wineserver back" >&2
  fi
fi
export WINESERVER="$wineserver_cmd"
trap 'timeout -k 1s 4s "$wineserver_cmd" -k >/dev/null 2>&1 || true' EXIT
"$wine_cmd" "$@"
