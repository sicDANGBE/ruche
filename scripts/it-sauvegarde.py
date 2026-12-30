#!/usr/bin/env python3
"""La recette de la sauvegarde, vue de chaque machine. Lancé par it-sauvegarde.sh.

    images DOSSIER     sur l'hôte : télécharge les images des services
    deux RUCHE         sur l'hôte, en root : deux serveurs reliés, l'un piraté puis perdu
    ancien             dans la première VM : services, données, copie
    neuf               dans la seconde : restauration, comparaison, relecture par restic
    registre DOSSIER   dans chaque VM : sert ces images (sans Internet ni limite de tirages)
"""

import hashlib
import http.server
import importlib.util
import json
import os
import random
import re
import shlex
import shutil
import socket
import stat
import struct
import subprocess
import sys
import tempfile
import time
import urllib.request

# Résolues le 2026-12-28 sur Docker Hub, pour x86-64 : postgres:18 et redis:8-alpine.
IMAGES = {
    "library/postgres": "sha256:07315615d76e42127d2030b527f049d8a0af49e64f2b6fe6fcde26f9ce4bf786",
    "library/redis": "sha256:784c64a831a6005c2f37c2a3442beb9713360aa91f4c8c89e85af2a0e8428c1d",
}
ICI = "/ruche/sauvegarde"
COFFRE = "/mnt/coffre"
USB = "/mnt/usb"
REGISTRE = 5000
# Un verrou laissé par la lecture d'une copie ferme le dépôt à restic pendant 30 minutes : la
# recette le refuse. True, seulement pour passer outre et voir la suite.
VERROU_TOLERE = False
JETON = "jeton-de-la-recette"
EXPORT = (
    "pg_dumpall -U postgres --clean --if-exists --restrict-key=ruche"
    " | grep -vE '^(CREATE|ALTER|DROP) ROLE (IF EXISTS )?postgres( |;)'"
)
SERVICES = ("base", "cache", "fichiers")
SEMIS = """CREATE ROLE lecteur LOGIN PASSWORD 'x';
\\c app
CREATE EXTENSION pg_trgm;
CREATE TABLE t (id serial PRIMARY KEY, mot text NOT NULL, brut bytea, quand timestamptz DEFAULT now());
INSERT INTO t (mot, brut) SELECT 'mot ' || g || E'\\n\\tété', sha256(g::text::bytea) FROM generate_series(1, 20000) g;
CREATE INDEX ON t USING gin (mot gin_trgm_ops);
CREATE VIEW v AS SELECT count(*) AS n FROM t;
GRANT SELECT ON t TO lecteur;
CREATE DATABASE autre OWNER lecteur;
\\c autre
CREATE TABLE seule (x int);
INSERT INTO seule VALUES (42);
"""


# --- images ---------------------------------------------------------------


def telecharger(dossier):
    """Manifestes et couches, chacun dans un fichier nommé par son empreinte."""
    os.makedirs(dossier, exist_ok=True)

    def objet(depot, sorte, empreinte, cle):
        chemin = os.path.join(dossier, empreinte)
        if not os.path.exists(chemin):
            entetes = {"Accept": "application/vnd.oci.image.manifest.v1+json"}
            r = urllib.request.Request(f"https://registry-1.docker.io/v2/{depot}/{sorte}/{empreinte}", headers=entetes)
            # Pas renvoyée au stockage vers lequel Docker Hub redirige : S3 la refuse (400).
            r.add_unredirected_header("Authorization", f"Bearer {cle()}")
            with urllib.request.urlopen(r, timeout=300) as f:
                b = f.read()
            assert "sha256:" + hashlib.sha256(b).hexdigest() == empreinte, f"{empreinte} abîmé"
            with open(chemin + ".part", "wb") as f:
                f.write(b)
            os.rename(chemin + ".part", chemin)
        with open(chemin, "rb") as f:
            return f.read()

    for depot, empreinte in IMAGES.items():

        def cle(depot=depot):
            u = f"https://auth.docker.io/token?service=registry.docker.io&scope=repository:{depot}:pull"
            with urllib.request.urlopen(u, timeout=60) as f:
                return json.load(f)["token"]

        m = json.loads(objet(depot, "manifests", empreinte, cle))
        for o in [m["config"], *m["layers"]]:
            objet(depot, "blobs", o["digest"], cle)


def registre(dossier):
    class R(http.server.BaseHTTPRequestHandler):
        def do_GET(self):
            nom = self.path.rsplit("/", 1)[-1]
            chemin = os.path.join(dossier, nom)
            if not re.fullmatch(r"sha256:[0-9a-f]{64}", nom) or not os.path.exists(chemin):
                self.send_response(404)
                self.send_header("Content-Length", "0")
                return self.end_headers()
            self.send_response(200)
            if "/manifests/" in self.path:
                self.send_header("Content-Type", "application/vnd.oci.image.manifest.v1+json")
            self.send_header("Content-Length", str(os.path.getsize(chemin)))
            self.end_headers()
            if self.command == "GET":
                with open(chemin, "rb") as f:
                    while b := f.read(1 << 20):
                        self.wfile.write(b)

        do_HEAD = do_GET

        def log_message(self, *a):
            pass

    http.server.ThreadingHTTPServer(("127.0.0.1", REGISTRE), R).serve_forever()


