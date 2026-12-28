#!/usr/bin/env python3
"""Relie trois vrais démons Ruche à travers une box et un faux Internet, sur une seule machine.

    maison : dsm01 et pc, derrière une box qui n'ouvre AUCUN port
    ailleurs : ionos, un serveur loué avec une adresse publique

    sudo python3 it-cluster.py CHEMIN/ruche [CHEMIN/ruche-plus-recent]

Le second programme, même code et numéro plus grand, sert à l'essai de mise à jour du
cluster ; sans lui, cette partie est sautée.

Cinq espaces réseau, sans conteneurs ; tout est retiré à la fin.
Demande iproute2, nftables, et ansible-playbook pour la dernière partie (sautée s'il manque).
"""

import json
import os
import re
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
# Répartiteur de charge réduit à une demande : en-tête PROXY v2, puis HTTP.
REPARTITEUR = r"""
import socket, sys
s = socket.create_connection((sys.argv[1], 80), 5)
s.sendall(bytes.fromhex("0d0a0d0a000d0a515549540a2111000c" + "c6336407" + "cb00710a" + "9c400050"))
s.sendall(f"GET / HTTP/1.0\r\nHost: {sys.argv[2]}\r\n\r\n".encode())
r = b"".join(iter(lambda: s.recv(4096), b"")).decode()
tete, _, corps = r.partition("\r\n\r\n")
print(corps, tete.split()[1] if tete else "000", end="")
"""
demons = {}
parts = {}
serveurs = []
# Celles dont les visiteurs passent par `ruche-entree`, à part ; le PC sert lui-même.
ENTREES = ["dsm01", "ionos"]
COMPTE = "ruche-entree"
compte_cree = False
# Élection en 3 s au lieu de 15, retour du maître en 1 min au lieu de 5.
os.environ["RUCHE_TEST_ELECTION"] = "3000"
# Sans conteneurs, ce qui répond à la place de chaque service : voir `sites`.
SITES = {"photos": "dsm01", "blog": "pc", "vitrine": "ionos"}
os.environ["RUCHE_TEST_AMONTS"] = ",".join(
    [*(f"maison/{s}=127.0.0.1" for s in SITES), "atelier/forge=127.0.0.1"])
# Un tour de contrôle toutes les 3 s au lieu de 5 min.
os.environ["RUCHE_TEST_RONDE"] = "3"
# Ce que reçoit le téléphone : l'adresse demandée, puis le message.
TELEPHONE = """
import http.server, json, ssl, sys
class R(http.server.BaseHTTPRequestHandler):
    def do_POST(self):
        corps = self.rfile.read(int(self.headers["Content-Length"])).decode()
        print(json.dumps({"chemin": self.path, "priorite": self.headers["Priority"], "corps": corps}), flush=True)
        self.send_response(204 if self.path == "/jeton-secret" else 404)
        self.end_headers()
    def log_message(self, *a):
        pass
s = http.server.ThreadingHTTPServer(("0.0.0.0", 8443), R)
c = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
c.load_cert_chain(sys.argv[1], sys.argv[2])
s.socket = c.wrap_socket(s.socket, server_side=True)
s.serve_forever()
"""
SERVEUR = """
import http.server, sys
class R(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        corps = f"{sys.argv[1]} pour {self.headers['X-Forwarded-For']}".encode()
        self.send_response(200)
        self.send_header("Content-Length", str(len(corps)))
        self.end_headers()
        self.wfile.write(corps)
    def log_message(self, *a):
        pass
http.server.ThreadingHTTPServer(("127.0.0.1", 8080), R).serve_forever()
"""


def sh(cmd, code=0, entree=None):
    r = subprocess.run(cmd, shell=True, input=entree, capture_output=True, text=True, check=False)
    assert code is None or r.returncode == code, f"{cmd} : code {r.returncode}\n{r.stdout}{r.stderr}"
    return r.stdout + r.stderr


def dans(ns, cmd, **k):
    return sh(f"ip netns exec {P}{ns} {cmd}", **k)


