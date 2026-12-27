#!/usr/bin/env python3
"""Relie trois vrais démons Ruche à travers une box et un faux Internet, sur une seule machine.

    maison : dsm01 et pc, derrière une box qui n'ouvre AUCUN port
    ailleurs : ionos, un serveur loué avec une adresse publique

    sudo python3 it-cluster.py CHEMIN/ruche

Cinq espaces réseau, sans conteneurs ; tout est retiré à la fin.
Demande iproute2, nftables, et ansible-playbook pour la dernière partie (sautée s'il manque).
"""

import json
import os
import shutil
import signal
import subprocess
import sys
import tempfile
import time

RUCHE = os.path.abspath(sys.argv[1])
DEPOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
DOSSIER = tempfile.mkdtemp(prefix="it-cluster-")
P = "rcit-"  # préfixe de nos espaces réseau
ADRESSES = {"dsm01": "192.168.50.20", "pc": "192.168.50.30", "ionos": "203.0.113.10"}
demons = {}
# Élection en 3 s au lieu de 15, retour du maître en 1 min au lieu de 5.
os.environ["RUCHE_TEST_ELECTION"] = "3000"


def sh(cmd, code=0, entree=None):
    r = subprocess.run(cmd, shell=True, input=entree, capture_output=True, text=True, check=False)
    assert code is None or r.returncode == code, f"{cmd} : code {r.returncode}\n{r.stdout}{r.stderr}"
    return r.stdout + r.stderr


def dans(ns, cmd, **k):
    return sh(f"ip netns exec {P}{ns} {cmd}", **k)


def reseau():
    for ns in ["net", "box", *ADRESSES]:
        sh(f"ip netns add {P}{ns}")
        dans(ns, "ip link set lo up")
    for pont, ns in [("internet", "net"), ("maison", "box")]:
        dans(ns, f"ip link add {pont} type bridge")
        dans(ns, f"ip link set {pont} up")

    def brancher(ns, carte, adresse, chez, pont):
        sh(f"ip link add {carte} netns {P}{ns} type veth peer name p-{ns} netns {P}{chez}")
        dans(chez, f"ip link set p-{ns} master {pont} up")
        dans(ns, f"ip addr add {adresse}/24 dev {carte}")
        dans(ns, f"ip link set {carte} up")

    brancher("ionos", "eth0", ADRESSES["ionos"], "net", "internet")
    brancher("box", "wan", "203.0.113.2", "net", "internet")
    for m in ["dsm01", "pc"]:
        brancher(m, "eth0", ADRESSES[m], "box", "maison")
        dans(m, "ip route add default via 192.168.50.1")
    dans("box", "ip addr add 192.168.50.1/24 dev maison")
    dans("box", "sysctl -qw net.ipv4.ip_forward=1")
    # Comme une box : la maison sort, personne n'entre.
    dans("box", "nft -f -", entree="""
        table ip box {
          chain sortie { type nat hook postrouting priority 100; oifname "wan" masquerade; }
          chain passage { type filter hook forward priority 0; policy drop;
            iifname "maison" accept; ct state established,related accept; }
        }""")


def commande(m):
    return [RUCHE, "--socket", f"{DOSSIER}/{m}/api.sock"]


def ruche(m, *args, code=0):
    r = subprocess.run([*commande(m), *args], capture_output=True, text=True, check=False)
    assert code is None or r.returncode == code, f"{m} : ruche {' '.join(args)}\n{r.stdout}{r.stderr}"
    return r.stdout


def demarrer(m):
    d = f"{DOSSIER}/{m}"
    if not os.path.exists(d):
        sh(f"{RUCHE} init --data {d}")
    if os.path.exists(f"{d}/api.sock"):
        os.unlink(f"{d}/api.sock")
    # Son propre nom d'hôte, comme sur une vraie machine.
    lancer = f"hostname {m}; exec {' '.join(commande(m))} server --sans-conteneurs --https 0.0.0.0:443 --data {d}"
    with open(f"{d}.log", "a", encoding="utf-8") as journal:
        demons[m] = subprocess.Popen(
            ["ip", "netns", "exec", P + m, "unshare", "--uts", "sh", "-c", lancer],
            stdout=journal, stderr=journal)
    attendre(f"{m} démarre", lambda: ruche(m, "status", code=None))


def tuer(m):
    demons[m].send_signal(signal.SIGKILL)
    demons.pop(m).wait()


def attendre(quoi, f, delai=30):
    debut = time.time()
    while not f():
        assert time.time() - debut < delai, f"jamais : {quoi}"
        time.sleep(0.1)
    return time.time() - debut


def presentes(m):
    noeuds = json.loads(ruche(m, "node", "--json"))["noeuds"]
    return sorted(n["nom"] for n in noeuds if n["presente"])


def voit(m, *noms, delai=30):
    return attendre(f"{m} voit {noms}", lambda: presentes(m) == sorted(noms), delai)


def maitre(m):
    noeuds = json.loads(ruche(m, "node", "--json"))["noeuds"]
    return next((n["nom"] for n in noeuds if n["maitre"]), None)


def mene(nom, delai=30):
    """Attend que toutes les machines allumées aient ce maître."""
    return max(attendre(f"{m} suit {nom}", lambda m=m: maitre(m) == nom, delai) for m in demons)


def connexions(m, port):
    """Connexions établies de `m` vers ce port d'une autre machine."""
    lignes = dans(m, f"ss -Htn state established dport = :{port}")
    return len(lignes.splitlines())


def dire(x):
    print(f"✓ {x}", flush=True)


