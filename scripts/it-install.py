#!/usr/bin/env python3
"""Essaie `ruche install` et `ruche uninstall` pour de vrai, sur une machine JETABLE.

Installe par la ligne de commande publique (servie en local), met à jour, retire,
réinstalle puis efface, avec un service qui tourne et un volume chiffré.

    sudo python3 it-install.py DOSSIER        DOSSIER : install.sh, ruche-<arch>, SHA256SUMS

Demande python3-pexpect, busybox et systemd.
"""

import base64
import glob
import gzip
import hashlib
import hmac
import http.client
import http.server
import io
import json
import os
import platform
import re
import signal
import subprocess
import sys
import tarfile
import threading
import time

import pexpect

BIN = "/usr/local/bin/ruche"
IMG = "/var/lib/ruche.img"
BASH = "/etc/bash_completion.d/ruche"
ZSH = "/usr/local/share/zsh/site-functions/_ruche"
CONF = "/etc/systemd/system/ruche.service.d/reglages.conf"
UNITE_ENTREE = "/etc/systemd/system/ruche-entree.service"
PORT, REGISTRE = 8099, 8098
# La version que `ruche update` trouve, et ses fichiers.
DERNIERE, SUIVANTE = "v99.0.0", "/root/ruche-suivante"
# Secondes passées sans `ruche` ; 60 pour un essai plus long.
ABSENCE = int(os.environ.get("ABSENCE", "15"))
# Des runners de GitHub tiennent déjà 127.0.0.2:443 : écouter partout y est impossible.
HTTPS = "--https 127.0.0.1:443"
UNE_LIGNE = (
    f"cat {{}}/install.sh | RUCHE_URL=http://127.0.0.1:{PORT} "
    f"{sys.executable} {os.path.abspath(__file__)} --comme-sudo-rs sh -s --"
)


def comme_sudo_rs(cmd):
    """Lance `cmd` comme le sudo d'Ubuntu 25.10 et suivants quand son entrée est un tube.

    La commande part en arrière-plan du terminal. Quand elle veut le lire, le noyau arrête
    tout son groupe, et sudo-rs ne réveille que le processus qu'il a lancé."""
    pid = os.fork()
    if pid == 0:
        os.setpgid(0, 0)
        os.execvp(cmd[0], cmd)
    signal.signal(signal.SIGTTOU, signal.SIG_IGN)
    while True:
        _, etat = os.waitpid(pid, os.WUNTRACED)
        if not os.WIFSTOPPED(etat):
            sys.exit(os.waitstatus_to_exitcode(etat))
        with open("/dev/tty", "rb") as tty:
            os.tcsetpgrp(tty.fileno(), pid)
        os.kill(pid, signal.SIGCONT)


def sh(cmd, code=0, stdin=None):
    r = subprocess.run(cmd, shell=True, input=stdin, capture_output=True, text=True, check=False)
    assert code is None or r.returncode == code, f"{cmd} : code {r.returncode}\n{r.stdout}{r.stderr}"
    return r.stdout + r.stderr


def terminal(cmd):
    print(f"$ {cmd}", flush=True)
    t = pexpect.spawn("/bin/sh", ["-c", cmd], encoding="utf-8", timeout=180)
    t.logfile_read = sys.stdout
    return t


def fin(t, code=0):
    t.expect(pexpect.EOF)
    t.close()
    assert t.exitstatus == code, f"code {t.exitstatus}, attendu {code}"
    return t.before


def attendre(quoi, f, delai=120):
    fin_a = time.time() + delai
    while time.time() < fin_a:
        if f():
            return
        time.sleep(1)
    raise AssertionError(f"toujours pas : {quoi}\n" + sh("ruche status; ruche logs -l 30", None))


def servir(dossier):
    class Depot(http.server.SimpleHTTPRequestHandler):
        """`latest/download/<fichier>` et `download/<version>/<fichier>`, comme GitHub."""

        def do_GET(self):
            if self.path != "/latest":
                return super().do_GET()
            self.send_response(302)
            self.send_header("Location", f"http://127.0.0.1:{PORT}/tag/{DERNIERE}")
            self.send_header("Content-Length", "0")
            self.end_headers()

        def translate_path(self, path):
            d = SUIVANTE if path.startswith(f"/download/{DERNIERE}/") else dossier
            return os.path.join(d, os.path.basename(path))

        def log_message(self, *a):
            pass

    s = http.server.ThreadingHTTPServer(("127.0.0.1", PORT), Depot)
    threading.Thread(target=s.serve_forever, daemon=True).start()