def nommer(adresse):
    """Tous les sites mènent à cette adresse, vu des trois machines."""
    for m in ADRESSES:
        os.makedirs(f"/etc/netns/{P}{m}", exist_ok=True)
        with open(f"/etc/netns/{P}{m}/hosts", "w", encoding="utf-8") as f:
            f.write("127.0.0.1 localhost\n203.0.113.20 ntfy.example.org\n" + "".join(f"{adresse} {s}.example.org\n" for s in [*SITES, "photos-tls"]))


def reseau():
    nommer(ADRESSES["ionos"])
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


def separer():
    """Lance l'entrée de chaque machine de ENTREES, sous son compte, une fois pour toutes."""
    global compte_cree
    if "id=" not in sh(f"id {COMPTE}", code=None):
        sh(f"useradd --system --no-create-home --shell /usr/sbin/nologin {COMPTE}")
        compte_cree = True
    os.chmod(DOSSIER, 0o711)
    shutil.copy(RUCHE, f"{DOSSIER}/ruche")
    for m in ENTREES:
        dans(m, "sysctl -qw net.ipv4.ip_unprivileged_port_start=0")
        with open(f"{DOSSIER}/entree-{m}.log", "a", encoding="utf-8") as journal:
            serveurs.append(subprocess.Popen(
                ["ip", "netns", "exec", P + m, "setpriv", f"--reuid={COMPTE}", f"--regid={COMPTE}", "--clear-groups",
                 f"{DOSSIER}/ruche", "__entree", f"{DOSSIER}/entree-{m}.sock"],
                stdout=journal, stderr=journal))


def demarrer(m):
    d = f"{DOSSIER}/{m}"
    if not os.path.exists(d):
        parts[m] = re.findall(r"RUCHE1-\S+", sh(f"{RUCHE} init --data {d}"))
    if os.path.exists(f"{d}/api.sock"):
        os.unlink(f"{d}/api.sock")
    # Son propre nom d'hôte, comme sur une vraie machine.
    programme = VERSIONS.get(m, RUCHE)
    ordre = ' '.join([programme, *commande(m)[1:]])
    lancer = f"hostname {m}; exec {ordre} server --sans-conteneurs --https 0.0.0.0:443 --acme-annuaire https://127.0.0.1:9/dir --data {d}"
    env = {**os.environ, "RUCHE_TEST_MAJ": f"{DOSSIER}/{m}-maj.sh"}
    if m in ENTREES:
        env["RUCHE_ENTREE"] = f"{DOSSIER}/entree-{m}.sock"
    with open(f"{d}.log", "a", encoding="utf-8") as journal:
        demons[m] = subprocess.Popen(
            ["ip", "netns", "exec", P + m, "unshare", "--uts", "sh", "-c", lancer],
            stdout=journal, stderr=journal, env=env)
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


TETE = 'api = "ruche/v1"\nkind = "{}"\nname = "{}"\nnamespace = "{}"\n'


def espace(nom):
    return (TETE.format("namespace", nom, "plateforme")
            + 'registres = ["docker.io"]\ndomaines = ["example.org"]\nports_tcp = 2\n[images]\nniveau = "compat"\n')


def service(nom, ou, m=None):
    return TETE.format("service", nom, ou) + (f'node = "{m}"\n' if m else "") + f"""ports = [8080]
[image]
ref = "docker.io/x/y@sha256:{"0" * 64}"
[resources]
cpu = "1"
memory = "64Mi"
[probe]
tcp = true
port = 8080
"""


def porte(nom, ou, vers=None):
    """Un site en clair, ou un port `tls` vers le service `vers`."""
    ecoute = 'type = "tls"\nsources = ["10.0.0.0/8"]' if vers else 'type = "https"\nchemin = "/"\nhttp = "clair"'
    return TETE.format("porte", nom, ou) + f"""[ecoute]
{ecoute}
hote = "{nom}.example.org"
[vers]
service = "{vers or nom}"
port = 8080
"""