def relier():
    carte = ruche("dsm01", "node", "carte").strip()
    for m in ["pc", "ionos"]:
        temoin = ["--temoin"] if m == "ionos" else []
        ruche("dsm01", "node", "add", m, ruche(m, "node", "carte").strip(), *temoin)
        ruche(m, "join", carte)
    for m in ADRESSES:
        voit(m, *ADRESSES)
    # Les liens se rouvrent une fois, une seconde environ, juste après l'inscription.
    entrants = lambda: dans("ionos", "ss -Htn state established sport = :443").count("203.0.113.2:")
    attendre("un lien par machine derrière la box", lambda: entrants() == 2)
    votes = '"copie": "vote"'
    for m in ADRESSES:
        attendre(f"{m} vote", lambda m=m: ruche(m, "node", "--json").count(votes) == 3)
    mene("dsm01")
    dire("trois machines reliées, sans aucun port ouvert sur la box")
    print(ruche("dsm01", "node"))


def inconnu_dehors():
    # Depuis Internet, rien ne mène à la maison ; ionos refuse sans clé inscrite.
    dans("net", "ip addr add 203.0.113.66/24 dev internet")
    essai = "timeout 5 openssl s_client -alpn ruche-noeud/1 -tls1_3 -connect"
    vu = dans("net", f"sh -c 'sleep 2 | {essai} 203.0.113.10:443 2>&1'", code=None)
    assert "alert" in vu and "certificate required" in vu, vu
    assert "alert" not in dans("net", f"{essai} 203.0.113.2:443 </dev/null", code=None)
    voit("ionos", *ADRESSES)
    dire("un inconnu qui a l'adresse, le port et le protocole est refusé")


def coupure():
    dans("box", "ip link set wan down")
    voit("ionos", "ionos")
    voit("dsm01", "dsm01", "pc")
    voit("pc", "dsm01", "pc")
    time.sleep(5)
    dans("box", "ip link set wan up")
    t = max(voit(m, *ADRESSES, delai=70) for m in ADRESSES)
    mene("dsm01")
    dire(f"box coupée puis rétablie : la maison reste reliée, ionos revient en {t:.0f} s")


def arret_brutal():
    tuer("dsm01")
    voit("pc", "ionos", "pc")
    t = mene("pc")
    dire(f"dsm01 perdu : pc est maître en {t:.0f} s")
    demarrer("dsm01")
    t = max(voit(m, *ADRESSES, delai=70) for m in ADRESSES)
    dire(f"dsm01 relancé : tout est relié en {t:.0f} s")
    mene("pc")
    mene("dsm01", delai=90)
    dire("dsm01, de nouveau stable, reprend son rôle de maître")


def port_reserve():
    ruche("dsm01", "node", "port", "ionos", "30001")
    attendre("port appris", lambda: "203.0.113.10:30001" in ruche("pc", "node", "--json"))
    attendre("30001 ouvert", lambda: "30001" in dans("ionos", "ss -Hltn"))
    # Sites saturés : plus rien n'entre par le 443.
    dans("ionos", "nft add table ip mur")
    dans("ionos", "nft 'add chain ip mur entree { type filter hook input priority 0; }'")
    dans("ionos", "nft add rule ip mur entree tcp dport 443 drop")
    voit("ionos", "ionos", delai=40)
    for m in ADRESSES:
        voit(m, *ADRESSES, delai=70)
    assert connexions("pc", 30001) and connexions("dsm01", 30001)
    dans("ionos", "nft delete table ip mur")
    ruche("dsm01", "node", "port", "ionos", "443")
    for m in ADRESSES:
        voit(m, *ADRESSES, delai=70)
    dire("port réservé : le lien passe par 30001 quand le 443 est bouché")


def ansible():
    if not shutil.which("ansible-playbook"):
        print("- ansible-playbook absent : partie sautée", flush=True)
        return
    for m in ["pc", "ionos"]:
        ruche("dsm01", "node", "evict", m)
        attendre(f"{m} seule", lambda m=m: "seule" in ruche(m, "node"))
    inventaire = {"ruche": {"vars": {"ruche_maitre": "dsm01", "ansible_connection": "local", "ansible_become": False},
                            "hosts": {m: {"ruche_commande": " ".join(commande(m))} for m in ADRESSES}}}
    inventaire["ruche"]["hosts"]["ionos"]["ruche_temoin"] = True
    chemin = f"{DOSSIER}/inventaire.json"

    def jouer(*plus):
        with open(chemin, "w", encoding="utf-8") as f:
            json.dump(inventaire, f)
        return sh(" ".join(["ansible-playbook", "-i", chemin, f"{DEPOT}/deploy/ansible/relier.yml", *plus]))

    jouer()
    for m in ADRESSES:
        voit(m, *ADRESSES)
    r = jouer()
    assert "changed=0" in r and "changed=1" not in r, r
    dire("Ansible relie les trois machines ; relancé, il ne change rien")


def ranger():
    for d in demons.values():
        d.kill()
        d.wait()
    for ns in ["net", "box", *ADRESSES]:
        subprocess.run(["ip", "netns", "del", P + ns], check=False, capture_output=True)
    shutil.rmtree(DOSSIER, ignore_errors=True)


try:
    reseau()
    for machine in ADRESSES:
        demarrer(machine)
    relier()
    inconnu_dehors()
    coupure()
    arret_brutal()
    port_reserve()
    ansible()
    print("Tout est bon.")
except BaseException:
    for machine in ADRESSES:
        if os.path.exists(f"{DOSSIER}/{machine}.log"):
            print(f"--- journal de {machine}\n" + sh(f"tail -n 25 {DOSSIER}/{machine}.log"))
    raise
finally:
    ranger()
