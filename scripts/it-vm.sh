#!/bin/sh
# Lance les tests d'intégration (marqués #[ignore]) dans une VM Ubuntu 24.04
# jetable : cgroup v2, userns, nftables, overlayfs, sans toucher l'hôte.
#
# Usage :
#   scripts/it-vm.sh up                 démarre la VM (QEMU, KVM si présent)
#   scripts/it-vm.sh test [cargo args]  compile les tests en musl et les lance dans la VM
#                                       (RUCHE_PEBBLE=/chemin/pebble : copié et transmis aux tests ;
#                                        RUCHE_J1=/chemin/ruche : binaire du jalon 1, pour la mise à jour en place ;
#                                        RUCHE_POSTGRES=/dossier : image PostgreSQL, pour la restauration)
#   scripts/it-vm.sh ssh [cmd]          commande dans la VM
#   scripts/it-vm.sh down               arrête la VM
#
# RUCHE_IT_FILTER=nom : ne lance que les tests dont le nom contient `nom`.
# Variables : RUCHE_VM_DIR (défaut /root/vm), RUCHE_VM_IMAGE (image cloud noble),
#   RUCHE_VM_NOM (nom de la machine), RUCHE_VM_DISQUE (image brute d'un second disque,
#   vu dans la VM sous /dev/disk/by-id/virtio-coffre).
set -eu

VM_DIR=${RUCHE_VM_DIR:-/root/vm}
IMAGE=${RUCHE_VM_IMAGE:-$VM_DIR/noble.img}
PORT=${RUCHE_VM_SSH_PORT:-2222}
KEY=$VM_DIR/id_ed25519
ROOT=$(cd "$(dirname "$0")/.." && pwd)
NOM=${RUCHE_VM_NOM:-ruche-it}
TARGET=x86_64-unknown-linux-musl

ssh_vm() {
  ssh -q -i "$KEY" -p "$PORT" -o StrictHostKeyChecking=accept-new -o UserKnownHostsFile="$VM_DIR/known_hosts" \
    -o ConnectTimeout=5 root@127.0.0.1 "$@"
}

up() {
  mkdir -p "$VM_DIR"
  [ -f "$KEY" ] || ssh-keygen -q -t ed25519 -N '' -f "$KEY"
  if [ ! -f "$VM_DIR/disk.qcow2" ]; then
    rm -f "$VM_DIR/known_hosts"
    qemu-img create -q -f qcow2 -b "$IMAGE" -F qcow2 "$VM_DIR/disk.qcow2" 20G
  fi
  cat > "$VM_DIR/user-data" <<EOF
#cloud-config
disable_root: false
ssh_pwauth: false
users:
  - name: root
    ssh_authorized_keys: ["$(cat "$KEY.pub")"]
runcmd:
  - [sh, -c, "mkdir -p /ruche && mount -t 9p -o trans=virtio,version=9p2000.L,msize=1048576 ruche /ruche || true"]
EOF
  printf 'instance-id: %s\nlocal-hostname: %s\n' "$NOM" "$NOM" > "$VM_DIR/meta-data"
  genisoimage -quiet -output "$VM_DIR/seed.iso" -volid cidata -joliet -rock \
    "$VM_DIR/user-data" "$VM_DIR/meta-data"
  ACCEL="-accel tcg,thread=multi -cpu max"
  [ -w /dev/kvm ] && ACCEL="-accel kvm -cpu host"
  SECOND=""
  [ -n "${RUCHE_VM_DISQUE:-}" ] &&
    SECOND="-drive file=$RUCHE_VM_DISQUE,if=none,id=coffre,format=raw -device virtio-blk-pci,drive=coffre,serial=coffre"
  mkdir -p "$ROOT/target/it"
  # shellcheck disable=SC2086
  qemu-system-x86_64 $ACCEL -m 4096 -smp "$(nproc)" -display none -daemonize \
    -pidfile "$VM_DIR/qemu.pid" -serial "file:$VM_DIR/console.log" \
    -drive "file=$VM_DIR/disk.qcow2,if=none,id=systeme" -device virtio-blk-pci,drive=systeme,bootindex=1 \
    -drive "file=$VM_DIR/seed.iso,media=cdrom" $SECOND \
    -netdev "user,id=n0,hostfwd=tcp:127.0.0.1:$PORT-:22" -device virtio-net-pci,netdev=n0 \
    -virtfs "local,path=$ROOT/target/it,mount_tag=ruche,security_model=none,id=ruche"
  printf 'attente de la VM'
  i=0
  until ssh_vm true 2>/dev/null; do
    i=$((i + 1))
    [ $i -gt 180 ] && { echo; echo "la VM ne répond pas, voir $VM_DIR/console.log"; exit 1; }
    printf '.'
    sleep 5
  done
  echo ' prête'
  # SSH répond parfois avant que cloud-init ait créé /ruche ; il peut aussi le monter
  # entre l'essai et la commande.
  ssh_vm 'mkdir -p /ruche; mountpoint -q /ruche || mount -t 9p -o trans=virtio,version=9p2000.L,msize=1048576 ruche /ruche || mountpoint -q /ruche'
  # Un vrai serveur NFS, celui du noyau : les essais le démarrent eux-mêmes.
  ssh_vm 'command -v exportfs > /dev/null || {
    export DEBIAN_FRONTEND=noninteractive
    apt-get -qq update && apt-get -qq install -y nfs-kernel-server > /dev/null
    systemctl disable -q --now nfs-server rpcbind.socket rpcbind
  }' || echo "serveur NFS non installé : les essais NFS échoueront" >&2
}

