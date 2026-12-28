#!/usr/bin/env python3
"""Le port d'administration n'existe que sur le réseau local, sans aucun pare-feu.

    dsm01 : adresses privées et publiques, IPv4 et IPv6, et un pont de conteneurs
    pc : sur le réseau local ; net : un inconnu d'Internet ; cont : un conteneur

    sudo python3 it-acces.py CHEMIN/ruche

Quatre espaces réseau, tout est retiré à la fin. Demande iproute2.
"""

import os
import shutil
import subprocess
import sys
import tempfile
import time

RUCHE = os.path.abspath(sys.argv[1])
DOSSIER = tempfile.mkdtemp(prefix="it-acces-")
P = "rcad-"  # préfixe de nos espaces réseau
PHRASE = "quatre mots sans rapport"
SOCKET = f"{DOSSIER}/dsm01/api.sock"
IPV6 = os.path.exists("/proc/net/if_inet6")
# Lit ce que le port répond à une demande TLS de Ruche, ou pourquoi il est fermé.
SONDE = """
import socket, ssl, sys
try:
    s = socket.create_connection((sys.argv[1], 30000), timeout=5)
except OSError as e:
    print("ferme" if isinstance(e, ConnectionRefusedError) else "injoignable"); sys.exit()
c = ssl.create_default_context(); c.check_hostname = False; c.verify_mode = ssl.CERT_NONE
c.set_alpn_protocols(["ruche-admin/1"])
vu, sortie = ssl.MemoryBIO(), ssl.MemoryBIO()
try: c.wrap_bio(vu, sortie).do_handshake()
except ssl.SSLWantReadError: pass
try:
    s.sendall(sortie.read())
    print("parle" if s.recv(100) else "muet")
except OSError: print("muet")
"""


def sh(cmd, code=0, **k):
    r = subprocess.run(cmd, shell=isinstance(cmd, str), capture_output=True, text=True, check=False, **k)
    assert code is None or r.returncode == code, f"{cmd} : code {r.returncode}\n{r.stdout}{r.stderr}"
    return r.stdout


def dans(ns, cmd, **k):
    if isinstance(cmd, str):
        return sh(f"ip netns exec {P}{ns} {cmd}", **k)
    return sh(["ip", "netns", "exec", P + ns, *cmd], **k)


def familles(*adresses):
    """Ces adresses, sans les IPv6 si le noyau n'en a pas."""
    return [a for a in adresses if IPV6 or ":" not in a]


def brancher(ns, carte, *adresses):
    """Relie `ns` à cette carte de dsm01, ou à ce pont s'il existe."""
    if carte == "conteneurs":
        sh(f"ip link add eth0 netns {P}{ns} type veth peer name p-{ns} netns {P}dsm01")
        dans("dsm01", f"ip link set p-{ns} master {carte} up")
    else:
        sh(f"ip link add eth0 netns {P}{ns} type veth peer name {carte} netns {P}dsm01")
    for a in familles(*adresses):
        dans(ns, f"ip addr add {a} dev eth0 {'nodad' if ':' in a else ''}")
    dans(ns, "ip link set eth0 up")


def reseau():
    for ns in ["dsm01", "pc", "net", "cont"]:
        sh(f"ip netns add {P}{ns}")
        dans(ns, "ip link set lo up")
    # Un pont d'un autre moteur, au nom inconnu de Ruche.
    dans("dsm01", "ip link add conteneurs type bridge")
    brancher("pc", "lan", "192.168.50.30/24", "fd50::30/64")
    brancher("net", "wan", "203.0.113.66/24", "2001:db8::66/64")
    brancher("cont", "conteneurs", "10.88.3.5/24", "fd88::5/64")
    for carte, *adresses in [
        ("lan", "192.168.50.20/24", "fd50::20/64"),
        ("wan", "203.0.113.10/24", "2001:db8::20/64"),
        ("conteneurs", "10.88.3.1/24", "fd88::1/64"),
    ]:
        dans("dsm01", f"ip link set {carte} up")
        for a in familles(*adresses):
            dans("dsm01", f"ip addr add {a} dev {carte} {'nodad' if ':' in a else ''}")
    # Le pire cas : une box ou un hébergeur qui mène l'inconnu à l'adresse privée.
    for ns, v4, v6 in [("net", "203.0.113.10", "2001:db8::20"), ("cont", "10.88.3.1", "fd88::1")]:
        dans(ns, f"ip route add default via {v4}")
        if IPV6:
            dans(ns, f"ip -6 route add default via {v6}")


def attendre(quoi, f, delai=20):
    debut = time.time()
    while not f():
        assert time.time() - debut < delai, f"jamais : {quoi}"
        time.sleep(0.2)


def ecoutes():
    lignes = dans("dsm01", "ss -Hltn sport = :30000").splitlines()
    return sorted(ligne.split()[3] for ligne in lignes)