# --- deux serveurs sur l'hôte, sans VM ni conteneurs ----------------------


class Serveur:
    """Un Ruche avec ses données ; les commandes sont celles du guide."""

    def __init__(self, ruche, racine, nom):
        self.ruche, self.data = ruche, f"{racine}/{nom}"
        with socket.create_server(("127.0.0.1", 0)) as s:
            self.port = s.getsockname()[1]
        dit = subprocess.run([ruche, "init", "--data", self.data], capture_output=True, text=True, check=True).stdout
        self.parts = re.findall(r"part \d : (\S+)", dit)
        self.demon = None

    def allumer(self):
        with open(f"{self.data}.log", "a", encoding="utf-8") as journal:
            self.demon = subprocess.Popen(
                [self.ruche, "--socket", f"{self.data}/api.sock", "server", "--sans-conteneurs", "--data", self.data,
                 "--https", f"127.0.0.1:{self.port}", "--http", "127.0.0.1:0"],
                stdout=subprocess.DEVNULL, stderr=journal,
            )
        patienter("démarrage", lambda: self.lancer("status").returncode == 0)

    def couper(self):
        """Coupure de courant."""
        if self.demon:
            self.demon.kill()
            self.demon.wait()
            self.demon = None

    def lancer(self, commande, *lignes):
        return subprocess.run(
            [self.ruche, "--socket", f"{self.data}/api.sock", *shlex.split(commande)],
            input="".join(f"{x}\n" for x in lignes), capture_output=True, text=True, check=False,
        )

    def taper(self, commande, *lignes, code=0):
        """La commande, comme au clavier ; elle doit finir avec ce code."""
        r = self.lancer(commande, *lignes)
        print(f"{os.path.basename(self.data)}$ ruche {commande}\n{r.stdout}{r.stderr}", flush=True)
        assert r.returncode == code, f"code {r.returncode}, attendu {code}"
        return r.stdout + r.stderr

    def declarer(self, texte):
        f = f"{self.data}.toml"
        with open(f, "w", encoding="utf-8") as o:
            o.write('api = "ruche/v1"\n' + texte)
        # Refusé tant que les machines ne se sont pas dit leur version.
        patienter("déclaration", lambda: self.lancer(f"apply -f {f}").returncode == 0)


def patienter(quoi, f, delai=60):
    fin_a = time.time() + delai
    while not f():
        assert time.time() < fin_a, f"toujours pas : {quoi}"
        time.sleep(0.2)


def morceaux(depot):
    return {os.path.join(d, f) for d, _, fs in os.walk(f"{depot}/data") for f in fs}


def gater(parmi):
    """Change des octets partout dans le plus gros de ces morceaux, comme un disque qui lâche."""
    gros = max(parmi, key=os.path.getsize)
    droits = os.stat(gros).st_mode
    os.chmod(gros, 0o600)
    with open(gros, "r+b") as f:
        # La fin dit où est chaque fichier : la laisser.
        for ou in range(5_000, os.path.getsize(gros) - 100_000, 10_000):
            f.seek(ou)
            o = f.read(1)[0]
            f.seek(ou)
            f.write(bytes([o ^ 0xFF]))
    os.chmod(gros, droits)
    print(f"-- des octets changés dans {gros}")
    return gros


def monter(racine, nom, options=()):
    """Un disque à part, dans un fichier."""
    image, ou = f"{racine}/{nom}.img", f"{racine}/{nom}"
    os.mkdir(ou)
    for c in (["truncate", "-s", "1G", image], ["mkfs.ext4", "-q", *options, image], ["mount", "-o", "loop", image, ou]):
        subprocess.run(c, check=True)
    return ou


def deux(ruche):
    """dsm01 copie aussi chez pc. Piraté, il perd tout ici ; puis il brûle."""
    racine = tempfile.mkdtemp(prefix="ruche-deux.")
    serveurs = []
    try:
        jouer(os.path.realpath(ruche), racine, serveurs)
    except BaseException:
        for s in serveurs:
            print(f"--- journal de {s.data}")
            print(subprocess.run(["tail", "-n", "40", f"{s.data}.log"], capture_output=True, text=True, check=False).stdout)
        raise
    finally:
        for s in serveurs:
            s.couper()
        for nom in ("usb", "disque2", "donnees"):
            subprocess.run(["umount", "-l", f"{racine}/{nom}"], stderr=subprocess.DEVNULL, check=False)
        shutil.rmtree(racine)


