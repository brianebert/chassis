#!/bin/bash
# Writes Config/root_ticket.txt and Config/iroh_api_key.txt, which the app
# bundles: the same root ticket and shared relay key the public installer
# (chassis-oss/install-chassis.sh) carries. Config/ is not for sharing.
set -e
HERE=$(cd "$(dirname "$0")" && pwd)
INSTALLER=${1:-"$(cd "$(dirname "$0")/.." && pwd)/install-chassis.sh"}
mkdir -p "$HERE/Config"
value() { sed -n "s/^$1=\"\([^\"]*\)\".*/\1/p" "$INSTALLER" | head -1; }
for pair in "ROOT_TICKET root_ticket.txt" "IROH_API_KEY iroh_api_key.txt"; do
  set -- $pair
  v=$(value $1); [ -n "$v" ] || { echo "no $1 in $INSTALLER" >&2; exit 1; }
  (umask 077; printf '%s' "$v" > "$HERE/Config/$2")
done
echo "wrote $HERE/Config/root_ticket.txt and iroh_api_key.txt"
