#!/bin/sh
# Installe Ruche sur cette machine, ou le met à jour :
#
#   curl -fsSL https://github.com/sicDANGBE/ruche/releases/latest/download/install.sh | sudo sh
#
# Options de `ruche install`, après `-s --` :
#
#   curl -fsSL … | sudo sh -s -- --taille 40G
#
# Ce script télécharge le binaire, compare son empreinte, puis lance
# `ruche install`, qui fait tout le reste.
#
# RUCHE_VERSION=v0.1.0 : cette version au lieu de la dernière (après sudo :
# `| sudo RUCHE_VERSION=v0.1.0 sh`).
set -eu

fail() {
  echo "erreur : $1" >&2
  exit 1
}

# Tout est dans une fonction : un téléchargement coupé n'exécute rien.
main() {
  [ "$(uname -s)" = Linux ] || fail "Ruche ne tourne que sous Linux"
  case $(uname -m) in
    x86_64 | aarch64) arch=$(uname -m) ;;
    *) fail "architecture $(uname -m) : Ruche n'existe que pour x86_64 et aarch64" ;;
  esac
  [ "$(id -u)" = 0 ] || fail "il faut être root : relancez avec « | sudo sh »"
  command -v curl >/dev/null || fail "il manque la commande curl"
  command -v sha256sum >/dev/null || fail "il manque la commande sha256sum"

  base=${RUCHE_URL:-https://github.com/sicDANGBE/ruche/releases}
  if [ -n "${RUCHE_VERSION:-}" ]; then
    from=$base/download/$RUCHE_VERSION
  else
    from=$base/latest/download
  fi

  # Pas dans /tmp, souvent monté sans droit d'exécution.
  mkdir -p /usr/local/bin
  dir=$(mktemp -d /usr/local/bin/.ruche-install.XXXXXX)
  trap 'rm -rf "$dir"' EXIT
  trap 'exit 130' INT TERM
  echo "Téléchargement de Ruche ($arch)…"
  for f in "ruche-$arch" SHA256SUMS; do
    curl -fsSL --retry 3 -o "$dir/$f" "$from/$f" || fail "téléchargement impossible : $from/$f"
  done
  (cd "$dir" && grep " ruche-$arch\$" SHA256SUMS | sha256sum -c --status) \
    || fail "l'empreinte du binaire ne correspond pas : rien n'a été installé"
  chmod 0755 "$dir/ruche-$arch"

  # `exec` : le sudo d'Ubuntu 25.10 et suivants (sudo-rs) ne réveille que le processus
  # qu'il a lancé. Plus bas dans l'arbre, `ruche install` resterait figé à sa première
  # question. Le dossier est donc effacé par un témoin, une fois ce processus terminé.
  (
    trap '' HUP INT TERM TTIN TTOU
    while kill -0 $$ 2>/dev/null; do sleep 1; done
    rm -rf "$dir"
  ) </dev/null >/dev/null 2>&1 &
  trap - EXIT INT TERM

  # L'entrée standard est ce script : les questions passent par le terminal.
  if [ -t 1 ] && (: </dev/tty) 2>/dev/null; then
    exec "$dir/ruche-$arch" install "$@" </dev/tty
  else
    exec "$dir/ruche-$arch" install "$@"
  fi
}

main "$@"