def jouer(ruche, racine, serveurs):
    donnees = monter(racine, "donnees", ("-O", "encrypt"))
    usb, disque2 = monter(racine, "usb"), monter(racine, "disque2")

    def neuf_serveur(nom):
        s = Serveur(ruche, donnees, nom)
        serveurs.append(s)
        return s

    dsm01, pc = neuf_serveur("dsm01"), neuf_serveur("pc")
    for s in (dsm01, pc):
        s.allumer()
    dsm01.taper(f"node add pc {pc.taper('node carte').split()[0]}")
    pc.taper(f"join {dsm01.taper('node carte').split()[0]}")
    patienter("machines reliées", lambda: pc.lancer("status").returncode == 0 and "pc" in dsm01.lancer("node").stdout)
    for s in (dsm01, pc):
        patienter("déverrouillage", lambda s=s: s.lancer("unlock", *dsm01.parts[:2]).returncode == 0)
    nom = next(n["nom"] for n in json.loads(dsm01.lancer("node --json").stdout)["noeuds"] if n["ici"])

    for disque, machine, dossier in (("coffre", nom, usb), ("chez-pc", "pc", disque2)):
        dsm01.declarer(f'kind = "disque"\nname = "{disque}"\nnamespace = "plateforme"\ntype = "vm"\nmachine = "{machine}"\ndossier = "{dossier}"\nusage = "sauvegarde"\n')
    dsm01.declarer('kind = "namespace"\nname = "maison"\nnamespace = "plateforme"\nregistres = ["127.0.0.1:1"]\n[images]\nniveau = "compat"\n')
    service = f"""kind = "service"
name = "photos"
namespace = "maison"
node = "{nom}"
[image]
ref = "127.0.0.1:1/x/y@sha256:{'0' * 64}"
[resources]
cpu = "1"
memory = "64Mi"
[probe]
tcp = true
port = 80
[volumes.data]
path = "/data"
[sauvegarde]
vers = ["coffre", "chez-pc"]
"""
    dsm01.declarer(service)
    volume = f"{dsm01.data}/volumes/maison_photos/data"
    os.makedirs(f"{volume}/2026")
    alea = random.Random(18)
    for i in range(200):
        with open(f"{volume}/2026/{i}.jpg", "wb") as f:
            f.write(alea.randbytes(alea.randrange(100_000)))
    # Root des conteneurs du premier projet.
    base = 165536
    subprocess.run(["chown", "-R", f"{base + 1000}:{base + 1000}", volume], check=True)
    avant = releve(volume, base)

    print("=== copie sur le disque de pc")
    assert "R1745" in dsm01.taper("sauvegarde lancer", code=1), "pc n'a encore rien confirmé"
    patienter("disque connu de pc", lambda: "chez-pc" in pc.lancer("disque").stdout)
    pc.taper("disque accepter chez-pc")
    dit = dsm01.taper("sauvegarde lancer")
    assert "✓ maison/photos → chez-pc" in dit and "✗" not in dit, dit
    print("=== un disque s'abîme : l'essai le voit, et l'autre copie est bonne")
    essai = "sauvegarde essayer photos -n maison"
    dit = dsm01.taper(essai)
    assert dit.count("✓ maison/photos") == 2, dit
    ligne = next(x for x in dsm01.taper("sauvegarde").splitlines() if x.startswith("maison/photos"))
    assert "✓" in ligne and "inconnue" not in ligne, ligne
    gater(morceaux(f"{usb}/machine-1-1"))
    dit = dsm01.taper(essai, code=1)
    assert "⚠ maison/photos" in dit and "(« coffre »)" in dit and "✓ maison/photos" in dit, dit
    assert "W1690" in dsm01.taper("sauvegarde") and "W1690" in dsm01.taper("status")
    dit = dsm01.taper(f"{essai} --depuis chez-pc")
    assert "« chez-pc »" in dit and "coffre" not in dit, dit

    time.sleep(1.1)
    date = time.strftime("%Y-%m-%d %H:%M:%S")
    time.sleep(1.1)

    print("=== dsm01 est piraté : tout y est effacé, et une copie du désastre part chez pc")
    for d in (volume, usb):
        for n in os.listdir(d):
            subprocess.run(["rm", "-rf", f"{d}/{n}"], check=True)
    with open(f"{volume}/RANCON.txt", "w", encoding="utf-8") as f:
        f.write("payez")
    dit = dsm01.taper("sauvegarde lancer photos -n maison", code=1)
    assert "✓ maison/photos → chez-pc" in dit, dit
    dsm01.taper("sauvegarde lister photos -n maison")
    dsm01.taper(f'restaurer photos -n maison --depuis chez-pc --avant "{date}"', "restaurer")
    pareil("photos d'avant le piratage", avant, releve(volume, base))

    print("=== assaini, il repart dans un dépôt neuf")
    pc.taper(f"disque mettre-de-cote {disque2}/machine-1-1")
    for s in (pc, dsm01):
        s.taper("disque accepter chez-pc")
    dsm01.taper("disque accepter coffre")
    dit = dsm01.taper("sauvegarde lancer")
    assert "✗" not in dit, dit

    print("=== dsm01 brûle, avec son disque ; pc rend ses copies")
    dsm01.couper()
    subprocess.run(["rm", "-rf", dsm01.data, f"{usb}/machine-1-1"], check=True)
    rendu = f"{donnees}/rendu"
    pc.taper(f"disque rendre {disque2}/machine-1-1 --vers {rendu}")

    print("=== pc vit : il garde l'état du cluster, et inscrit le serveur neuf")
    neuf = neuf_serveur("neuf")
    commande = f"restaurer --machine --data {neuf.data} --depuis {rendu}"
    reponses = (dsm01.parts[0], dsm01.parts[2], nom)
    assert "R1733" in neuf.taper(commande, *reponses, code=1)
    # Il faut une minute à pc pour être sûr que le maître ne répond plus.
    patienter("pc maître", lambda: pc.lancer("node sauver", "pc", *dsm01.parts[:2]).returncode == 0, 120)
    neuf.allumer()
    pc.taper(f"node add neuf {neuf.taper('node carte').split()[0]}")
    neuf.taper(f"join {pc.taper('node carte').split()[0]}")
    patienter("neuf déverrouillé", lambda: neuf.lancer("unlock", *dsm01.parts[:2]).returncode == 0)

    print("=== photos lui est donné, puis ses données reviennent")
    pc.declarer(service.replace(f'node = "{nom}"', 'node = "neuf"').replace('"coffre", ', ""))
    neuf.taper(commande, *reponses)
    pareil("photos sur le serveur neuf", avant, releve(f"{neuf.data}/volumes/maison_photos/data", base))
    dit = neuf.taper("sauvegarde lancer")
    assert "✓ maison/photos → chez-pc" in dit and "✗" not in dit, dit


