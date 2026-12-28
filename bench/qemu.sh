#!/bin/sh
# Passages du banc dans des VM neuves sous QEMU, depuis la machine hôte :
# une VM jetable par passage, créée depuis l'image cloud et cloud-init.yaml.
#
# Usage : bench/qemu.sh <k3s|ruche> [--runs N] [--from N] [--settle S] [--window S]
# Variables : RUCHE_BENCH_IMAGE (image cloud qcow2 ; Debian 13 « genericcloud »
#   recommandée, défaut <travail>/noble.img), RUCHE_BENCH_DIR (travail, défaut
#   ~/.cache/ruche-bench), RUCHE_BENCH_CA (autorité à ajouter dans la VM, si le
#   réseau passe par un proxy qui intercepte TLS), RUCHE_BENCH_KEEP=1 (garder
#   la dernière VM allumée), RUCHE_BENCH_OUT (dossier des résultats),
#   RUCHE_BENCH_PORT (port ssh local de la VM, défaut 2223).
# Résultats : bench/results/<date>/.
set -eu
ROOT=$(cd "$(dirname "$0")/.." && pwd)
PLAT=${1:-}
case "$PLAT" in k3s|ruche) shift ;; *) sed -n '2,11p' "$0"; exit 2 ;; esac
RUNS=5; FROM=1; SETTLE=300; WINDOW=600
while [ $# -gt 0 ]; do
  case "$1" in
    --runs) RUNS=$2; shift 2 ;;
    --from) FROM=$2; shift 2 ;;
    --settle) SETTLE=$2; shift 2 ;;
    --window) WINDOW=$2; shift 2 ;;
    *) echo "option inconnue : $1" >&2; exit 2 ;;
  esac
done
WORK=${RUCHE_BENCH_DIR:-${XDG_CACHE_HOME:-$HOME/.cache}/ruche-bench}
IMAGE=${RUCHE_BENCH_IMAGE:-$WORK/noble.img}
OUT=${RUCHE_BENCH_OUT:-$ROOT/bench/results/$(date +%Y-%m-%d)}
PORT=${RUCHE_BENCH_PORT:-2223}
TARGET=x86_64-unknown-linux-musl
KEY=$WORK/id_ed25519
mkdir -p "$WORK" "$OUT"
[ -f "$KEY" ] || ssh-keygen -q -t ed25519 -N '' -f "$KEY"

ssh_vm() {
  # -F /dev/null et IdentitiesOnly : ni la config ssh de l'utilisateur ni les
  # clés de son agent (trop d'essais = refus de sshd avant notre clé).
  ssh "${SSHV:--q}" -F /dev/null -i "$KEY" -p "$PORT" -o IdentitiesOnly=yes -o IdentityAgent=none \
    -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o BatchMode=yes \
    -o ConnectTimeout=5 -o ServerAliveInterval=30 root@127.0.0.1 "$@"
}

cargo build -q --release --target $TARGET -p ruche -p measure --manifest-path "$ROOT/Cargo.toml"

