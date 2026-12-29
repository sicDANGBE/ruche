#!/bin/sh
# Perd un serveur pour de vrai, et le remonte sur un neuf avec ses copies.
#
# 0. Sur l'hôte, sans conteneurs : un serveur copie chez un autre, a un disque abîmé, est
#    piraté, revient à une date d'avant, puis brûle ; un neuf reprend ses données chez l'autre.
# 1. VM « ancien » : PostgreSQL 18 (image local/…), Redis, un service à fichiers, des
#    secrets ; copie sur un second disque. Chaque copie est essayée, puis tout le projet ; un
#    morceau abîmé est repris d'un troisième disque.
# 2. La VM est tuée net et son disque effacé : il ne reste que le second disque et 2 parts.
# 3. VM « neuf » : `ruche install`, `ruche restaurer --machine`, puis tout est comparé, et
#    le vrai programme restic relit les copies.
#
# Usage : scripts/it-sauvegarde.sh CHEMIN/ruche        (binaire statique)
# Variables : RUCHE_VM_IMAGE (image cloud noble, téléchargée sinon),
#   RUCHE_IT_IMAGES (dossier où garder les images des services, défaut target/it-images),
#   RUCHE_VM_SSH_PORT (défaut 2224).
# Demande root, qemu-system-x86, qemu-utils, genisoimage, python3, restic, et 8 Go libres.
set -eu

# Relevées le 2026-12-28 ; l'empreinte est celle de SHA256SUMS, chez Ubuntu.
NOBLE=https://cloud-images.ubuntu.com/releases/noble/release-20261213/ubuntu-24.04-server-cloudimg-amd64.img
NOBLE_SHA256=ce8aacfc51dca2628edf87901336f21d0443bb9961d8523e727f33d76c2c77e2

[ -x "${1:-}" ] || { sed -n '2,17p' "$0"; exit 2; }
RUCHE=$(realpath "$1")
ROOT=$(cd "$(dirname "$0")/.." && pwd)
IT=$ROOT/target/it
IMAGES=${RUCHE_IT_IMAGES:-$ROOT/target/it-images}
TRAVAIL=$(mktemp -d "$ROOT/target/it-sauvegarde.XXXXXX")
export RUCHE_VM_DIR="$TRAVAIL/vm" RUCHE_VM_DISQUE="$TRAVAIL/coffre.img"
export RUCHE_VM_SSH_PORT="${RUCHE_VM_SSH_PORT:-2224}"
vm() { "$ROOT/scripts/it-vm.sh" "$@"; }

detruire() {
  pid=$(cat "$RUCHE_VM_DIR/qemu.pid" 2>/dev/null) || return 0
  kill -KILL "$pid" 2>/dev/null || true
  while kill -0 "$pid" 2>/dev/null; do sleep 1; done
  rm -f "$RUCHE_VM_DIR/disk.qcow2" "$RUCHE_VM_DIR/qemu.pid"
}
trap 'detruire; rm -rf "$TRAVAIL" "$IT/sauvegarde"' EXIT
trap 'exit 130' INT TERM

echo "=== deux serveurs reliés"
python3 -u "$ROOT/scripts/it-sauvegarde.py" deux "$RUCHE"

if [ -z "${RUCHE_VM_IMAGE:-}" ]; then
  RUCHE_VM_IMAGE=$TRAVAIL/noble.img
  curl -fsSL --retry 3 -o "$RUCHE_VM_IMAGE" "$NOBLE"
  echo "$NOBLE_SHA256  $RUCHE_VM_IMAGE" | sha256sum -c --quiet -
fi
export RUCHE_VM_IMAGE
python3 "$ROOT/scripts/it-sauvegarde.py" images "$IMAGES"

# Vu dans la VM sous /ruche/sauvegarde.
rm -rf "$IT/sauvegarde"
mkdir -p "$IT/sauvegarde" "$RUCHE_VM_DIR"
cp -r "$IMAGES" "$IT/sauvegarde/images"
cp "$RUCHE" "$IT/sauvegarde/ruche"
cp "$(command -v restic)" "$ROOT/scripts/it-sauvegarde.py" "$ROOT/scripts/it-install.py" "$IT/sauvegarde/"

truncate -s 8G "$RUCHE_VM_DISQUE"
mkfs.ext4 -q -L coffre "$RUCHE_VM_DISQUE"

echo "=== l'ancien serveur"
RUCHE_VM_NOM=ancien vm up
vm ssh 'python3 -u /ruche/sauvegarde/it-sauvegarde.py ancien'

echo "=== il est perdu : tué net, son disque effacé"
detruire

echo "=== un serveur neuf"
RUCHE_VM_NOM=neuf vm up
vm ssh 'python3 -u /ruche/sauvegarde/it-sauvegarde.py neuf'