def registre():
    """Registre d'une seule image : busybox et ses bibliothèques."""
    busybox = next(p for p in ("/bin/busybox", "/usr/lib/initramfs-tools/bin/busybox") if os.path.exists(p))
    fichiers = {"bin/busybox": busybox}
    ldd = subprocess.run(["ldd", busybox], capture_output=True, text=True, check=False).stdout
    for lib in re.findall(r"(/\S+) \(0x", ldd):
        fichiers[lib.lstrip("/")] = os.path.realpath(lib)
    brut = io.BytesIO()
    with tarfile.open(fileobj=brut, mode="w") as t:
        for nom, src in fichiers.items():
            i = tarfile.TarInfo(nom)
            i.size, i.mode = os.path.getsize(src), 0o755
            with open(src, "rb") as f:
                t.addfile(i, f)
    blobs = {}

    def blob(b, media):
        d = "sha256:" + hashlib.sha256(b).hexdigest()
        blobs[d] = b
        return {"mediaType": media, "digest": d, "size": len(b)}

    arch = {"x86_64": "amd64", "aarch64": "arm64"}[platform.machine()]
    config = {
        "architecture": arch,
        "os": "linux",
        "config": {"User": "1000:1000", "Entrypoint": ["/bin/busybox"]},
        "rootfs": {"type": "layers", "diff_ids": ["sha256:" + hashlib.sha256(brut.getvalue()).hexdigest()]},
    }
    oci = "application/vnd.oci.image."
    manifeste = {
        "schemaVersion": 2,
        "mediaType": oci + "manifest.v1+json",
        "config": blob(json.dumps(config).encode(), oci + "config.v1+json"),
        "layers": [blob(gzip.compress(brut.getvalue()), oci + "layer.v1.tar+gzip")],
    }
    empreinte = blob(json.dumps(manifeste).encode(), oci + "manifest.v1+json")["digest"]

    class R(http.server.BaseHTTPRequestHandler):
        def do_GET(self):
            b = blobs.get(self.path.rsplit("/", 1)[-1])
            self.send_response(200 if b else 404)
            if "/manifests/" in self.path:
                self.send_header("Content-Type", oci + "manifest.v1+json")
            self.send_header("Content-Length", str(len(b or b"")))
            self.end_headers()
            if self.command == "GET":
                self.wfile.write(b or b"")

        do_HEAD = do_GET

        def log_message(self, *a):
            pass

    s = http.server.ThreadingHTTPServer(("127.0.0.1", REGISTRE), R)
    threading.Thread(target=s.serve_forever, daemon=True).start()
    return f"essai.local/boite@{empreinte}"


def verrouille():
    return json.loads(sh("ruche status --json"))["verrouille"]


# Un site, avec une réponse qui dure plus longtemps que l'absence de `ruche`.
SITE = f"""cd /tmp; /bin/busybox mkdir -p w/cgi-bin; echo ok > w/f
{{
  echo '#!/bin/busybox sh'
  echo 'printf "Content-Type: text/plain\\r\\n\\r\\n"'
  echo 'for i in $(/bin/busybox seq {ABSENCE + 8}); do /bin/busybox dd if=/dev/zero bs=64k count=1 2>/dev/null; /bin/busybox sleep 1; done'
}} > w/cgi-bin/long
/bin/busybox chmod 755 w/cgi-bin/long
exec /bin/busybox httpd -f -p 8080 -h /tmp/w"""
# Joint le site par son nom, sans cesse, et note ce qu'il obtient.
VOISIN = "while :; do /bin/busybox wget -T 3 -qO- http://site:8080/f || echo perdu; /bin/busybox sleep 1; done > /tmp/vu 2>/dev/null"


def service(nom, image, script, suite):
    return f'''kind = "service"
name = "{nom}"
namespace = "a/b"
args = {json.dumps(["sh", "-c", script])}
[image]
ref = "{image}"
[resources]
cpu = "100m"
memory = "32Mi"
{suite}'''


def objets(image):
    os.makedirs("/tmp/objets", exist_ok=True)
    tete = 'api = "ruche/v1"\n'
    sonde = '[probe]\nexec = ["/bin/busybox", "true"]\ninterval = "1s"\n'
    temoin = "echo lancement >> /data/f; while read l; do echo $l; done < /data/f; exec /bin/busybox sleep 100000"
    for nom, texte in {
        # Pas de certificat dans cet essai : le site répond aussi sans chiffrer.
        "0.toml": 'kind = "policy"\nname = "serveur"\nnamespace = "plateforme"\nhsts = false\n',
        "1.toml": 'kind = "namespace"\nname = "a"\nnamespace = "plateforme"\nregistres = ["essai.local"]\ndomaines = ["essai.test"]\n[images]\nniveau = "compat"\n',
        "2.toml": 'kind = "namespace"\nname = "b"\nnamespace = "a"\n',
        "3.toml": service("temoin", image, temoin, sonde + '[volumes.data]\npath = "/data"\nsize = "64Mi"\n'),
        "4.toml": service("site", image, SITE, '[probe]\nhttp = "/f"\nport = 8080\n').replace("args", "ports = [8080]\nargs", 1),
        "5.toml": service("voisin", image, VOISIN, sonde),
        "6.toml": 'kind = "porte"\nname = "site"\nnamespace = "a/b"\n[ecoute]\ntype = "https"\nhote = "essai.test"\nchemin = "/"\nhttp = "clair"\n[vers]\nservice = "site"\nport = 8080\n',
    }.items():
        with open(f"/tmp/objets/{nom}", "w", encoding="utf-8") as f:
            f.write(tete + texte)
    print(sh("ruche apply -f /tmp/objets"))


def lancements():
    return sh("ruche logs temoin -n a/b", None).count("lancement")


def pret():
    s = json.loads(sh("ruche status --json"))["services"]
    return all(any(i["etat"] == "prête" for i in x["instances"]) for x in s)


def taille_imposee():
    """Le plafond du volume est en vigueur, si le noyau de cette machine le permet."""
    possible = subprocess.run(["modprobe", "-q", "quota_v2"], check=False).returncode == 0
    attendre("avertissement à jour", lambda: ("taille non imposée" in sh("ruche status")) != possible)
    print(f"-- taille imposée : {'oui' if possible else 'non, noyau sans quota_v2'}")


def pid():
    """Le processus du service : le même tant que le conteneur n'est pas relancé."""
    return sh("pgrep -fx '/bin/busybox sleep 100000'").split()