def appliquer(m, *objets):
    for o in objets:
        with open(f"{DOSSIER}/objet.toml", "w", encoding="utf-8") as f:
            f.write(o)
        ruche(m, "apply", "-f", f"{DOSSIER}/objet.toml")


def ouvert(m, port):
    return f":{port} " in dans(m, "ss -Hltn")


def chacune_les_siens():
    """dsm01 et le PC ont déjà leurs services, et le même port pour l'un d'eux."""
    for m, ou, nom in [("dsm01", "maison", "photos"), ("pc", "atelier", "forge")]:
        sh(" ".join([*commande(m), "unlock"]), entree=f"{parts[m][0]}\n{parts[m][2]}\n")
        socle = TETE.format("policy", "socle", "plateforme") + "hsts = false\n"
        appliquer(m, socle, espace(ou), service(nom, ou), porte(nom, ou), porte(f"{nom}-tls", ou, nom))
        attendre(f"30010 ouvert sur {m}", lambda: ouvert(m, 30010))


def relier():
    chacune_les_siens()
    carte = ruche("dsm01", "node", "carte").strip()
    for m in ["pc", "ionos"]:
        temoin = ["--temoin"] if m == "ionos" else []
        ruche("dsm01", "node", "add", m, ruche(m, "node", "carte").strip(), *temoin)
        if m == "pc":
            refus = subprocess.run([*commande(m), "join", carte], capture_output=True, text=True, check=False)
            assert refus.returncode and "30010" in refus.stderr, refus
            # Le remède affiché ; en attendant, rien n'a changé.
            assert ouvert(m, 30010)
            ruche(m, "delete", "porte", "forge-tls", "-n", "atelier")
            appliquer(m, porte("forge-prive", "atelier", "forge"))
            attendre("un autre port", lambda: ouvert("pc", 30011))
        dit = ruche(m, "join", carte)
        assert m != "pc" or "1 service" in dit, dit
    dire("le PC arrive avec son service ; un port pris des deux côtés est refusé, puis changé")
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
    essai = "timeout 5 openssl s_client -alpn ruche-noeud/1 -tls1_3 -connect"
    vu = dans("net", f"sh -c 'sleep 2 | {essai} 203.0.113.10:443 2>&1'", code=None)
    assert "alert" in vu and "certificate required" in vu, vu
    assert "alert" not in dans("net", f"{essai} 203.0.113.2:443 </dev/null", code=None)
    voit("ionos", *ADRESSES)
    dire("un inconnu qui a l'adresse, le port et le protocole est refusé")


def demander(ns, entree, site):
    """Ce que répond `site` à un visiteur de `ns`, entré par l'adresse `entree`."""
    curl = f"curl -s -m 5 -w ' %{{http_code}}' --resolve {site}.example.org:80:{entree}"
    return dans(ns, f"{curl} http://{site}.example.org/", code=None)


def repartir(ns, entree, site):
    """Comme `demander`, amené par un répartiteur pour 198.51.100.7."""
    return dans(ns, f"{sys.executable} -c '{REPARTITEUR}' {entree} {site}.example.org", code=None)


