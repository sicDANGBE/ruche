#!/bin/sh
# Signe une version de Ruche déjà compilée par GitHub, et la rend visible :
#
#   scripts/signer.sh 0.5.0
#
# À lancer sur le poste qui a la clé, dans une copie du dépôt qui a l'étiquette.
# Demande la phrase de passe de la clé. Il faut `gh`, connecté au compte.
#
# RUCHE_CLE : la clé privée ; sinon ~/.ssh/ruche-signature.
set -eu

fail() {
  echo "erreur : $1" >&2
  exit 1
}

[ $# = 1 ] || fail "usage : scripts/signer.sh 0.5.0"
version=${1#v}
cle=${RUCHE_CLE:-$HOME/.ssh/ruche-signature}
repo=sicDANGBE/ruche
cd "$(dirname "$0")/.."
command -v gh >/dev/null || fail "il manque la commande gh : https://cli.github.com"
[ -f "$cle" ] || fail "clé introuvable : $cle (RUCHE_CLE=chemin pour une autre)"
git rev-parse -q --verify "v$version^{commit}" >/dev/null \
  || fail "étiquette v$version absente ici : git fetch origin tag v$version"

dir=$(mktemp -d)
trap 'rm -rf "$dir"' EXIT
gh release download "v$version" -R "$repo" -D "$dir" -p 'ruche-*' -p SHA256SUMS
git show "v$version:compatibilite.toml" > "$dir/compatibilite.toml"
git show "v$version:packaging/cles-de-version.pub" > "$dir/cles"

# Une clé ajoutée ici serait acceptée par toutes les machines une fois la version signée.
avant=$(git describe --tags --abbrev=0 "v$version^" 2>/dev/null || true)
if [ -n "$avant" ] && ! git diff --quiet "$avant" "v$version" -- packaging/cles-de-version.pub; then
  echo "⚠ Les clés de signature ont changé depuis $avant :"
  git --no-pager diff "$avant" "v$version" -- packaging/cles-de-version.pub
  printf "Est-ce voulu ? Tapez « oui » : "
  read -r reponse
  [ "$reponse" = oui ] || fail "rien n'a été signé"
fi

cd "$dir"
sha256sum -c --quiet SHA256SUMS || fail "un fichier de la version est abîmé"
depuis=$(awk -v t="[versions.\"${version%.*}\"]" '
  /^\[/ { on = ($0 == t) }
  on && /^depuis = / { gsub(/^depuis = |[],"[]/, ""); print }
' compatibilite.toml)
{
  echo "version $version"
  echo "depuis $depuis"
  sha256sum ruche-*
} > FICHE
echo "À signer :"
cat FICHE
ssh-keygen -q -Y sign -f "$cle" -n ruche-version FICHE
sed -n 's/^ssh-ed25519 /ruche &/p' cles > signataires
ssh-keygen -q -Y verify -f signataires -I ruche -n ruche-version -s FICHE.sig < FICHE \
  || fail "cette clé n'est pas dans packaging/cles-de-version.pub : rien n'a été publié"

gh release upload "v$version" -R "$repo" --clobber FICHE FICHE.sig
# Un correctif d'une ancienne ligne ne doit pas redevenir « la dernière ».
actuelle=$(gh api "repos/$repo/releases/latest" --jq .tag_name 2>/dev/null || true)
plus_haute=$(printf '%s\n' "$actuelle" "v$version" | sort -V | tail -n 1)
derniere=false
[ "$plus_haute" = "v$version" ] && derniere=true
gh release edit "v$version" -R "$repo" --prerelease=false --latest="$derniere"
echo "✓ Ruche $version est signé et publié"