def publier(abime=False):
    """Une version suivante : ce programme, un octet en plus, qui se dit en 99.0.0."""
    os.makedirs(SUIVANTE, exist_ok=True)
    vrai, nom = f"{SUIVANTE}/vrai", f"ruche-{platform.machine()}"
    with open(BIN, "rb") as f, open(vrai, "wb") as g:
        g.write(f.read() + b"\0")
    os.chmod(vrai, 0o755)
    script = f'#!/bin/sh\n[ "$1" = --version ] && echo "ruche {DERNIERE[1:]}" && exit\nexec {vrai} "$@"\n'
    with open(f"{SUIVANTE}/{nom}", "w", encoding="utf-8") as f:
        f.write(script)
    cle = f"{SUIVANTE}/cle"
    if not os.path.exists(cle):
        sh(f"ssh-keygen -q -t ed25519 -N '' -f {cle}")
    ici = sh("ruche --version").split()[1].rsplit(".", 1)[0]
    sh(
        f"cd {SUIVANTE} && rm -f FICHE.sig && printf 'version {DERNIERE[1:]}\\ndepuis {ici}\\n' > FICHE"
        f" && sha256sum {nom} >> FICHE && ssh-keygen -q -Y sign -f cle -n ruche-version FICHE"
    )
    if abime:
        sh(f"echo >> {SUIVANTE}/{nom}")


def ouvert(voulu=True):
    """Ruche répond, et il est déverrouillé (ou verrouillé)."""
    r = subprocess.run("ruche status --json", shell=True, capture_output=True, text=True, check=False)
    return r.returncode == 0 and json.loads(r.stdout)["verrouille"] != voulu


def demon(service="ruche"):
    return int(sh(f"systemctl show -p MainPID --value {service}"))


def planter_entree():
    avant = demon("ruche-entree")
    sh(f"kill -KILL {avant}")
    attendre("entrée relancée", lambda: demon("ruche-entree") not in (0, avant), 30)


def planter(signal="KILL"):
    """Tue Ruche, puis attend que systemd en ait lancé un autre."""
    avant = demon()
    sh(f"kill -{signal} {avant}")
    attendre("Ruche relancé", lambda: demon() not in (0, avant), 30)


def arret_voulu():
    sh("systemctl stop ruche; systemctl start ruche")
    attendre("Ruche verrouillé", lambda: ouvert(False), 30)


def visiter(port, geste):
    """Ouvre le site 20 fois par seconde pendant `geste` ; renvoie les visites ratées."""
    vus = []

    def visite():
        debut = time.time()
        try:
            c = http.client.HTTPConnection("127.0.0.1", port, timeout=20)
            c.request("GET", "/f", headers={"Host": "essai.test"})
            r = c.getresponse()
            lu = r.read()
            quoi = "" if r.status == 200 and lu == b"ok\n" else f"code {r.status}"
        except (OSError, http.client.HTTPException) as e:
            quoi = repr(e)
        vus.append((debut, time.time() - debut, quoi))

    def repond():
        visite()
        return vus.pop()[2] == ""

    attendre("site ouvert", repond, 30)
    visites, fini, moment = [], None, None
    while fini is None or time.time() < fini + 1.5:
        visites.append(threading.Thread(target=visite))
        visites[-1].start()
        if len(visites) == 10:
            moment = time.time()
            geste()
            fini = time.time()
        time.sleep(0.05)
    for v in visites:
        v.join()
    rates = [(d - moment, q) for d, _, q in vus if q]
    print(f"-- {len(vus)} visites, {len(rates)} ratée(s) {rates}, attente la plus longue {max(a for _, a, _ in vus):.1f} s")
    return rates


def lire_part(texte):
    brut = texte.removeprefix("RUCHE1-").replace("-", "")
    return base64.b32decode(brut + "=" * (-len(brut) % 8))[:-4]


def cle_maitre(parts):
    """Refait la clé, comme Ruche avec 2 parts (Shamir dans GF(256))."""

    def fois(a, b):
        r = 0
        while b:
            r, a, b = r ^ (a if b & 1 else 0), (a << 1) ^ (0x11B if a & 0x80 else 0), b >> 1
        return r

    def avec(p, q):
        inverse = next(i for i in range(1, 256) if fois(i, p[0] ^ q[0]) == 1)
        a, b = fois(q[0], inverse), fois(p[0], inverse)
        return bytes(fois(x, a) ^ fois(y, b) for x, y in zip(p[1:], q[1:], strict=True))

    a, b, c = map(lire_part, parts)
    cle = avec(a, b)
    assert len(cle) == 32 and cle == avec(b, c), "clé mal refaite : essai sans valeur"
    return cle


def memoire(pid):
    """Toute la mémoire lisible d'un processus."""
    lu = b""
    with open(f"/proc/{pid}/maps", encoding="utf-8") as m, open(f"/proc/{pid}/mem", "rb", 0) as f:
        for zone in m:
            plage, droits = zone.split()[:2]
            debut, fin_z = (int(x, 16) for x in plage.split("-"))
            if "r" in droits:
                try:
                    f.seek(debut)
                    lu += f.read(fin_z - debut)
                except (OSError, OverflowError):
                    pass
    return lu


def entree(parts):
    print("== l'entrée : sans root, sans la clé maître, sans les données")
    p = demon("ruche-entree")
    etat = dict(x.split(":\t", 1) for x in open(f"/proc/{p}/status", encoding="utf-8").read().splitlines() if ":\t" in x)
    assert etat["Uid"].split()[0] != "0" and int(etat["CapEff"], 16) == 1 << 10 == int(etat["CapBnd"], 16), etat
    assert etat["Seccomp"] == "2" and etat["NoNewPrivs"] == "1", etat
    lue = memoire(p)
    assert b"essai.test" in lue, "mémoire mal lue : essai sans valeur"
    assert cle_maitre(parts) not in lue
    assert "ermission" in sh(f"nsenter -t {p} -m -S $(id -u ruche-entree) ls /var/lib/ruche", None)
    # Elle rend ce fichier au seul compte de l'entrée.
    assert sh("stat -c '%a %U' /run/ruche/entree.sock") == "600 ruche-entree\n"
    assert int(etat["RssAnon"].split()[0]) < 6 << 10, etat["RssAnon"]
    print(f"-- mémoire propre : {etat['RssAnon'].strip()}")