def sites():
    """Un site par machine, demandé par chacune des trois entrées."""
    for m in ADRESSES:
        serveurs.append(subprocess.Popen(["ip", "netns", "exec", P + m, sys.executable, "-c", SERVEUR, m]))
    for site, m in SITES.items():
        appliquer("dsm01", service(site, "maison", m), porte(site, "maison"))
    # De dehors, seule ionos est joignable ; à la maison, les trois.
    dans("net", "ip addr add 203.0.113.66/24 dev internet")
    for ns, entrees, visiteur in [("net", ["ionos"], "203.0.113.66"), ("box", ADRESSES, None)]:
        for e in entrees:
            for site, m in [*SITES.items(), ("forge", "pc")]:
                ici = visiteur or ("203.0.113.2" if e == "ionos" else "192.168.50.1")
                attendu = f"{m} pour {ici} 200"
                attendre(f"{site} par {e}", lambda: demander(ns, ADRESSES[e], site) == attendu)
    # Une porte `tls` garde son port, ouvert partout.
    for m in ADRESSES:
        attendre(f"ports des deux portes sur {m}", lambda m=m: ouvert(m, 30010) and ouvert(m, 30011))
    dire("chaque site répond par chaque entrée, dsm01 et le PC restant cachés derrière la box")
    # Cachée, ionos ne sert plus Internet, mais reste reliée.
    ruche("dsm01", "node", "entree", "ionos", "non")
    attendre("ionos cachée", lambda: demander("net", ADRESSES["ionos"], "vitrine").endswith("000"))
    voit("ionos", *ADRESSES)
    ruche("dsm01", "node", "entree", "ionos", "oui")
    attendre("ionos exposée", lambda: demander("net", ADRESSES["ionos"], "vitrine").endswith("200"))
    # Un répartiteur dit qui il amène.
    ruche("dsm01", "node", "entree", "ionos", "oui", "--repartiteur", "203.0.113.66")
    attendu = "dsm01 pour 198.51.100.7 200"
    attendre("répartiteur", lambda: repartir("net", ADRESSES["ionos"], "photos") == attendu)
    assert demander("net", ADRESSES["ionos"], "photos").endswith("000")
    ruche("dsm01", "node", "entree", "ionos", "oui")
    attendre("ionos sans répartiteur", lambda: demander("net", ADRESSES["ionos"], "photos").endswith("200"))
    dire("une machine cachée ne sert plus Internet ; un répartiteur déclaré donne le visiteur")


def sante():
    """Les pannes et les sites, vus d'une seule machine."""
    def essai(m, *args):
        cmd = ["ip", "netns", "exec", P + m, *commande(m), *args, "--cluster"]
        debut = time.time()
        r = subprocess.run([*cmd, "--json"], capture_output=True, text=True, check=False)
        print(f"-- {m} : ruche {' '.join(args)} --cluster : {time.time() - debut:.1f} s", flush=True)
        assert r.stdout, r.stderr
        return json.loads(r.stdout)

    vu = essai("dsm01", "doctor", "--data", f"{DOSSIER}/dsm01")["machines"]
    assert sorted(vu) == ["ionos", "pc"] and all(m["bilan"]["bien"] for m in vu.values()), vu
    assert not any(c["remede"] for m in vu.values() for c in m["bilan"]["constats"]), vu
    # Un témoin n'apprend qu'un mot des autres.
    vu = essai("ionos", "doctor", "--data", f"{DOSSIER}/ionos")["machines"]
    assert sorted(vu) == ["dsm01", "pc"] and all(list(m) == ["etat"] for m in vu.values()), vu
    print(dans("dsm01", f"{' '.join(commande('dsm01'))} doctor --cluster --data {DOSSIER}/dsm01", code=None))
    mesures = json.loads(ruche("dsm01", "monitor", "--json"))["machines"]
    assert sorted(m["nom"] for m in mesures if m["sante"]["memoire"][0] > 0) == ["ionos", "pc"], mesures

    # Verrouillée, une machine ne sert pas ses sites.
    sh(f"{' '.join(commande('dsm01'))} unlock", entree="\n".join(parts["dsm01"][:2]))
    codes = lambda r: sorted(c["code"] for c in r["constats"] if c["code"] in {"R1621", "W1622", "R1626", "R1627", "R1629"})
    r = essai("dsm01", "test", "reseau")
    assert codes(r) == [] and any("depuis ionos" in b for _, b in r["bien"]), r
    # La box n'ouvre rien : ionos le confirme, le PC ne prouverait rien.
    nommer("203.0.113.2")
    r = essai("dsm01", "test", "reseau")
    # `photos-tls` aussi : Let's Encrypt vérifie son nom par le port 443.
    assert codes(r) == ["R1629", "R1629"], r
    nommer(ADRESSES["ionos"])
    r = essai("ionos", "test", "reseau")
    assert codes(r) == [] and any("témoin" in n for _, n in r["non_vus"]), r
    tuer("pc")
    voit("dsm01", "dsm01", "ionos")
    vu = essai("dsm01", "doctor", "--data", f"{DOSSIER}/dsm01")["machines"]
    assert "erreur" in vu["pc"] and "bilan" in vu["ionos"], vu
    demarrer("pc")
    for m in ADRESSES:
        voit(m, *ADRESSES, delai=70)
    dire("doctor, test reseau et monitor voient les trois machines ; le témoin n'apprend qu'un mot")