# --- dans les VM ----------------------------------------------------------


def outils():
    """sh, terminal, fin, attendre : ceux de l'essai d'installation."""
    s = importlib.util.spec_from_file_location("it_install", f"{ICI}/it-install.py")
    m = importlib.util.module_from_spec(s)
    s.loader.exec_module(m)
    globals().update({n: getattr(m, n) for n in ("sh", "terminal", "fin", "attendre")})


def installer():
    """Ruche neuf sur cette machine, disque de sauvegarde monté ; rend ses 3 parts."""
    sh(f"systemd-run --quiet --unit=registre {sys.executable} {ICI}/it-sauvegarde.py registre {ICI}/images")
    sh(f"mkdir -p {COFFRE} && mount /dev/disk/by-id/virtio-coffre {COFFRE}")
    t = terminal(
        f"{ICI}/ruche install --taille 6G --allow-unencrypted-disk --https 127.0.0.1:443 --http 127.0.0.1:80"
        f" --miroir docker.io=http://127.0.0.1:{REGISTRE}"
    )
    parts = []
    for i in (1, 2, 3):
        t.expect(rf"part {i} : (\S+)", timeout=900)
        parts.append(t.match[1])
    t.expect("rangées")
    t.sendline("")
    assert "déverrouillé" in fin(t)
    return parts


def appliquer(texte):
    with open("/tmp/objet.toml", "w", encoding="utf-8") as f:
        f.write('api = "ruche/v1"\n' + texte)
    print(sh("ruche apply -f /tmp/objet.toml"), end="")


def prets():
    s = json.loads(sh("ruche status --json"))["services"]
    return len(s) == len(SERVICES) and all(x["pretes"] == 1 for x in s)


def adresse(service):
    """Adresse de l'instance la plus récente."""
    d = sh(f"ls -dt /var/lib/ruche/instances/{service}-*/ | head -n 1").strip()
    with open(f"{d}/net.json", encoding="utf-8") as f:
        return json.load(f)["addr"].split("/")[0]


def volume(service):
    return f"/var/lib/ruche/volumes/perso_site_{service}/data"


def base_uid():
    """Numéro, sur la machine, du root des conteneurs de ce projet."""
    pid = sh("pgrep -fx 'sleep 1000000'").split()[0]
    with open(f"/proc/{pid}/uid_map", encoding="utf-8") as f:
        return int(f.read().split()[1])


def sql(texte):
    return sh("ruche load base -n perso/site", 0, texte)


def redis(*commandes):
    """Réponses brutes de Redis, ouvert avec le secret `jeton`."""
    envoi = b""
    for c in (("AUTH", JETON), *commandes, ("QUIT",)):
        envoi += b"*%d\r\n" % len(c)
        for m in c:
            m = m.encode()
            envoi += b"$%d\r\n%s\r\n" % (len(m), m)
    with socket.create_connection((adresse("cache"), 6379), timeout=60) as s:
        s.sendall(envoi)
        recu = b""
        while b := s.recv(1 << 16):
            recu += b
    assert recu.startswith(b"+OK\r\n") and b"\r\n-" not in recu, recu[:300]
    return recu.decode()