def telecharger(port):
    """Commence une réponse de `ABSENCE` + 8 secondes."""
    c = ["curl", "-sS", "-H", "Host: essai.test", "-o", "/dev/null", "-w", "%{http_code} %{size_download}"]
    return subprocess.Popen([*c, f"http://127.0.0.1:{port}/cgi-bin/long"], stdout=subprocess.PIPE, text=True)


def entier(long):
    recu = long.communicate(timeout=ABSENCE + 60)[0]
    assert recu == f"200 {(ABSENCE + 8) * 65536}", recu


def sans_ruche(port):
    print("== `ruche` arrêté : les sites, les noms et un long téléchargement continuent")
    vu = glob.glob("/proc/[0-9]*/root/tmp/vu")[0]

    def vus():
        with open(vu, encoding="utf-8") as f:
            return f.read().split()

    long = telecharger(port)

    def arret():
        sh("systemctl stop ruche")
        avant = len(vus())
        time.sleep(ABSENCE)
        assert demon() == 0
        noms = vus()[avant:]
        assert len(noms) > ABSENCE / 3 and set(noms) == {"ok"}, noms

    assert visiter(port, arret) == []
    entier(long)

    print("== l'entrée plante aussi, `ruche` toujours arrêté : elle retrouve ses réglages")
    planter_entree()
    assert visiter(port, lambda: time.sleep(2)) == []

    print("== `ruche` revient verrouillé : les sites tiennent")
    assert visiter(port, lambda: (sh("systemctl start ruche"), attendre("Ruche verrouillé", lambda: ouvert(False), 30))) == []


def survie(parts):
    print("== mise à jour pendant des visites : aucune n'est refusée")
    port = int(re.search(r"--http 0\.0\.0\.0:(\d+)", open(CONF, encoding="utf-8").read())[1])
    relancer = lambda: subprocess.Popen(["systemctl", "restart", "ruche"])
    assert visiter(port, relancer) == []
    attendre("Ruche déverrouillé", ouvert, 30)
    entree(parts)
    assert "ruche-entree : en marche" in sh("ruche status")
    gardes = sh("systemd-analyze fdstore ruche-entree")
    assert "tcp-127.0.0.1_443" in gardes and f"tcp-0.0.0.0_{port}" in gardes and "udp-" in gardes, gardes

    print("== plantage pendant des visites : aucune n'est perdue")
    tuer = lambda: sh(f"kill -KILL {demon()}")
    assert visiter(port, tuer) == []
    attendre("Ruche déverrouillé", ouvert, 30)

    print("== plantage de l'entrée : au plus les visites en cours sont perdues")
    assert all(-0.5 < quand < 0.1 for quand, _ in visiter(port, planter_entree))
    assert "a planté une fois" in sh("ruche status")

    print("== plantages : déverrouillé sans aide, conteneur intact")
    avant = pid()
    for _ in range(12):
        planter()
        attendre("Ruche déverrouillé", ouvert, 30)
    assert "a planté 13 fois" in sh("ruche status"), sh("ruche status")
    assert pid() == avant
    assert sh("cat /var/lib/ruche/audit.log").count("plantage") == 13

    print("== aucun vidage mémoire, alors que cette machine en écrit")
    ancien = sh("cat /proc/sys/kernel/core_pattern")
    os.makedirs("/tmp/vidages")
    try:
        sh("echo /tmp/vidages/v.%p > /proc/sys/kernel/core_pattern")
        sh("ulimit -c unlimited; sh -c 'kill -ABRT $$'", None)
        assert len(os.listdir("/tmp/vidages")) == 1, "essai sans valeur : aucun vidage possible ici"
        sh(f"prlimit --core=unlimited:unlimited -p {demon()}")
        planter("ABRT")
        assert len(os.listdir("/tmp/vidages")) == 1, "la mémoire de Ruche est sur le disque"
    finally:
        with open("/proc/sys/kernel/core_pattern", "w", encoding="utf-8") as f:
            f.write(ancien)
    attendre("Ruche déverrouillé", ouvert, 30)

    print("== un conteneur lancé après une reprise ne reçoit rien")
    sh("ruche restart temoin -n a/b")
    attendre("nouveau conteneur", lambda: len(p := sh("pgrep -fx '/bin/busybox sleep 100000'", None).split()) == 1 and p != avant)
    fds = sh(f"ls -l /proc/{pid()[0]}/fd")
    assert "secretmem" not in fds and "socket" not in fds, fds

    print("== un binaire qui ne connaît pas la réserve ne démarre pas")
    sh(f"mv {BIN} {BIN}.vrai; printf '#!/bin/sh\\n[ \"$1\" = server ] && exec sleep 1000\\nexit 2\\n' > {BIN}; chmod 755 {BIN}")
    sh("systemctl restart ruche", 1)
    assert not sh("pgrep -fx 'sleep 1000'", None)
    sh(f"systemctl stop ruche; mv {BIN}.vrai {BIN}")

    print("== un arrêt voulu fait oublier la clé")
    sh("systemctl start ruche")
    attendre("Ruche verrouillé", lambda: ouvert(False), 30)
    sh("ruche unlock", 0, "\n".join(parts[:2]))
    attendre("entrée reliée", lambda: json.loads(sh("ruche status --json"))["entree"], 30)
    sans_ruche(port)
    sh("ruche unlock", 0, "\n".join(parts[:2]))
    assert "a planté" not in sh("ruche status")