def telephone():
    """Une autorité d'essai, que les démons acceptent en plus de celles du système."""
    d = f"{DOSSIER}/telephone"
    os.makedirs(d)
    sh(f"openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -days 2 -subj /CN=essai "
       f"-addext basicConstraints=critical,CA:TRUE -keyout {d}/ca.key -out {d}/ca.pem")
    sh(f"openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -days 2 -subj /CN=ntfy "
       f"-CA {d}/ca.pem -CAkey {d}/ca.key -addext basicConstraints=critical,CA:FALSE "
       f"-addext subjectAltName=DNS:ntfy.example.org -keyout {d}/cle.pem -out {d}/cert.pem")
    sh(f"cat /etc/ssl/certs/ca-certificates.crt {d}/ca.pem > {d}/toutes.pem")
    os.environ["SSL_CERT_FILE"] = f"{d}/toutes.pem"


def alerte():
    d = f"{DOSSIER}/telephone"
    dans("net", "ip addr add 203.0.113.20/24 dev internet")
    with open(f"{d}/recu", "w", encoding="utf-8") as f:
        serveurs.append(subprocess.Popen(
            ["ip", "netns", "exec", P + "net", "python3", "-c", TELEPHONE, f"{d}/cert.pem", f"{d}/cle.pem"], stdout=f))

    def recus():
        with open(f"{d}/recu", encoding="utf-8") as f:
            return [json.loads(l) for l in f]

    def regler(adresse, *args):
        return sh(f"{' '.join(commande('dsm01'))} alerte set {' '.join(args)}", entree=adresse, code=None)

    def recu(*mots):
        return any(all(m in r["corps"] for m in mots) for r in recus())

    dit = regler("http://ntfy.example.org/x")
    assert "commencer par https://" in dit, dit
    regler("https://ntfy.example.org:8443/mauvais")
    essai = lambda: sh(f"{' '.join(commande('dsm01'))} alerte essai", code=None)
    attendre("le téléphone refuse", lambda: "ntfy.example.org refuse cette adresse (404)" in essai())
    assert "mauvais" not in essai()
    dit = regler("https://ntfy.example.org:8443/jeton-secret")
    assert "ntfy.example.org (ntfy)" in dit and "jeton" not in dit, dit
    assert "✓" in essai()
    assert recu("dsm01", "essai de `ruche alerte`"), recus()

    tuer("pc")
    t = attendre("pc absent est annoncé", lambda: recu("pc est absent", "W1660"), 90)
    # Le téléphone est injoignable : le message attend.
    dans("net", "ip addr del 203.0.113.20/24 dev internet")
    demarrer("pc")
    voit("dsm01", *ADRESSES, delai=70)
    attendre("un message attend", lambda: "en attente" in ruche("dsm01", "alerte"), 60)
    dans("net", "ip addr add 203.0.113.20/24 dev internet")
    attendre("son retour est annoncé", lambda: recu("✓ réglé : pc est absent"), 60)

    # Verrouillé, l'alerte part quand même.
    tuer("dsm01")
    demarrer("dsm01")
    attendre("le verrou est annoncé", lambda: recu("✗ Ruche est verrouillé (R1611)"), 60)
    assert any(r["priorite"] == "high" for r in recus()), recus()
    sh(f"{' '.join(commande('dsm01'))} unlock", entree="\n".join(parts["dsm01"][:2]))
    attendre("le déverrouillage aussi", lambda: recu("✓ réglé : Ruche est verrouillé"), 60)

    ruche("dsm01", "alerte", "retirer")
    assert "Aucune alerte" in ruche("dsm01", "alerte")
    for ou in [f"{DOSSIER}/dsm01.log", *[os.path.join(a, x) for a, _, l in os.walk(f"{DOSSIER}/dsm01") for x in l if not x.endswith(".sock")]]:
        with open(ou, "rb") as f:
            assert b"jeton-secret" not in f.read(), f"l'adresse est dans {ou}"
    for m in ADRESSES:
        voit(m, *ADRESSES, delai=70)
    mene("dsm01", delai=90)
    for r in recus():
        print("--", r["corps"].replace("\n", "\n   "), flush=True)
    dire(f"alertes : pc absent annoncé en {t:.0f} s, son retour, le verrou ; l'adresse n'est écrite nulle part ailleurs")