def acl(*entrees):
    """Une ACL POSIX, comme le noyau la garde (setfacl n'est pas dans l'image de la VM)."""
    ids = ((t, d, qui[0] if qui else 0xFFFFFFFF) for t, d, *qui in entrees)
    return struct.pack("<I", 2) + b"".join(struct.pack("<HHI", *e) for e in ids)


def semer(v):
    """Des fichiers de toutes les sortes, comme une application en laisse."""
    base = base_uid()
    alea = random.Random(18)

    def poser(nom, contenu, uid=0, gid=0, mode=0o644, quand=1_700_000_000_123_456_789):
        chemin = os.path.join(os.fsencode(v), nom if isinstance(nom, bytes) else os.fsencode(nom))
        with open(chemin, "wb") as f:
            f.write(contenu)
        os.chown(chemin, base + uid, base + gid)
        os.chmod(chemin, mode)
        os.utime(chemin, ns=(quand, quand))
        return chemin

    for d, uid, mode in (("petits", 1000, 0o750), ("commun", 0, 0o1777), ("groupe", 33, 0o2775), ("vide", 65534, 0o700)):
        os.mkdir(f"{v}/{d}")
        os.chown(f"{v}/{d}", base + uid, base + uid)
        os.chmod(f"{v}/{d}", mode)
    for i in range(500):
        poser(f"petits/{i}", alea.randbytes(alea.randrange(5000)), uid=i % 7 * 100, gid=i % 3, mode=(0o600, 0o644, 0o755)[i % 3])
    gros = poser("gros.bin", alea.randbytes(60 << 20), uid=1000, gid=1000)
    poser("vide.txt", b"", mode=0)
    poser("groupe/setuid", b"x", uid=33, gid=33, mode=0o6755)
    poser("été, avec espaces\net retour.txt", "é".encode())
    poser(b"octets-\xff\xfe", b"y")
    os.link(gros, os.fsencode(f"{v}/gros-lien.bin"))
    for nom, cible in (("lien", "petits/1"), ("lien-dehors", "/etc/shadow"), ("lien-casse", "nulle/part")):
        os.symlink(cible, f"{v}/{nom}")
        os.lchown(f"{v}/{nom}", base + 1000, base + 1000)
    creux = os.fsdecode(poser("creux.img", b"debut"))
    with open(creux, "r+b") as f:
        f.seek(200 << 20)
        f.write(b"fin")
    note = f"{v}/vide.txt"
    os.setxattr(note, "user.note", b"\x00octets\xff")
    os.setxattr(f"{v}/petits/1", "system.posix_acl_access", acl((1, 6), (2, 4, base + 33), (4, 4), (0x10, 4), (0x20, 4)))
    os.setxattr(f"{v}/groupe", "system.posix_acl_default", acl((1, 7), (4, 7), (8, 5, base + 33), (0x10, 7), (0x20, 5)))
    os.utime(f"{v}/petits", ns=(10**18, 10**18))


def attribut(chemin, nom, base):
    """Sa valeur ; dans une ACL, les numéros vus du conteneur."""
    b = os.getxattr(chemin, nom, follow_symlinks=False)
    if not nom.startswith("system.posix_acl_"):
        return b.hex()
    return [[t, d, i if i == 0xFFFFFFFF else i - base] for t, d, i in struct.iter_unpack("<HHI", b[4:])]


def releve(v, base):
    """Tout ce qu'une restauration doit rendre, fichier par fichier."""
    vus, liens = {}, {}
    chemins = [os.fsencode(v)]
    for d, ds, fs in os.walk(os.fsencode(v)):
        chemins += [os.path.join(d, n) for n in ds + fs]
    for c in sorted(chemins):
        s = os.lstat(c)
        nom = os.fsdecode(os.path.relpath(c, os.fsencode(v)))
        e = {
            "mode": oct(s.st_mode),
            "uid": s.st_uid - base,
            "gid": s.st_gid - base,
            "mtime": s.st_mtime_ns,
            "attributs": {a: attribut(c, a, base) for a in os.listxattr(c, follow_symlinks=False)},
        }
        if stat.S_ISLNK(s.st_mode):
            e["cible"] = os.readlink(os.fsdecode(c))
        if stat.S_ISREG(s.st_mode):
            h = hashlib.sha256()
            with open(c, "rb") as f:
                while b := f.read(1 << 20):
                    h.update(b)
            e["taille"], e["sha256"] = s.st_size, h.hexdigest()
            # Le même contenu sous deux noms : le premier des deux.
            e["avec"] = liens.setdefault((s.st_dev, s.st_ino), nom)
        vus[nom] = e
    return vus