def ordonner(neuf):
    """Ce que fait le démon à qui le maître ordonne une mise à jour, une fois le programme reçu."""
    d = "/usr/local/bin/.ruche-avant"
    sh(f"rm -rf {d}; install -d -m 700 {d}; cp {BIN} {d}/ruche; cp /etc/systemd/system/ruche.service {UNITE_ENTREE} {d}/")
    sh(f"cp {CONF} {d}/reglages.conf; install -m 755 {neuf} {d}/neuf")
    with open("/var/lib/ruche/maj.json", "w", encoding="utf-8") as f:
        json.dump({"version": [99, 0, 0], "phase": "en_cours"}, f)
    sh(f"systemd-run --unit=ruche-maj --collect --quiet {d}/ruche __maj")

    def phase():
        with open("/var/lib/ruche/maj.json", encoding="utf-8") as f:
            return json.load(f)["phase"]

    attendre("fin de la mise à jour", lambda: phase() != "en_cours", 200)
    return phase()


def sur_ordre():
    print("== mise à jour ordonnée par le maître : un programme cassé est remplacé par l'ancien")
    poses = f"sha256sum {BIN} {CONF} {UNITE_ENTREE}"
    avant, empreinte = pid(), sh(poses)
    with open("/root/casse", "w", encoding="utf-8") as f:
        f.write(
            '#!/bin/sh\n[ "$1" = server ] && exec sleep 1000\n[ "$1" = install ] || exit 0\n'
            f"cp $0 {BIN}.n; mv {BIN}.n {BIN}; echo >> {CONF}; echo >> {UNITE_ENTREE}; systemctl daemon-reload; systemctl restart ruche ruche-entree; exit 1\n"
        )
    phase = ordonner("/root/casse")
    assert phase == {"echec": "le nouveau Ruche ne s'est pas installé"}, phase
    attendre("Ruche déverrouillé", ouvert, 30)
    attendre("entrée reliée", lambda: json.loads(sh("ruche status --json"))["entree"], 30)
    assert sh(poses) == empreinte and pid() == avant
    assert not sh("pgrep -fx 'sleep 1000'", None)

    print("== mise à jour ordonnée par le maître : réussie, sans parts")
    publier()
    assert ordonner(f"{SUIVANTE}/vrai") == "faite"
    assert ouvert() and sh(poses) != empreinte and pid() == avant


def doctor(*attendus):
    """`ruche doctor` annonce ces problèmes et aucun autre, sans jamais traîner."""
    debut = time.time()
    r = subprocess.run(["ruche", "doctor", "--json"], capture_output=True, text=True, check=False)
    duree = time.time() - debut
    vus = {c["code"] for c in json.loads(r.stdout)["constats"] if c["code"].startswith("R")}
    # essai.test n'existe pas : Let's Encrypt finit par refuser son certificat.
    assert vus - {"R1640"} == set(attendus), f"attendu {attendus}\n" + sh("ruche doctor --detail", None)
    assert duree < 15 and (r.returncode == 2) == bool(vus), (duree, r.returncode)
    print(f"-- {duree:.1f} s\n" + sh("ruche doctor", None))


def repond():
    return subprocess.run(["ruche", "status"], capture_output=True, check=False).returncode == 0


def essais():
    """Les essais réels passent sur une machine saine, et ne laissent rien."""
    def codes(cmd):
        debut = time.time()
        r = subprocess.run(["ruche", "test", *cmd, "--json"], capture_output=True, text=True, check=False)
        print(f"-- ruche test {' '.join(cmd)} : {time.time() - debut:.1f} s\n{r.stdout}{r.stderr}")
        return {c["code"] for c in json.loads(r.stdout)["constats"]}

    # Un disque de machine virtuelle partagée peut être lent.
    assert codes(["disque"]) <= {"W1623"}
    # essai.test n'a pas d'adresse, et Let's Encrypt est détourné ci-dessous.
    assert codes(["reseau"]) == {"R1626", "W1624"}
    assert not [n for n in os.listdir("/sys/class/net") if n.startswith("rt-")]
    assert os.listdir("/run/ruche-essai") == ["verrou"]
    # Un tour des contrôles réguliers du démon.
    tour = json.loads(sh("ruche __sante ronde-smart /var/lib/ruche"))
    assert not [c for c, _ in tour["constats"] if c.startswith("R")], tour


def moniteur():
    """`ruche monitor` mesure la machine et le service, et rend le terminal."""
    v = json.loads(sh("ruche monitor --json"))
    s = next(s for s in v["services"] if s["nom"] == "temoin")
    assert s["etat"] == "prêt" and s["memoire"] > 0 and s["cpu"] is not None, s
    assert 0 < v["machine"]["memoire"] < v["machine"]["memoire_max"], v["machine"]
    assert "a/b/temoin" in sh("ruche monitor --une-fois")
    t = terminal("ruche monitor; stty -a")
    t.setwinsize(20, 90)
    t.expect("a/b/temoin")
    t.send("\r")
    t.expect("mémoire")
    t.send("\x1b")
    t.expect("SERVICE")
    t.send("q")
    # Écran d'origine et saisie normale.
    t.expect_exact("\x1b[?1049l")
    assert " icanon" in fin(t)


def diagnostic(parts):
    """Chaque panne est nommée, et une machine saine n'en a aucune."""
    avant = pid()
    print("-- saine")
    doctor()
    moniteur()
    essais()
    print("-- démon figé")
    fige = demon()
    sh(f"kill -STOP {fige}")
    try:
        doctor("R1610")
    finally:
        sh(f"kill -CONT {fige}")
    attendre("le démon répond", repond)
    if os.path.exists("/usr/sbin/nft"):
        print("-- pare-feu effacé : remis tout seul")
        sh("nft delete table inet ruche")
        attendre("pare-feu remis", lambda: "table inet ruche" in sh("nft list tables"), 30)
        doctor()
    print("-- verrouillé")
    arret_voulu()
    doctor("R1611")
    print("-- arrêté")
    sh("systemctl stop ruche")
    doctor("R1610")
    print("-- entrée arrêtée")
    sh("systemctl stop ruche-entree; systemctl start ruche")
    attendre("le démon répond", repond)
    doctor("R1611", "R1615")
    sh("systemctl stop ruche; systemctl start ruche-entree")
    sh("systemctl start ruche")
    attendre("le démon répond", repond)
    sh("ruche unlock", 0, "\n".join(parts[:2]))
    attendre("service prêt", pret)
    sh("rm -f /tmp/sante.txt; ruche doctor --rapport /tmp/sante.txt", None)
    assert os.stat("/tmp/sante.txt").st_mode & 0o777 == 0o600
    assert pid() == avant