def administrer():
    """De l'extérieur, par le 443 : l'entrée d'ionos, à part, passe la personne à `ruche`."""
    env = {**os.environ, "HOME": DOSSIER, "XDG_RUNTIME_DIR": f"{DOSSIER}/run"}
    env.pop("XDG_CONFIG_HOME", None)
    os.mkdir(f"{DOSSIER}/run", 0o700)

    def poste(*args, code=0):
        cmd = ["ip", "netns", "exec", P + "net", RUCHE, *args]
        r = subprocess.run(cmd, env=env, input="quatre mots sans rapport", capture_output=True, text=True, check=False)
        assert code is None or r.returncode == code, f"ruche {' '.join(args)}\n{r.stdout}{r.stderr}"
        return r.stdout + r.stderr

    cle = poste("cle", "creer").splitlines()
    cle = next(c for c in cle if c.startswith("ruche-cle1."))
    poste("cle", "ouvrir")
    tete = 'api = "ruche/v1"\nkind = "{}"\nname = "romeo"\nnamespace = "plateforme"\n'
    for o in [tete.format("personne") + f'cles = ["{cle}"]\n',
              tete.format("droit") + 'personne = "romeo"\ndroits = ["admin"]\n']:
        with open(f"{DOSSIER}/objet.toml", "w", encoding="utf-8") as f:
            f.write(o)
        ruche("dsm01", "apply", "-f", f"{DOSSIER}/objet.toml")
    carte = ruche("ionos", "node", "carte").strip()
    poste("cible", "add", "ionos", carte, "--adresse", "203.0.113.10:443")
    dehors = lambda: poste("--sur", "ionos", "status", code=None)
    assert "R1821" in dehors(), dehors()
    ruche("ionos", "admin", "exterieur", "oui")
    attendre("443 administré", lambda: "error" not in dehors())
    voit("ionos", *ADRESSES)
    assert demander("net", ADRESSES["ionos"], "vitrine").endswith("200")
    ruche("ionos", "admin", "exterieur", "non")
    attendre("443 refermé", lambda: "R1821" in dehors())
    dire("administrée de l'extérieur par le 443 seulement quand c'est demandé, à côté des sites")


def coupure():
    dans("box", "ip link set wan down")
    voit("ionos", "ionos")
    voit("dsm01", "dsm01", "pc")
    voit("pc", "dsm01", "pc")
    # Chaque côté sert ce qu'il a, et répond vite pour le reste.
    assert demander("net", ADRESSES["ionos"], "vitrine").endswith("200")
    debut = time.time()
    assert demander("net", ADRESSES["ionos"], "photos").endswith("502")
    assert time.time() - debut < 1
    assert demander("box", ADRESSES["pc"], "photos").startswith("dsm01 pour")
    time.sleep(5)
    dans("box", "ip link set wan up")
    t = max(voit(m, *ADRESSES, delai=70) for m in ADRESSES)
    mene("dsm01")
    attendre("photos de nouveau servi", lambda: demander("net", ADRESSES["ionos"], "photos").endswith("200"))
    dire(f"box coupée puis rétablie : la maison reste reliée, ionos revient en {t:.0f} s")