def pareil(quoi, avant, apres):
    if avant == apres:
        print(f"✓ {quoi}")
        return
    if isinstance(avant, dict):
        change = [k for k in sorted(set(avant) | set(apres)) if avant.get(k) != apres.get(k)]
        for k in change[:10]:
            print(f"  {k!r}\n    avant : {avant.get(k)}\n    après : {apres.get(k)}")
    raise AssertionError(f"{quoi} : différent\n{str(avant)[:2000]}\n---\n{str(apres)[:2000]}")


def restic(args, cle):
    depot = [d for d in os.listdir(COFFRE) if d.startswith("machine-")]
    assert len(depot) == 1, depot
    r = subprocess.run(
        [f"{ICI}/restic", "-r", f"{COFFRE}/{depot[0]}", "--no-cache", *args],
        env={**os.environ, "RESTIC_PASSWORD": cle}, capture_output=True, check=False,
    )
    assert r.returncode == 0, f"restic {args}\n{r.stdout[-2000:]}{r.stderr[-2000:]}"
    return r.stdout


def verrous(cle):
    """Une restauration finie n'en laisse aucun."""
    n = len(sh(f"ls {COFFRE}/machine-*/locks").split())
    assert n == 0 or VERROU_TOLERE, f"{n} verrou(s) laissé(s) dans le dépôt"
    if n:
        print(f"⚠ DÉFAUT CONNU : {n} verrou(s) laissé(s) dans le dépôt, enlevé(s) pour continuer")
        restic(["unlock", "--remove-all"], cle)


def etat():
    """Ce que les applications répondent, et les fichiers vus du disque."""
    lecture = "\\c app\nTABLE v;\nSELECT md5(string_agg(t::text, ',' ORDER BY id)) FROM t;\n\\c autre\nTABLE seule;\n\\du\n"
    return {
        "base": sql(lecture),
        "cache": redis(("DBSIZE",), ("GET", "cle:77"), ("HGETALL", "panier"), ("LRANGE", "file", "0", "-1"), ("PEXPIRETIME", "ephemere")),
        "fichiers": releve(volume("fichiers"), base_uid()),
        # Lues par le service à son démarrage.
        "secrets": sorted(set(re.findall(r"secret \S+ [0-9a-f]{64}", sh("ruche logs fichiers -n perso/site")))),
    }


def taper(commande, code=0):
    """Une commande du guide, comme au clavier."""
    print(f"$ {commande}", flush=True)
    dit = sh(commande, code)
    print(dit, end="", flush=True)
    return dit


def tableau(service):
    """La ligne d'un service dans `ruche sauvegarde`."""
    dit = taper("ruche sauvegarde")
    assert "ESSAI" in dit and "REPRISE ESTIMÉE" in dit, dit
    return next(x for x in dit.splitlines() if x.startswith(f"perso/site/{service}"))


def essais(fichiers):
    """Les copies s'essaient, une par une puis tout le projet ; un morceau abîmé est repris de l'autre disque."""
    quand = os.stat(volume("fichiers"))
    quand = (quand.st_atime_ns, quand.st_mtime_ns)
    print("=== un second disque pour les fichiers")
    sh(f"mkdir {USB} && truncate -s 1G {USB}.img && mkfs.ext4 -q {USB}.img && mount -o loop {USB}.img {USB}")
    appliquer(f'kind = "disque"\nname = "usb"\nnamespace = "plateforme"\ntype = "vm"\nmachine = "{os.uname().nodename}"\ndossier = "{USB}"\nusage = "sauvegarde"\n')
    appliquer(fichiers + '[sauvegarde]\nvers = ["coffre", "usb"]\n')
    attendre("services prêts", prets)
    dit = taper("sudo ruche sauvegarde lancer fichiers -n perso/site")
    assert "→ usb" in dit and "✗" not in dit, dit

    print("=== chaque copie, essayée à la main")
    assert "contenu identique" in taper("sudo ruche sauvegarde essayer base -n perso/site")
    dit = taper("sudo ruche sauvegarde essayer fichiers -n perso/site")
    assert "« coffre »" in dit and "« usb »" in dit and "⚠" not in dit, dit
    dit = taper("sudo ruche sauvegarde essayer fichiers -n perso/site --depuis usb")
    assert "« usb »" in dit and "« coffre »" not in dit, dit

    print("=== le projet entier, relancé à part")
    avant = etat()
    dit = taper("sudo ruche sauvegarde essayer -n perso/site")
    assert f"{len(SERVICES)} service(s) prêts" in dit and "✗" not in dit and "tout est effacé" in dit, dit
    pareil("le vrai projet, après l'essai", avant, etat())
    for d in ("reprises", "netns-reprises", "volumes/_neufs"):
        assert sh(f"ls -A /var/lib/ruche/{d}", None).strip() in ("", "perso_site_base\nperso_site_cache\nperso_site_fichiers"), d
    for s in SERVICES:
        ligne = tableau(s)
        # `cache` n'a été essayé qu'avec le projet.
        assert "inconnue" not in ligne and ("✓" in ligne or s == "cache"), ligne
    assert "Projet perso/site relancé à part : ✓" in taper("ruche sauvegarde")

    print("=== un morceau abîmé : vu, puis repris de l'autre disque")
    depot, photos = f"{COFFRE}/machine-1-1", f"{volume('fichiers')}/photos"
    vus = morceaux(depot)
    os.mkdir(photos)
    for i in range(400):
        with open(f"{photos}/{i}", "wb") as f:
            f.write(os.urandom(20_000))
    sh(f"chown -R {base_uid()} {photos}")
    taper("sudo ruche sauvegarde lancer fichiers -n perso/site")
    abime = gater(morceaux(depot) - vus)
    dit = taper("sudo ruche sauvegarde essayer fichiers -n perso/site", 1)
    assert "⚠ perso/site/fichiers" in dit and "✓ perso/site/fichiers" in dit, dit
    assert "W1690" in taper("ruche status")
    # La nuit de ce jour n'a pas eu lieu : au redémarrage, Ruche la rattrape.
    taper("sudo systemctl restart ruche")
    attendre("retour de Ruche", lambda: "état à la révision" in sh("ruche status", None))
    attendre("réparation", lambda: "W1690" not in sh("ruche status"), 600)
    dit = taper("sudo ruche sauvegarde essayer fichiers -n perso/site")
    assert dit.count("✓") == 2 and "⚠" not in dit, dit

    # Le serveur neuf n'aura que le premier disque, et les fichiers d'avant.
    shutil.rmtree(photos)
    os.utime(volume("fichiers"), ns=quand)
    appliquer(fichiers)
    taper("sudo ruche delete disque usb -n plateforme")
    attendre("services prêts", prets)
    return abime