def effacer():
    t = terminal("ruche uninstall --effacer-donnees")
    t.expect("Tapez")
    t.sendline("effacer")
    fin(t)
    assert not os.path.exists(IMG) and not os.path.exists(BIN)


def remonter(ligne, parts):
    print("== serveur perdu, remonté depuis son disque de sauvegarde")
    sh("mkdir -p /mnt/coffre; mount -t tmpfs tmpfs /mnt/coffre")
    with open("/tmp/disque.toml", "w", encoding="utf-8") as f:
        f.write('api = "ruche/v1"\nkind = "disque"\nname = "coffre"\nnamespace = "plateforme"\ntype = "vm"\nmachine = "ici"\ndossier = "/mnt/coffre"\nusage = "sauvegarde"\ndefaut = true\n')
    sh("ruche apply -f /tmp/disque.toml")
    n = lancements()
    print(sh("ruche sauvegarde lancer"))
    effacer()
    t = terminal(f"{ligne} {HTTPS} --http 127.0.0.1:8999 --taille 2G --allow-unencrypted-disk")
    neuves = []
    for i in (1, 2, 3):
        t.expect(rf"part {i} : (\S+)")
        neuves.append(t.match[1])
    t.expect("rangées")
    t.sendline("")
    fin(t)
    t = terminal("ruche restaurer --machine --depuis /mnt/coffre")
    # Celles d'ici sont refusées, et redemandées.
    for deux in (neuves[:2], parts[1:]):
        t.expect("part 1 sur 2")
        t.sendline(deux[0])
        t.expect("part 2 sur 2")
        t.sendline(deux[1])
    t.expect("tapez son nom")
    for nom in ("site", "voisin"):
        assert re.search(rf"a/b/{nom} +aucune donnée à garder", t.before), t.before
    t.sendline(os.uname().nodename)
    dit = fin(t)
    assert "est remonté, avec 3 service(s)" in dit, dit
    # Seul `temoin` a un volume : lui seul revient à une copie.
    rendues = dit.replace("\r", "").split("Données revenues à leur copie du :\n")[1].split("\n\n")[0]
    assert re.fullmatch(r"  a/b/temoin : \d{4}-\d\d-\d\d [^\n]*\n?", rendues), dit
    assert not any(p in dit + sh("journalctl -u ruche; cat /var/lib/ruche/audit.log") for p in parts + neuves)
    attendre("service remonté sur son volume", lambda: pret() and lancements() == n + 1)
    conf = open(CONF, encoding="utf-8").read()
    assert "8999" not in conf and "--miroir essai.local" in conf, conf
    arret_voulu()
    sh("ruche unlock", 1, "\n".join(neuves[:2]))
    sh("ruche unlock", 0, "\n".join(parts[:2]))
    assert "R1711" in sh("ruche restaurer --machine --depuis /mnt/coffre", 1, "")


