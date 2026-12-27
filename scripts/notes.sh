#!/bin/sh
# Écrit les notes d'une version, prises dans CHANGELOG.md :
#
#   scripts/notes.sh 0.2.0 [CHANGELOG.md]
#
# Échoue si la version n'y est pas, n'a pas de date ou n'a pas de texte. La
# publication s'en sert : une version sans notes ne sort pas.
set -eu

version=$1
file=${2:-CHANGELOG.md}
notes=$(awk -v v="$version" '
  /^## / || /^\[[^]]*\]: / { on = 0 }
  on { print }
  index($0, "## [" v "] - ") == 1 && $NF ~ /^[0-9]+-[0-9]+-[0-9]+$/ { on = 1 }
' "$file")
if ! printf '%s\n' "$notes" | grep -q '[^[:space:]]'; then
  echo "erreur : $file n'a pas de notes datées pour la version $version" >&2
  exit 1
fi
printf '%s\n' "$notes" | sed '/./,$!d'
