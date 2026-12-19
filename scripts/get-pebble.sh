#!/bin/sh
# Télécharge Pebble (serveur ACME de test de Let's Encrypt, MPL-2.0), utilisé
# comme outil de test seulement, jamais lié à Ruche.
# Usage : scripts/get-pebble.sh [dossier]   puis   RUCHE_PEBBLE=<dossier>/pebble cargo test -p ruche-proxy -- --ignored
set -eu
VERSION=v2.10.3
SHA256=8578a9b335afb8ead81b2b536116010b65f27fee2fb32dbf5288aa7e91e2d203
DIR=${1:-/root/tools}
mkdir -p "$DIR"
TMP=$(mktemp -d)
curl -sSfL -o "$TMP/pebble.tgz" "https://github.com/letsencrypt/pebble/releases/download/$VERSION/pebble-linux-amd64.tar.gz"
tar xzf "$TMP/pebble.tgz" -C "$TMP"
echo "$SHA256  $TMP/pebble-linux-amd64/linux/amd64/pebble" | sha256sum -c -
install -m 0755 "$TMP/pebble-linux-amd64/linux/amd64/pebble" "$DIR/pebble"
rm -rf "$TMP"
echo "$DIR/pebble"