def code_du_telephone(secret):
    compteur = (int(time.time()) // 30).to_bytes(8, "big")
    h = hmac.new(base64.b32decode(secret + "=" * (-len(secret) % 8)), compteur, "sha1").digest()
    n = int.from_bytes(h[h[-1] & 15 :][:4], "big") & 0x7FFFFFFF
    return f"{n % 10**6:06}"


def publications():
    """Le démon cherche ses versions ici."""
    reglage = "/etc/systemd/system/ruche.service.d/essai.conf"
    with open(reglage, "w", encoding="utf-8") as f:
        f.write(f"[Service]\nEnvironment=RUCHE_URL=http://127.0.0.1:{PORT} RUCHE_CLES={SUIVANTE}/cle.pub\n")
    sh("systemctl daemon-reload && systemctl restart ruche")
    return reglage


def sans_ssh(ligne, dossier):
    """Le poste est ici un simple dossier personnel, avec sa clé."""
    poste = "/tmp/poste"
    os.makedirs(f"{poste}/run", mode=0o700)
    ruche = f"{dossier}/ruche-{platform.machine()}"
    env = f"env -u SUDO_USER HOME={poste} XDG_CONFIG_HOME={poste}/config XDG_RUNTIME_DIR={poste}/run {ruche}"
    phrase = "quatre mots sans rapport\n"
    cle = re.search(r"ruche-cle1\.\S+", sh(f"{env} cle creer", 0, phrase))[0]
    sh(f"{env} cle ouvrir", 0, phrase)

    print("== machine neuve mise en route depuis le poste")
    base = f"{ligne} {HTTPS} --taille 2G --allow-unencrypted-disk"
    assert "carte d'une machine" in sh(f"{base} --admin ruche1.abc", 2)
    r = sh(f"{base} --admin {cle}")
    print(r)
    assert "part " not in r
    ajout = re.search(r"ruche (cible add (\S+) \S+)", r)
    nom = ajout[2]
    empreinte = re.search(r"cette empreinte : (\S+)", r)[1]
    assert empreinte in sh(f"{env} {ajout[1]}")
    r = sh(f"{env} --sur {nom} status 2>&1", 1)
    assert "R1807" in r, r
    assert "attend sa clé" in sh("ruche doctor", 2)
    t = terminal("ruche install")
    assert ajout[1] in fin(t).replace("\r\n", "\n"), "relancer sur place continue d'attendre"
    t = terminal(f"{env} --sur {nom} init --personne alice")
    parts = []
    for i in (1, 2, 3):
        t.expect(rf"part {i} : (\S+)")
        parts.append(t.match[1])
    t.expect("rangées")
    t.sendline("")
    t.expect(r"secret  : (\S+)")
    secret = t.match[1]
    t.expect("Code affiché")
    t.sendline(code_du_telephone(secret))
    assert "est prête" in fin(t)
    assert "verrouillé" not in sh(f"{env} --sur {nom} status")
    assert "alice" in sh("ruche get personne")
    assert not any(p in sh("cat /var/lib/ruche/audit.log; journalctl -u ruche") for p in [*parts, secret])
    assert "a déjà sa clé maître" in sh(f"{base} --admin {cle}", 1)
    attendre("entrée à part reliée", lambda: "R1615" not in sh("ruche doctor", None))
    assert demon("ruche-entree")

    print("== mise à jour depuis le poste")
    publier()
    reglage = publications()
    attendre("Ruche a repris sa clé", ouvert)
    avant = demon()
    # Un code ne sert qu'une fois : attendre le suivant.
    time.sleep(31 - time.time() % 30)
    sh(f"{env} --sur {nom} mfa code", 0, code_du_telephone(secret))
    r = sh(f"{env} --sur {nom} update")
    print(r)
    assert f"est en Ruche {DERNIERE[1:]}" in r and demon() != avant and ouvert()
    attendre("fin inscrite", lambda: "maj-fin" in sh("cat /var/lib/ruche/audit.log"))
    os.remove(reglage)
    effacer()

    print("== machine neuve qui rejoint un cluster, sans terminal")
    ip = sh("hostname -I").split()[0]
    maitre = f"{ruche} --socket /tmp/maitre.sock"
    parts = re.findall(r"part \d : (\S+)", sh(f"{ruche} init --data /tmp/maitre"))
    p = subprocess.Popen(
        f"exec {maitre} server --data /tmp/maitre --sans-conteneurs --admin non --https {ip}:8443 --http 127.0.0.1:8088",
        shell=True,
    )
    try:
        attendre("maître démarré", lambda: "révision" in sh(f"{maitre} status", None))
        sh(f"{maitre} unlock", 0, "\n".join(parts[:2]))
        carte = sh(f"{maitre} node carte --adresse {ip}:8443").split()[0]
        assert "abîmée" in sh(f"{base} --rejoindre ruche1.abc", 1) and not os.path.exists(IMG)
        ouverte = base.replace(HTTPS, f"--https {ip}:443")
        r = sh(f"{ouverte} --rejoindre {carte}")
        print(r)
        assert "part " not in r
        sienne = re.search(r"node add <nom> (\S+)", r)[1]
        sh(f"{maitre} node add vps {sienne} --temoin")
        attendre("relié", lambda: "vps" in sh("ruche node", None))
        assert demon("ruche-entree")
        assert "vps" in sh(f"{ouverte} --rejoindre {carte}"), "relancer ne change rien"
        r = sh(f"ruche install {HTTPS.replace('127.0.0.1', ip).replace(':443', ':444')}", 0, "")
        assert "à jour" in r and "unlock" not in r, r

        print("== un témoin, toujours verrouillé, se met à jour sur demande")
        api = "curl -s --unix-socket /run/ruche/api.sock http://ruche/v1"
        reglage = publications()
        attendre("témoin relié", lambda: json.loads(sh(f"{api}/status", None) or "{}").get("temoin"))
        avant = demon()
        r = sh(f"""{api}/maj -d '{{"version": "{DERNIERE[1:]}"}}'""")
        assert r == "{}", r
        attendre("finie", lambda: '"en_cours"' not in (sh(f"{api}/maj", None) or '"en_cours"'), 200)
        r = sh(f"{api}/maj")
        assert '"faite"' in r and demon() != avant, r
        os.remove(reglage)
    finally:
        p.terminate()
        p.wait()
    effacer()


def main():
    assert not os.path.exists(BIN) and not os.path.exists(IMG), "Ruche est déjà là : machine jetable seulement"
    dossier = os.path.abspath(sys.argv[1])
    servir(dossier)
    image = registre()
    # Aucune demande de certificat ne doit sortir de cet essai.
    sh("echo 127.0.0.1 acme-v02.api.letsencrypt.org >> /etc/hosts")
    ligne = UNE_LIGNE.format(dossier)

    print("== refus : rien n'est modifié")
    r = sh(f"{ligne} {HTTPS}", 1)
    assert "R0004" in r and not os.path.exists(BIN) and not os.path.exists(IMG), r
    r = sh(f"{ligne} {HTTPS} --verifier --allow-unencrypted-disk")
    assert "Rien n'a été modifié" in r and not os.path.exists(BIN), r

    print("== installation en une commande")
    debut = time.time()
    t = terminal(f"{ligne} {HTTPS} --taille 2G --miroir essai.local=http://127.0.0.1:{REGISTRE}")
    t.expect("Continuer sur ce disque")
    t.sendline("o")
    parts = []
    for i in (1, 2, 3):
        t.expect(rf"part {i} : (\S+)")
        parts.append(t.match[1])
    t.expect("rangées")
    t.sendline("")
    assert "déverrouillé" in fin(t)
    print(f"-- {time.time() - debut:.0f} s")
    assert not verrouille()
    assert not any(p in sh("cat /var/lib/ruche/audit.log; journalctl -u ruche") for p in parts)

    objets(image)
    attendre("service prêt", pret)
    attendre("premier lancement", lambda: lancements() == 1)
    avant = pid()
    taille_imposee()
    print("== doctor")
    diagnostic(parts)

    print("== relance sans changement")
    t = terminal(ligne)
    assert "à jour" in fin(t)
    attendre("téléchargement effacé", lambda: not glob.glob("/usr/local/bin/.ruche-install.*"))
    assert not verrouille() and pid() == avant

    print("== mise à jour sans parts ni terminal, conteneurs intacts")
    assert "déverrouillé" in sh("ruche install --http 0.0.0.0:8881", 0, "")
    assert "8881" in open(CONF, encoding="utf-8").read()
    assert not verrouille() and pid() == avant
    assert "a planté" not in sh("ruche status")

    print("== mise à jour d'un Ruche verrouillé : parts fausses puis bonnes")
    arret_voulu()
    t = terminal(f"{ligne} --http 0.0.0.0:8880")
    t.expect("part 1 sur 2")
    t.sendline(parts[0])
    t.sendline(parts[0])
    t.expect("(?s)error|erreur")
    assert "8880" not in open(CONF, encoding="utf-8").read()
    t.expect("part 1 sur 2")
    t.sendline(parts[0])
    t.sendline(parts[2])
    assert "déverrouillé" in fin(t)
    conf = open(CONF, encoding="utf-8").read()
    assert "8880" in conf and "--miroir essai.local" in conf, conf
    assert not verrouille() and pid() == avant

    print("== ruche update")
    url = f"RUCHE_URL=http://127.0.0.1:{PORT}"
    empreinte = sh(f"sha256sum {BIN}")
    publier(abime=True)
    assert "Rien n'a été modifié" in sh(f"{url} ruche update --verifier")
    assert "signature" in sh(f"{url} ruche update", 1), "une autre clé que celles de Ruche"
    url = f"{url} RUCHE_CLES={SUIVANTE}/cle.pub"
    assert "empreinte" in sh(f"{url} ruche update", 1)
    assert "ne revient pas en arrière" in sh(f"{url} ruche update 0.0.1", 1)
    assert sh(f"sha256sum {BIN}") == empreinte and pid() == avant
    publier()
    portier, long = demon("ruche-entree"), telecharger(8880)
    maj = lambda: sh(f"{url} ruche update", 0, "")
    assert visiter(8880, maj) == []
    assert demon("ruche-entree") == portier, "entrée relancée alors qu'elle n'a pas changé"
    entier(long)
    assert sh(f"sha256sum {BIN}") != empreinte and not verrouille() and pid() == avant
    assert not os.path.exists("/usr/local/bin/.ruche-update")
    assert open(CONF, encoding="utf-8").read() == conf

    print("== une unité modifiée relance l'entrée")
    sh("echo '# autre' >> /etc/systemd/system/ruche-entree.service")
    assert "déverrouillé" in sh("ruche install", 0, "")
    assert demon("ruche-entree") not in (0, portier)

    print("== agrandir sans redémarrer")
    depuis = sh("systemctl show -p ActiveEnterTimestamp ruche")
    assert "agrandi" in sh("ruche install --taille 3G")
    assert os.path.getsize(IMG) == 3 << 30
    assert "ne se réduit pas" in sh("ruche install --taille 1G", 1)
    assert sh("systemctl show -p ActiveEnterTimestamp ruche") == depuis

    print("== sans terminal")
    assert "verrouillé" in sh("ruche install --http 0.0.0.0:80 --rester-verrouille")
    assert verrouille()
    assert "rien n'a été modifié" in sh("ruche install --http 0.0.0.0:81", 1, "")
    sh("ruche unlock", 0, "\n".join(parts[:2]))
    assert "déverrouillé" in sh("ruche install --http 0.0.0.0:81", 0, "\n".join(parts[:2]))

    sur_ordre()
    survie(parts)

    print("== disque disparu : refus, rien n'est créé à la place")
    sh(f"systemctl stop ruche; echo 1 > /sys/fs/cgroup/ruche/cgroup.kill; sleep 2; umount -R /var/lib/ruche; mv {IMG} {IMG}.loin")
    assert "R0019" in sh("ruche install", 1) and not os.path.exists(IMG)
    sh(f"mv {IMG}.loin {IMG}; systemctl start var-lib-ruche.mount ruche")

    print("== autocomplétion : `ruche install` remet à jour les scripts installés")
    sh("ruche completion zsh --installer")
    sh(f"echo ancien | tee {BASH} {ZSH}")
    sh("ruche install")
    assert sh(f"cat {BASH}") == sh("ruche completion bash")
    assert sh(f"cat {ZSH}") == sh("ruche completion zsh")

    print("== retrait, données gardées")
    assert "--oui" in sh("ruche uninstall", 1)
    print(sh("ruche uninstall --oui"))
    reste = sh(f"ls -d /sys/fs/cgroup/ruche /sys/class/net/r[bv]-* /etc/systemd/system/*ruche* /usr/local/bin/*ruche* /usr/local/bin/.ruche* {BASH} {ZSH} 2>/dev/null; grep /var/lib/ruche /proc/mounts", None)
    assert reste == "" and os.path.exists(IMG), reste
    sh("id ruche-entree", 1)
    assert "ruche" not in sh("ss -Hltnup")
    if os.path.exists("/usr/sbin/nft"):
        assert "table inet ruche" not in sh("nft list tables")

    print("== réinstallation : mêmes données, mêmes parts, quotas ajoutés à un ancien disque")
    sh(f"tune2fs -O ^quota,^project {IMG}")
    t = terminal(f"{ligne} {HTTPS} --allow-unencrypted-disk --miroir essai.local=http://127.0.0.1:{REGISTRE}")
    assert "ruche unlock" in fin(t)
    sh("ruche unlock", 0, "\n".join(parts[1:]))
    attendre("service relancé sur son volume", lambda: pret() and lancements() == 3)
    taille_imposee()

    remonter(ligne, parts)

    print("== retrait complet")
    effacer()

    sans_ssh(ligne, dossier)
    print("\n✓ tout est passé")


if __name__ == "__main__":
    if sys.argv[1] == "--comme-sudo-rs":
        comme_sudo_rs(sys.argv[2:])
    main()