def ancien():
    parts = installer()
    appliquer(f'kind = "disque"\nname = "coffre"\nnamespace = "plateforme"\ntype = "vm"\nmachine = "{os.uname().nodename}"\ndossier = "{COFFRE}"\nusage = "sauvegarde"\ndefaut = true\n')
    appliquer('kind = "namespace"\nname = "perso"\nnamespace = "plateforme"\nregistres = ["docker.io"]\n[images]\nniveau = "compat"\n')
    appliquer('kind = "namespace"\nname = "site"\nnamespace = "perso"\n')
    appliquer('kind = "secret"\nname = "pg-password"\nnamespace = "perso/site"\ngenerer = 32\n')
    sh("ruche secret set jeton -n perso/site", 0, JETON)

    debut = time.time()
    r = subprocess.run(
        ["ruche", "harden", f"docker.io/library/postgres@{IMAGES['library/postgres']}", "-t", "postgres", "-n", "perso/site",
         # Clé d'exemple de Debian, la même partout.
         "--exception", "P10:/etc/ssl/private/ssl-cert-snakeoil.key"],
        stdout=subprocess.PIPE, text=True, check=True,
    )
    image = r.stdout.strip()
    assert image.startswith("local/postgres@sha256:"), image
    print(f"-- {image}, en {time.time() - debut:.0f} s")

    tete = 'kind = "service"\nnamespace = "perso/site"\n'
    ressources = '[resources]\ncpu = "2"\nmemory = "512Mi"\n'
    appliquer(f'''{tete}name = "base"
ports = [5432]
[image]
ref = "{image}"
{ressources}[probe]
tcp = true
port = 5432
start_period = "15m"
[env]
POSTGRES_DB = "app"
POSTGRES_PASSWORD_FILE = "/run/secrets/pg-password"
[secrets]
pg-password = "/run/secrets/pg-password"
[volumes.data]
path = "/var/lib/postgresql"
size = "2Gi"
[load]
command = ["psql", "-U", "postgres", "-d", "postgres", "-v", "ON_ERROR_STOP=1"]
[sauvegarde]
vers = ["coffre"]
export = ["bash", "-o", "pipefail", "-c", "{EXPORT}"]
''')
    redis_ref = f"docker.io/library/redis@{IMAGES['library/redis']}"
    appliquer(f'''{tete}name = "cache"
ports = [6379]
command = ["sh", "-c", "exec redis-server --dir /data --requirepass $(cat /run/secrets/jeton)"]
[image]
ref = "{redis_ref}"
{ressources}[probe]
tcp = true
port = 6379
start_period = "5m"
[secrets]
jeton = "/run/secrets/jeton"
[volumes.data]
path = "/data"
size = "256Mi"
[sauvegarde]
vers = ["coffre"]
arret = true
''')
    # Sans `[sauvegarde]` : il va sur le disque par défaut.
    fichiers = f'''{tete}name = "fichiers"
command = ["sh", "-c", "cd /run/secrets; for s in *; do echo secret $s $(sha256sum < $s); done; exec sleep 1000000"]
[image]
ref = "{redis_ref}"
{ressources}[probe]
exec = ["true"]
[secrets]
jeton = "/run/secrets/jeton"
pg-password = "/run/secrets/pg-password"
[volumes.data]
path = "/data"
size = "1Gi"
'''
    appliquer(fichiers)
    attendre("services prêts", prets, 1200)

    sql(SEMIS)
    redis(*[("SET", f"cle:{i}", f"valeur {i} é") for i in range(2000)], ("HSET", "panier", "a", "1", "b", "2"),
          ("RPUSH", "file", "x", "y", "z"), ("SET", "ephemere", "1", "PXAT", "4102444800000"))
    semer(volume("fichiers"))
    e = etat()
    assert "20000" in e["base"] and "42" in e["base"], e["base"]
    assert f"secret jeton {hashlib.sha256(JETON.encode()).hexdigest()}" in e["secrets"] and len(e["secrets"]) == 2, e["secrets"]
    debut = time.time()
    dit = sh("ruche sauvegarde lancer")
    print(dit + f"-- en {time.time() - debut:.0f} s")
    assert "⚠" not in dit and "✗" not in dit
    attendre("services prêts après la copie", prets)
    abime = essais(fichiers)
    pareil("rien n'a changé pour les services", e, etat())
    dit = sh("ruche sauvegarde lancer")
    assert "⚠" not in dit and "✗" not in dit, dit
    # Écrit après la copie : ne reviendra pas.
    with open(f"{ICI}/ancien.json", "w", encoding="utf-8") as f:
        json.dump({"parts": parts, "image": image, "etat": e, "abime": abime}, f)
    sql("\\c autre\nINSERT INTO seule VALUES (43);\n")


