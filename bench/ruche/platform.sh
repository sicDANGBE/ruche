# Ruche nœud unique, sous systemd avec ses deux unités livrées, comme `ruche install`. Certificat obtenu par
# ACME auprès de Pebble (serveur de test, arrêté avant les mesures).
# Chargé par run.sh ; attend /usr/local/bin/ruche et $BENCH/ruche{,-entree}.service.

PEBBLE_VERSION=v2.10.3
PEBBLE_SHA256=8578a9b335afb8ead81b2b536116010b65f27fee2fb32dbf5288aa7e91e2d203
PEBBLE_RAW=https://raw.githubusercontent.com/letsencrypt/pebble/$PEBBLE_VERSION
DATA=/var/lib/ruche
SHARES=/root/ruche-parts.txt

platform_install() {
  # Volumes chiffrés (fscrypt) : l'option `encrypt` du système de fichiers racine.
  tune2fs -O encrypt "$(findmnt -no SOURCE /)" >/dev/null
  mkdir -p /opt/pebble
  t=$(mktemp -d)
  curl -sSfL --retry 3 -o "$t/pebble.tgz" \
    "https://github.com/letsencrypt/pebble/releases/download/$PEBBLE_VERSION/pebble-linux-amd64.tar.gz"
  tar xzf "$t/pebble.tgz" -C "$t"
  echo "$PEBBLE_SHA256  $t/pebble-linux-amd64/linux/amd64/pebble" | sha256sum -c - >/dev/null
  install -m 0755 "$t/pebble-linux-amd64/linux/amd64/pebble" /opt/pebble/pebble
  fetch "$PEBBLE_RAW/test/certs/pebble.minica.pem" /opt/pebble/minica.pem \
    0c502e52627ff7de972c7e9e065640103b4589b4e2d23d3fcf21bef1e3c8c67c
  fetch "$PEBBLE_RAW/test/certs/localhost/cert.pem" /opt/pebble/cert.pem \
    c87fb918d9bac8db11aa54493b5f0cf6e0725a3fe73f617d1c64737e1ab4caf9
  fetch "$PEBBLE_RAW/test/certs/localhost/key.pem" /opt/pebble/key.pem \
    0977979255b0e0721c17335c056b627f66a43cf56e5a52f3cda81fb111ecf00e
  rm -rf "$t"
  cat > /opt/pebble/pebble.json <<JSON
{"pebble": {"listenAddress": "127.0.0.1:14000", "managementListenAddress": "127.0.0.1:15000",
 "certificate": "/opt/pebble/cert.pem", "privateKey": "/opt/pebble/key.pem",
 "httpPort": 5002, "tlsPort": 443, "ocspResponderURL": "", "externalAccountBindingRequired": false}}
JSON

  install -m 0644 "$BENCH/ruche.service" /etc/systemd/system/ruche.service
  install -m 0644 "$BENCH/ruche-entree.service" /etc/systemd/system/ruche-entree.service
  useradd --system --user-group --no-create-home --home-dir / --shell /usr/sbin/nologin ruche-entree
  mkdir -p /etc/systemd/system/ruche.service.d
  # L'entrée ne démarre que si ce fichier la demande.
  cat > /etc/systemd/system/ruche.service.d/reglages.conf <<CONF
[Service]
Environment=RUCHE_ENTREE=/run/ruche/entree.sock
ExecStart=
ExecStart=/usr/local/bin/ruche server --data $DATA --acme-annuaire https://localhost:14000/dir --acme-racine /opt/pebble/minica.pem
CONF
  systemctl daemon-reload
  ruche init --data "$DATA" | sed -n 's/^ *part [0-9] : //p' > "$SHARES"
  chmod 0600 "$SHARES"
}

# Démarrage complet, déverrouillage compris (2 parts gardées pour le banc seulement).
platform_start() {
  systemctl start ruche ruche-entree
  wait_until 120 ruche status
  head -n 2 "$SHARES" | ruche unlock >/dev/null
}

# Arrêt complet : le démon et tous les conteneurs.
platform_stop() {
  systemctl stop ruche ruche-entree
  for cg in /sys/fs/cgroup/ruche/*/; do
    [ -d "$cg" ] && echo 1 > "$cg/cgroup.kill"
  done
  sleep 2
}

platform_ready() { ruche status; }

services_deploy() {
  # Pebble ne tourne que le temps d'obtenir le certificat (hors mesures). Pas de
  # DNS public pour web.bench.test : il accepte les défis sans les vérifier.
  systemd-run --unit=pebble -E PEBBLE_VA_ALWAYS_VALID=1 -E PEBBLE_VA_NOSLEEP=1 \
    /opt/pebble/pebble -config /opt/pebble/pebble.json >/dev/null
  wait_until 60 curl -s --cacert /opt/pebble/minica.pem -o /dev/null https://localhost:14000/dir
  dir=$(mktemp -d)
  for f in "$BENCH"/ruche/objects/*.toml; do pin "$f" > "$dir/$(basename "$f")"; done
  ruche apply -f "$dir"
  rm -rf "$dir"
}

# Adresse de l'instance d'un service (la plus récente).
addr_of() {
  for d in $(ls -dt "$DATA"/instances/"$1"-*/ 2>/dev/null); do
    sed -n 's/.*"addr":"\([0-9.]*\)".*/\1/p' "$d/net.json" && return 0
  done
  return 1
}

services_ready() {
  pg=$(addr_of postgres) && n8n=$(addr_of n8n) || return 1
  [ -n "$pg" ] && [ -n "$n8n" ] || return 1
  timeout 3 bash -c "exec 3<>/dev/tcp/$pg/5432" 2>/dev/null || return 1
  [ "$(curl -s -o /dev/null -w '%{http_code}' --max-time 5 "http://$n8n:5678/healthz")" = 200 ] || return 1
  tls_ok
}

# Pebble ne fait pas partie de la plateforme : arrêté avant les mesures.
platform_quiesce() { systemctl stop pebble 2>/dev/null || true; }

services_cgroups() { ls -d /sys/fs/cgroup/ruche/*/ 2>/dev/null | sed 's:/$::'; }

platform_logs() { journalctl -u ruche --no-pager; }