def arret_brutal():
    tuer("dsm01")
    voit("pc", "ionos", "pc")
    # Son entrée, à part, sert encore ses sites ; ceux des autres demandent `ruche`.
    assert demander("box", ADRESSES["dsm01"], "photos").endswith("200")
    assert demander("box", ADRESSES["pc"], "blog").endswith("200")
    t = mene("pc")
    dire(f"dsm01 perdu : pc est maître en {t:.0f} s, et le site de dsm01 répond toujours chez lui")
    demarrer("dsm01")
    t = max(voit(m, *ADRESSES, delai=70) for m in ADRESSES)
    for site, m in SITES.items():
        attendre(f"{site} par dsm01", lambda s=site, m=m: demander("box", ADRESSES["dsm01"], s).startswith(f"{m} pour"))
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
    # Sorti, le PC a retrouvé ses services ; le cluster garde les siens.
    assert "forge" in ruche("pc", "status")
    for quoi, nom in [("porte", "forge"), ("porte", "forge-prive"), ("service", "forge")]:
        ruche("pc", "delete", quoi, nom, "-n", "atelier")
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


VERSIONS = {}  # machine : programme qui y tourne


def publier(neuf, version, *, abime=False):
    """Une version signée par une clé d'essai, servie à la maison seulement."""
    d = f"{DOSSIER}/publie/download/v{version}"
    os.makedirs(d, exist_ok=True)
    cle = f"{DOSSIER}/cle"
    if not os.path.exists(cle):
        sh(f"ssh-keygen -q -t ed25519 -N '' -f {cle}")
    nom = f"ruche-{os.uname().machine}"
    shutil.copy(neuf, f"{d}/{nom}")
    ici = ".".join(sh(f"{RUCHE} --version").split()[1].split(".")[:2])
    sh(f"cd {d} && rm -f FICHE.sig && printf 'version {version}\\ndepuis {ici}\\n' > FICHE"
       f" && sha256sum {nom} >> FICHE && ssh-keygen -q -Y sign -f {cle} -n ruche-version FICHE")
    if abime:
        with open(f"{d}/{nom}", "ab") as f:
            f.write(b"x")


def installeur(m, *, casse=False):
    """À la place de systemd : remplace le programme, relance, ou revient en arrière."""
    with open(f"{DOSSIER}/{m}-maj.sh", "w", encoding="utf-8") as f:
        f.write(f"#!/bin/sh\necho {'casse' if casse else 'installe'} > {DOSSIER}/{m}-maj.fait\n")
    os.chmod(f"{DOSSIER}/{m}-maj.sh", 0o755)


def installe(m, version):
    """Ce que ferait le programme de surveillance, une fois l'ordre reçu."""
    fait, suivi = f"{DOSSIER}/{m}-maj.fait", f"{DOSSIER}/{m}-maj.json"
    attendre(f"{m} reçoit l'ordre", lambda: os.path.exists(fait), 60)
    with open(fait, encoding="utf-8") as f:
        casse = "casse" in f.read()
    os.unlink(fait)
    if not casse:
        VERSIONS[m] = f"{DOSSIER}/{m}-maj.neuf.{version}"
        os.replace(f"{DOSSIER}/{m}-maj.neuf", VERSIONS[m])
    tuer(m)
    demarrer(m)
    phase = {"echec": "essai de panne"} if casse else "faite"
    with open(suivi, "w", encoding="utf-8") as f:
        json.dump({"version": [int(x) for x in version.split(".")], "phase": phase}, f)


def versions():
    return {n["nom"]: n["version"] for n in json.loads(ruche("dsm01", "node", "--json"))["noeuds"]}