def sonde(ns, adresse):
    return dans(ns, ["python3", "-c", SONDE, adresse]).strip()


def appliquer(texte):
    f = f"{DOSSIER}/o.toml"
    with open(f, "w", encoding="utf-8") as o:
        o.write('api = "ruche/v1"\nnamespace = "plateforme"\n' + texte)
    sh([RUCHE, "--socket", SOCKET, "apply", "-f", f])


def dire(x):
    print(f"✓ {x}", flush=True)


def essais(parts):
    env = {**os.environ, "HOME": DOSSIER, "XDG_RUNTIME_DIR": f"{DOSSIER}/run"}
    env.pop("XDG_CONFIG_HOME", None)
    os.mkdir(f"{DOSSIER}/run", 0o700)
    cle = sh([RUCHE, "cle", "creer"], env=env, input=PHRASE).strip()
    sh([RUCHE, "cle", "ouvrir"], env=env, input=PHRASE)
    time.sleep(1)
    assert ecoutes() == [], ecoutes()
    dire("aucune clé déclarée : aucun port")

    appliquer(f'kind = "personne"\nname = "romeo"\ncles = ["{cle}"]\n')
    appliquer('kind = "droit"\nname = "romeo"\npersonne = "romeo"\ndroits = ["admin"]\n')
    voulues = ["192.168.50.20:30000"] + ["[fd50::20]:30000"] * IPV6
    attendre("écoute", lambda: ecoutes() == voulues)
    dire("écoute sur les seules adresses du réseau local, IPv4 et IPv6")

    for a in familles("203.0.113.10", "2001:db8::20"):
        assert sonde("net", a) == "ferme", a
    dire("depuis Internet, adresse publique : port fermé")
    for a in familles("192.168.50.20", "fd50::20"):
        assert sonde("net", a) == "muet", a
    dire("depuis Internet, mené jusqu'à l'adresse privée : coupé sans un mot")
    for a in familles("10.88.3.1", "fd88::1"):
        assert sonde("cont", a) == "ferme", a
    for a in familles("192.168.50.20", "fd50::20"):
        assert sonde("cont", a) == "muet", a
    dire("depuis un conteneur : refusé")
    for a in familles("192.168.50.20", "fd50::20"):
        assert sonde("pc", a) == "parle", a

    # La carte seule suffit : le pc n'a pas à connaître l'adresse.
    carte = sh([RUCHE, "--socket", SOCKET, "node", "carte"]).strip()
    dans("pc", [RUCHE, "cible", "add", "dsm01", carte], env=env)
    dans("pc", [RUCHE, "--sur", "dsm01", "unlock"], env=env, input="\n".join(parts[:2]))
    assert "romeo" in dans("pc", [RUCHE, "--sur", "dsm01", "get", "personne"], env=env)
    if IPV6:
        dans("pc", [RUCHE, "cible", "add", "six", carte, "--adresse", "fd50::20"], env=env)
        dans("pc", [RUCHE, "--sur", "six", "status"], env=env)
    dire("depuis le pc : déverrouillé et administré avec la carte seule, en IPv4 et en IPv6")

    dans("dsm01", "ip addr del 192.168.50.20/24 dev lan")
    dans("dsm01", "ip addr add 192.168.50.21/24 dev lan")
    attendre("nouvelle adresse", lambda: ecoutes() == ["192.168.50.21:30000", *voulues[1:]])
    dire("adresse changée par la box : le port suit")
    appliquer('kind = "personne"\nname = "romeo"\nuid = 1000\n')
    attendre("port fermé", lambda: ecoutes() == [])
    dire("dernière clé retirée : plus de port")


demon = None
try:
    reseau()
    init = sh([RUCHE, "init", "--data", f"{DOSSIER}/dsm01"]).splitlines()
    parts = [ligne.split(" : ")[1] for ligne in init if ligne.startswith("  part ")]
    with open(f"{DOSSIER}/journal", "w", encoding="utf-8") as journal:
        demon = subprocess.Popen(
            ["ip", "netns", "exec", P + "dsm01", RUCHE, "--socket", SOCKET, "server",
             "--sans-conteneurs", "--data", f"{DOSSIER}/dsm01"], stdout=journal, stderr=journal)
    attendre("démarrage", lambda: os.path.exists(SOCKET))
    essais(parts)
except BaseException:
    if os.path.exists(f"{DOSSIER}/journal"):
        print(open(f"{DOSSIER}/journal", encoding="utf-8").read())
    raise
finally:
    if demon:
        demon.kill()
        demon.wait()
    for ns in ["dsm01", "pc", "net", "cont"]:
        sh(f"ip netns del {P}{ns}", code=None)
    shutil.rmtree(DOSSIER, ignore_errors=True)
print("Tout est passé." if IPV6 else "Tout est passé, SANS IPv6 : ce noyau n'en a pas.")