run=$FROM
LAST=$((FROM + RUNS - 1))
failed=0
while [ "$run" -le "$LAST" ]; do
  echo "== $PLAT, passage $run/$LAST"
  rm -f "$WORK/disk.qcow2"
  qemu-img create -q -f qcow2 -b "$IMAGE" -F qcow2 "$WORK/disk.qcow2" 20G
  sed "s|@SSH_KEY@|$(cat "$KEY.pub")|" "$ROOT/bench/cloud-init.yaml" > "$WORK/user-data"
  printf 'instance-id: banc-%s-%s\nlocal-hostname: banc\n' "$PLAT" "$run" > "$WORK/meta-data"
  genisoimage -quiet -output "$WORK/seed.iso" -volid cidata -joliet -rock "$WORK/user-data" "$WORK/meta-data"
  ACCEL="-accel tcg,thread=multi -cpu max"
  [ -w /dev/kvm ] && ACCEL="-accel kvm -cpu host"
  # shellcheck disable=SC2086
  qemu-system-x86_64 $ACCEL -smp 2 -m 4096 -display none -daemonize -pidfile "$WORK/qemu.pid" \
    -serial "file:$WORK/console.log" \
    -drive "file=$WORK/disk.qcow2,if=virtio" -drive "file=$WORK/seed.iso,media=cdrom" \
    -netdev "user,id=n0,hostfwd=tcp:127.0.0.1:$PORT-:22" -device virtio-net-pci,netdev=n0
  i=0
  until ssh_vm 'cloud-init status --wait >/dev/null 2>&1; true' 2>/dev/null; do
    i=$((i + 1))
    if [ $i -gt 120 ]; then
      echo "VM injoignable, voir $WORK/console.log ; dernier essai ssh :"
      SSHV=-v ssh_vm true 2>&1 | grep -vE '^debug2|^debug3' | tail -n 15 | sed 's/^/  /'
      kill "$(cat "$WORK/qemu.pid")" 2>/dev/null || true
      exit 1
    fi
    sleep 5
  done
  if [ -n "${RUCHE_BENCH_CA:-}" ]; then
    ssh_vm 'cat > /usr/local/share/ca-certificates/banc.crt && update-ca-certificates >/dev/null' < "$RUCHE_BENCH_CA"
  fi
  tar -C "$ROOT" -c bench/lib.sh bench/run.sh bench/k3s bench/ruche bench/services \
    | ssh_vm 'mkdir -p /opt && tar -x -C /opt'
  for u in ruche ruche-entree; do
    ssh_vm "install -m 0644 /dev/stdin /opt/bench/$u.service" < "$ROOT/packaging/$u.service"
  done
  ssh_vm 'install -m 0755 /dev/stdin /usr/local/bin/ruche' < "$ROOT/target/$TARGET/release/ruche"
  ssh_vm 'install -m 0755 /dev/stdin /usr/local/bin/measure' < "$ROOT/target/$TARGET/release/measure"
  # Détaché de la session ssh : une coupure côté hôte n'interrompt pas le passage.
  ssh_vm "mkdir -p /root/results; nohup sh -c 'sh /opt/bench/run.sh $PLAT --run $run --settle $SETTLE --window $WINDOW --out /root/results > /root/results/$PLAT-run-$run.log 2>&1; echo \$? > /root/run-status' >/dev/null 2>&1 &"
  last=""
  until ssh_vm 'test -f /root/run-status' 2>/dev/null; do
    sleep 30
    l=$(ssh_vm "grep 'banc :' /root/results/$PLAT-run-$run.log | tail -n 1" 2>/dev/null || true)
    [ "$l" = "$last" ] || { echo "$l"; last=$l; }
  done
  status=$(ssh_vm 'cat /root/run-status' 2>/dev/null || echo 255)
  [ "$status" = 0 ] || { echo "passage $run : ÉCHEC (code $status)"; failed=$((failed + 1)); }
  tmp=$(mktemp -d)
  ssh_vm 'tar -C /root/results -c .' | tar -x -C "$tmp"
  for f in "$tmp"/*; do
    case "$f" in
      *-startup.csv)
        dst="$OUT/$(basename "$f")"
        [ -f "$dst" ] || head -n 1 "$f" > "$dst"
        tail -n +2 "$f" >> "$dst" ;;
      *) cp "$f" "$OUT/" ;;
    esac
  done
  rm -rf "$tmp"
  # RUCHE_BENCH_KEEP=1 : la dernière VM reste allumée pour enquêter (ssh -p $PORT).
  if [ "${RUCHE_BENCH_KEEP:-0}" = 1 ] && [ "$run" -eq "$LAST" ]; then
    echo "VM gardée : ssh -i $KEY -p $PORT root@127.0.0.1"
  else
    kill "$(cat "$WORK/qemu.pid")" 2>/dev/null || true
  fi
  sleep 2
  run=$((run + 1))
done
echo "résultats : $OUT (puis : measure summarize $OUT)"
[ "$failed" -eq 0 ] || { echo "$failed passage(s) en échec" >&2; exit 1; }