tests() {
  mkdir -p "$ROOT/target/it"
  # Sans KVM, un binaire optimisé et sans symboles va dix fois plus vite.
  export CARGO_PROFILE_DEV_OPT_LEVEL=2 CARGO_PROFILE_DEV_DEBUG=0
  export CARGO_PROFILE_TEST_OPT_LEVEL=2 CARGO_PROFILE_TEST_DEBUG=0
  # Binaire ruche (assistant runtime et init) puis binaires de test, tous statiques.
  cargo build -q --target $TARGET -p ruche
  cp "$ROOT/target/$TARGET/debug/ruche" "$ROOT/target/it/ruche"
  cargo test -q --no-run --target $TARGET "$@" --message-format=json 2>/dev/null \
    | grep -E '"profile":\{[^}]*"test":true' | sed -n 's/.*"executable":"\([^"]*\)".*/\1/p' > "$ROOT/target/it/list"
  # Les dépôts écrits par les tests sont relus par le vrai restic.
  if command -v restic > /dev/null; then cp "$(command -v restic)" "$ROOT/target/it/restic"; fi
  # Pebble (serveur ACME de test), si fourni : RUCHE_PEBBLE=/chemin/pebble.
  PEB=""
  if [ -n "${RUCHE_PEBBLE:-}" ]; then
    cp "$RUCHE_PEBBLE" "$ROOT/target/it/pebble"
    PEB="RUCHE_PEBBLE=/ruche/pebble"
  fi
  if [ -n "${RUCHE_J1:-}" ]; then
    cp "$RUCHE_J1" "$ROOT/target/it/ruche-j1"
    PEB="$PEB RUCHE_J1=/ruche/ruche-j1"
  fi
  # Image PostgreSQL officielle : manifest.json, et chaque objet sous son sha256.
  if [ -n "${RUCHE_POSTGRES:-}" ]; then
    rm -rf "$ROOT/target/it/postgres"
    cp -r "$RUCHE_POSTGRES" "$ROOT/target/it/postgres"
    PEB="$PEB RUCHE_POSTGRES=/ruche/postgres"
  fi
  : > "$ROOT/target/it/run.sh"
  while read -r exe; do
    name=$(basename "$exe")
    cp "$exe" "$ROOT/target/it/$name"
    echo "echo \"== $name\"; RUCHE_IT=1 PATH=\$PATH:/ruche $PEB RUCHE_BIN=/ruche/ruche /ruche/$name --ignored --test-threads=1 ${RUCHE_IT_NOCAPTURE:+--nocapture} ${RUCHE_IT_FILTER:-} || fail=1" >> "$ROOT/target/it/run.sh"
  done < "$ROOT/target/it/list"
  ssh_vm "cd /tmp && fail=0; . /ruche/run.sh; exit \$fail"
}

case "${1:-}" in
  up) up ;;
  test) shift; tests "$@" ;;
  ssh) shift; ssh_vm "$@" ;;
  down) [ -f "$VM_DIR/qemu.pid" ] && kill "$(cat "$VM_DIR/qemu.pid")" || true ;;
  *) sed -n '2,17p' "$0"; exit 2 ;;
esac
