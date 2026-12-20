# Fonctions communes du banc (POSIX sh), chargées par run.sh.

log() { printf '%s banc : %s\n' "$(date +%H:%M:%S)" "$*" >&2; }

# Secondes depuis le démarrage, au centième (pour les durées).
now() { cut -d' ' -f1 /proc/uptime; }

elapsed() { awk -v a="$1" -v b="$(now)" 'BEGIN { printf "%.2f", b - a }'; }

# Référence épinglée d'un service de services/images.lock.
img() { awk -v n="$1" '$1 == n { print $2 }' "$BENCH/services/images.lock"; }

# Remplace @POSTGRES@, @N8N@, @WEB@ par les références épinglées.
pin() {
  sed -e "s|@POSTGRES@|$(img postgres)|g" -e "s|@N8N@|$(img n8n)|g" -e "s|@WEB@|$(img web)|g" "$1"
}

# wait_until DÉLAI COMMANDE… : relance COMMANDE toutes les 2 s jusqu'au succès.
wait_until() {
  limit=$1; shift
  start=$(now)
  until "$@" >/dev/null 2>&1; do
    if awk -v a="$start" -v b="$(now)" -v l="$limit" 'BEGIN { exit !(b - a > l) }'; then
      log "délai dépassé ($limit s) : $*"
      return 1
    fi
    sleep 2
  done
}

# Télécharge URL vers FICHIER et vérifie son sha256.
fetch() {
  curl -sSfL --retry 3 -o "$2" "$1"
  echo "$3  $2" | sha256sum -c - >/dev/null
}

# La route TLS répond 200 (certificat non vérifié : seule la disponibilité compte ici).
tls_ok() {
  [ "$(curl -sk -o /dev/null -w '%{http_code}' --max-time 5 \
    --resolve web.bench.test:443:127.0.0.1 https://web.bench.test/)" = 200 ]
}