def mise_a_jour(neuf):
    ancienne, version = (sh(f"{p} --version").split()[1] for p in (RUCHE, neuf))
    publier(neuf, version)
    serveur = subprocess.Popen(
        ["ip", "netns", "exec", f"{P}dsm01", sys.executable, "-m", "http.server", "-b", "127.0.0.1", "8099",
         "-d", f"{DOSSIER}/publie"], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    try:
        os.environ["RUCHE_URL"] = "http://127.0.0.1:8099"  # joignable de dsm01 seulement
        os.environ["RUCHE_CLES"] = f"{DOSSIER}/cle.pub"
        for m in ADRESSES:
            installeur(m, casse=m == "pc")
            tuer(m)
        VERSIONS["dsm01"] = neuf
        for m in ADRESSES:
            demarrer(m)
        mene("dsm01", delai=90)
        attendre("annonce", lambda: "ionos : passera à la" in ruche("dsm01", "node"), 60)
        ruche("dsm01", "update", "--suspendre")
        attendre("suspension", lambda: "ionos : mises à jour suspendues" in ruche("dsm01", "node"), 60)
        ruche("pc", "update", "--reprendre")
        assert versions()["ionos"] == ancienne
        dire("mise à jour annoncée, suspendue, puis reprise d'une autre machine")

        attendre("recul de 2 min", lambda: os.path.exists(f"{DOSSIER}/ionos-maj.fait"), 180)
        assert not os.path.exists(f"{DOSSIER}/pc-maj.neuf"), "deux machines à la fois"
        with open(f"{DOSSIER}/ionos.log", encoding="utf-8") as f:
            assert "le programme est demandé à dsm01" in f.read()
        installe("ionos", version)
        dire("le témoin, qui ne joint pas la publication, a reçu le programme du maître, signé")

        installe("pc", version)
        assert versions()["ionos"] == version
        attendre("arrêt", lambda: "mise à jour vers la" in (t := ruche("dsm01", "node")) and "essai de panne" in t, 90)
        time.sleep(8)
        assert not os.path.exists(f"{DOSSIER}/pc-maj.fait") and versions()["pc"] == ancienne
        dire("pc échoue : tout s'arrête, et rien ne lui est redemandé")

        installeur("pc")
        ruche("dsm01", "update", "--reprendre")
        installe("pc", version)
        attendre("tout à jour", lambda: set(versions().values()) == {version}, 60)
        for m in ADRESSES:
            voit(m, *ADRESSES, delai=70)
        attendre("plus rien à dire", lambda: "passe" not in ruche("dsm01", "node"), 60)
        sh_audit = ruche("pc", "audit", "list")
        assert "maj-ordre" in sh_audit and "maj-fin" in sh_audit, sh_audit
        print(ruche("dsm01", "node"))
        dire("après --reprendre, pc suit aussi ; tout est dans l'audit")
    finally:
        serveur.kill()


def ranger():
    for d in [*demons.values(), *serveurs]:
        d.kill()
        d.wait()
    for ns in ["net", "box", *ADRESSES]:
        subprocess.run(["ip", "netns", "del", P + ns], check=False, capture_output=True)
        shutil.rmtree(f"/etc/netns/{P}{ns}", ignore_errors=True)
    if compte_cree:
        subprocess.run(["userdel", COMPTE], check=False, capture_output=True)
    shutil.rmtree(DOSSIER, ignore_errors=True)


try:
    reseau()
    separer()
    telephone()
    for machine in ADRESSES:
        demarrer(machine)
    relier()
    sites()
    inconnu_dehors()
    sante()
    alerte()
    administrer()
    coupure()
    arret_brutal()
    port_reserve()
    if len(sys.argv) > 2:
        mise_a_jour(os.path.abspath(sys.argv[2]))
    ansible()
    print("Tout est bon.")
except BaseException:
    for machine in ADRESSES:
        if os.path.exists(f"{DOSSIER}/{machine}.log"):
            print(f"--- journal de {machine}\n" + sh(f"tail -n 25 {DOSSIER}/{machine}.log"))
        if machine in ENTREES:
            print(sh(f"tail -n 25 {DOSSIER}/entree-{machine}.log", code=None))
    raise
finally:
    ranger()