def neuf():
    with open(f"{ICI}/ancien.json", encoding="utf-8") as f:
        avant = json.load(f)
    parts, nom = avant["parts"], "ancien"
    neuves = installer()
    assert os.uname().nodename != nom and "local/" not in sh("ls -R /var/lib/ruche/images", None)

    debut = time.time()
    t = terminal(f"ruche restaurer --machine --depuis {COFFRE}")
    t.timeout = 1800
    t.expect("part 1 sur 2")
    t.sendline(parts[0])
    t.expect("part 2 sur 2")
    t.sendline(parts[2])
    t.expect("tapez son nom")
    t.sendline(nom)
    dit = fin(t)
    print(f"-- remonté en {time.time() - debut:.0f} s")
    assert f"« {nom} » est remonté, avec {len(SERVICES)} service" in dit, dit
    assert not any(p in dit + sh("journalctl -u ruche") for p in parts + neuves)
    attendre("services prêts", prets, 600)

    print("=== comparaison")
    e = etat()
    for quoi in ("base", "cache", "fichiers", "secrets"):
        pareil(quoi, avant["etat"][quoi], e[quoi])
    assert avant["image"] in sh("ruche get service base -n perso/site --json")

    print("=== les copies de l'ancien, relues par restic")
    cle = subprocess.run(["ruche", "sauvegarde", "cle"], input="\n".join(parts[:2]) + "\n", stdout=subprocess.PIPE, text=True, check=True).stdout.strip()
    verrous(cle)
    # Le morceau abîmé, remplacé, reste dans `data` jusqu'au prochain ménage : relu plus bas.
    print(restic(["check"], cle).decode())
    restic(["restore", "latest", "--tag", "service=perso/site/fichiers", "--target", "/root/relu"], cle)
    d = sh("find /root/relu -name gros.bin").strip()
    pareil("fichiers rendus par restic", avant["etat"]["fichiers"], releve(os.path.dirname(d), 0))
    export = restic(["dump", "--tag", "service=perso/site/base", "latest", "/export"], cle)

    print("=== le neuf copie à son tour")
    dit = sh("ruche sauvegarde lancer")
    print(dit)
    assert "⚠" not in dit and "✗" not in dit
    encore = restic(["dump", "--tag", "service=perso/site/base", "latest", "/export"], cle)
    attendre("ménage : le morceau abîmé quitte les copies", lambda: not os.path.exists(avant["abime"]), 600)
    attendre("fin du ménage", lambda: "ménage de « coffre »" in sh("journalctl -u ruche"), 600)
    verrous(cle)
    pareil(f"export de la base, à l'octet ({len(export)} octets)", hashlib.sha256(export).hexdigest(), hashlib.sha256(encore).hexdigest())
    print(restic(["check", "--read-data"], cle).decode())
    print("\n✓ tout est passé")


if __name__ == "__main__":
    if sys.argv[1] == "images":
        telecharger(sys.argv[2])
    elif sys.argv[1] == "deux":
        deux(sys.argv[2])
    elif sys.argv[1] == "registre":
        registre(sys.argv[2])
    else:
        outils()
        try:
            {"ancien": ancien, "neuf": neuf}[sys.argv[1]]()
        except BaseException:
            print(sh("ruche status; for s in base cache fichiers; do ruche logs $s -n perso/site; done; journalctl -u ruche -n 40", None))
            raise
