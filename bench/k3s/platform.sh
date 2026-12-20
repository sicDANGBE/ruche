# k3s nœud unique, configuration par défaut (Traefik, CoreDNS, metrics-server,
# local-path), installé hors ligne depuis la version publiée. Chargé par run.sh.

K3S_VERSION=v1.37.4+k3s1
K3S_SHA256=ad6b0a993104a25431e33689048daa021c446e0dbe084da22ab3efe4cea65107
K3S_IMAGES_SHA256=9bd1081c012605c23abab108706f6b6e6a21901018c7525ae189893dbfe7dc08
K3S_INSTALL_SHA256=ed01f89fd977bf20ac1516bbebf8370bf3ddbaa55dac8aba610956a4c78cc00b
K3S_URL="https://github.com/k3s-io/k3s/releases/download/$(echo "$K3S_VERSION" | sed 's/+/%2B/')"
KUBECTL="k3s kubectl"

platform_install() {
  fetch "$K3S_URL/k3s" /usr/local/bin/k3s "$K3S_SHA256"
  chmod 0755 /usr/local/bin/k3s
  mkdir -p /var/lib/rancher/k3s/agent/images
  fetch "$K3S_URL/k3s-airgap-images-amd64.tar.zst" \
    /var/lib/rancher/k3s/agent/images/k3s-airgap-images-amd64.tar.zst "$K3S_IMAGES_SHA256"
  fetch "https://raw.githubusercontent.com/k3s-io/k3s/$(echo "$K3S_VERSION" | sed 's/+/%2B/')/install.sh" \
    /root/k3s-install.sh "$K3S_INSTALL_SHA256"
  INSTALL_K3S_SKIP_DOWNLOAD=true INSTALL_K3S_SKIP_START=true sh /root/k3s-install.sh
}

platform_start() { systemctl start k3s; }

# Arrêt complet : le service et tous les pods (k3s les laisse tourner sinon).
platform_stop() {
  systemctl stop k3s
  /usr/local/bin/k3s-killall.sh >/dev/null 2>&1 || true
}

# Tous les pods système sont prêts (ou terminés pour les tâches d'installation).
platform_ready() {
  out=$($KUBECTL get pods -n kube-system --no-headers 2>/dev/null) || return 1
  [ -n "$out" ] || return 1
  echo "$out" | awk '{ split($2, r, "/"); if (!($3 == "Completed" || ($3 == "Running" && r[1] == r[2]))) bad = 1 } END { exit bad }' \
    && $KUBECTL get deploy -n kube-system traefik >/dev/null 2>&1
}

services_deploy() {
  dir=$(mktemp -d)
  openssl req -x509 -newkey rsa:2048 -nodes -days 30 -subj "/CN=web.bench.test" \
    -addext "subjectAltName=DNS:web.bench.test" -keyout "$dir/tls.key" -out "$dir/tls.crt" 2>/dev/null
  $KUBECTL create namespace bench --dry-run=client -o yaml | $KUBECTL apply -f -
  $KUBECTL -n bench create secret tls web-tls --cert="$dir/tls.crt" --key="$dir/tls.key" \
    --dry-run=client -o yaml | $KUBECTL apply -f -
  for f in "$BENCH"/k3s/manifests/*.yaml; do pin "$f"; echo "---"; done | $KUBECTL apply -f -
  rm -rf "$dir"
}

services_ready() {
  $KUBECTL -n bench wait --for=condition=Ready pod --all --timeout=5s && tls_ok
}

platform_quiesce() { :; }

# cgroups des pods du namespace bench (pilote systemd ou cgroupfs).
services_cgroups() {
  for uid in $($KUBECTL -n bench get pods -o jsonpath='{.items[*].metadata.uid}'); do
    u=$(echo "$uid" | tr - _)
    find /sys/fs/cgroup -maxdepth 4 -type d \( -name "*pod$uid*" -o -name "*pod$u*" \) -print -prune
  done
}

platform_logs() {
  journalctl -u k3s --no-pager | tail -n 3000
  $KUBECTL get pods -A -o wide 2>&1
  $KUBECTL get events -A --sort-by=.lastTimestamp 2>&1 | tail -n 200
}
