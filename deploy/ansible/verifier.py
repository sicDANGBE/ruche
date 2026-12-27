#!/usr/bin/env python3
"""Contrôle un serveur avant d'y installer Ruche, sans rien y modifier.

Écrit un objet JSON : {"bloque": [...], "attention": [...], "infos": [...]}.
Lancé par installer.yml ; utilisable seul :

    ssh -t serveur sudo python3 - --texte < verifier.py
"""

import argparse
import glob
import ipaddress
import json
import os
import platform
import re
import shutil
import socket
import subprocess

RESEAU = ipaddress.ip_network("10.88.0.0/16")  # crates/ruche-net/src/ipam.rs
PLAGE = range(30000, 30300)  # crates/ruche-net/src/ports.rs
NOYAU = (5, 19)  # crates/ruche-runtime/src/prereq.rs
KUBECONFIGS = [
    "/etc/rancher/k3s/k3s.yaml",
    "/etc/rancher/rke2/rke2.yaml",
    "/etc/kubernetes/admin.conf",
    "/root/.kube/config",
]
Gio = 1024**3
DONNEES = "/var/lib/ruche"
IMAGE = "/var/lib/ruche.img"  # ruche_disque par défaut


def lire(chemin):
    try:
        with open(chemin, encoding="utf-8", errors="replace") as f:
            return f.read().strip()
    except OSError:
        return ""


def lancer(*cmd, delai=20):
    """Sortie d'une commande, ou None si elle manque, échoue ou traîne."""
    try:
        r = subprocess.run(cmd, capture_output=True, text=True, timeout=delai, check=False)
    except (OSError, subprocess.TimeoutExpired):
        return None
    return r.stdout if r.returncode == 0 else None


def taille(texte):
    m = re.fullmatch(r"(\d+)([MGT])", texte)
    if not m:
        raise argparse.ArgumentTypeError("attendu : un nombre suivi de M, G ou T, comme 20G")
    return int(m[1]) * {"M": 1024**2, "G": Gio, "T": 1024 * Gio}[m[2]]


def systeme(c):
    distro = dict(re.findall(r'^(\w+)="?([^"\n]*)"?$', lire("/etc/os-release"), re.M))
    noyau, arch = platform.release(), platform.machine()
    c.info(f"{distro.get('PRETTY_NAME', 'Linux')}, noyau {noyau}, {arch}")
    if arch not in ("x86_64", "aarch64"):
        c.bloque(f"architecture {arch} : Ruche n'existe que pour x86_64 et aarch64")
    version = tuple(int(n) for n in re.findall(r"\d+", noyau)[:2])
    if version < NOYAU:
        c.bloque(f"noyau {noyau} trop ancien : il faut {NOYAU[0]}.{NOYAU[1]} ou plus récent")
    if not os.path.exists("/sys/fs/cgroup/cgroup.controllers"):
        c.bloque("cgroups v2 absents (systemd.unified_cgroup_hierarchy=1 au démarrage du noyau)")
    if not os.path.isdir("/run/systemd/system"):
        c.bloque("systemd absent")
    if lire("/proc/sys/user/max_user_namespaces") in ("", "0"):
        c.bloque("user namespaces désactivés (sysctl user.max_user_namespaces)")
    if not os.path.exists("/sys/fs/ext4/features/encryption"):
        c.attention("chiffrement ext4 non visible dans le noyau : si le montage échoue, il manque CONFIG_FS_ENCRYPTION")
    if lancer("getenforce") == "Enforcing\n":
        c.attention("SELinux actif : Ruche n'a jamais été essayé avec")


def chiffre(chemin):
    """Le dossier ou le disque est sur LUKS, directement ou sous LVM/RAID."""
    source = chemin if est_disque(chemin) else lancer("findmnt", "-no", "SOURCE", "--target", chemin) or ""
    types = lancer("lsblk", "-sno", "TYPE", source.strip().split("[")[0]) or ""
    return "crypt" in types


def est_disque(chemin):
    return chemin.startswith("/dev/")


def support_monte():
    """Fichier ou disque monté sur /var/lib/ruche, ou None."""
    source = (lancer("findmnt", "-no", "SOURCE", "--mountpoint", DONNEES) or "").strip()
    if source.startswith("/dev/loop"):
        return (lancer("losetup", "-nO", "BACK-FILE", source) or "").strip()
    return source or None


def support_prevu():
    """Fichier ou disque que l'unité de montage de Ruche attend, ou None sans installation."""
    return (lancer("systemctl", "show", "--property=What", "--value", "var-lib-ruche.mount") or "").strip() or None


def donnees_lisibles(c):
    try:
        for nom in os.listdir(DONNEES):
            chemin = os.path.join(DONNEES, nom)
            if os.path.isdir(chemin):
                os.listdir(chemin)
        if os.path.exists(f"{DONNEES}/state"):
            with open(f"{DONNEES}/master.check", "rb") as f:
                f.read()
    except OSError as e:
        c.bloque(
            f"les données de Ruche ne se lisent plus ({e}) : disque en panne, débranché ou plein."
            " Sauvegardez-les et réglez la cause avant toute mise à jour"
        )


def disque(c, o):
    monte = support_monte()
    if monte and os.path.realpath(monte) != os.path.realpath(o.disque):
        c.bloque(
            f"les données de Ruche sont sur {monte}, pas sur {o.disque} : le playbook ne les déplace pas."
            " Voir « Changer de disque » dans README.md, ou remettez ruche_disque"
        )
        return
    if monte:
        donnees_lisibles(c)
    elif prevu := support_prevu():
        # Installé, mais pas monté : ne jamais repartir d'un disque vide ou d'une vieille copie.
        if os.path.realpath(prevu) != os.path.realpath(o.disque):
            c.bloque(
                f"Ruche est installé sur {prevu}, qui n'est pas monté, et ruche_disque désigne {o.disque} :"
                " il repartirait avec d'autres données. Corrigez ruche_disque, ou voir « Changer de disque » dans README.md"
            )
            return
        if not os.path.exists(prevu):
            c.bloque(
                f"{prevu}, le disque de Ruche, a disparu : le playbook en créerait un vide."
                " Rebranchez-le ou remettez-le en place. S'il est perdu : `ansible-playbook desinstaller.yml`, puis réinstallez"
            )
            return
    if o.disque != IMAGE and os.path.exists(IMAGE) and not monte:
        c.bloque(
            f"un fichier-disque de Ruche existe déjà ({IMAGE}) : Ruche repartirait vide sur {o.disque}."
            " Déplacez-le (« Changer de disque » dans README.md), ou renommez-le s'il ne sert plus"
        )
        return

    dossier = o.disque if est_disque(o.disque) else os.path.dirname(o.disque)
    if not os.path.exists(dossier):
        c.bloque(f"{dossier} n'existe pas : créez-le ou montez son disque d'abord, ou corrigez ruche_disque")
        return
    if chiffre(dossier):
        c.info("disque chiffré (LUKS)")
    elif o.accepter_disque_non_chiffre:
        c.attention("disque non chiffré, accepté : l'état et les images de Ruche seront lisibles sur le disque")
    else:
        c.bloque(
            "disque non chiffré : les volumes et les secrets restent chiffrés par Ruche, pas le reste."
            " Pour l'accepter : ruche_accepter_disque_non_chiffre: true"
        )
    if est_disque(o.disque):
        disque_dedie(c, o.disque)
    else:
        fichier_disque(c, o, dossier)


def disque_dedie(c, chemin):
    contenu = lancer("wipefs", "--no-act", "--noheadings", "--output", "TYPE,LABEL", chemin)
    if contenu is None:
        c.bloque(f"{chemin} illisible : est-ce bien un disque ou un volume LVM ?")
    elif not contenu.strip():
        c.attention(f"{chemin} est vierge : il sera formaté pour Ruche")
    elif contenu.split() == ["ext4", "ruche"]:
        c.info(f"{chemin} porte déjà les données de Ruche, il sera gardé")
    else:
        c.bloque(f"{chemin} contient déjà quelque chose ({' '.join(contenu.split())}) : Ruche veut un disque vierge, pour lui seul")


def fichier_disque(c, o, dossier):
    actuel = os.path.getsize(o.disque) if os.path.exists(o.disque) else 0
    if actuel >= o.taille:
        c.info(f"{o.disque} existe déjà ({actuel // Gio} Gio), il sera gardé")
        if actuel > o.taille:
            c.attention("ruche_taille est plus petit que le fichier-disque : le playbook ne le réduit jamais")
        return
    u = shutil.disk_usage(dossier)
    ajout = o.taille - actuel
    reste = u.free - ajout
    verbe = f"passe de {actuel // Gio} à {o.taille // Gio}" if actuel else f"en réserve {o.taille // Gio}"
    c.info(f"disque : {u.free // Gio} Gio libres sur {u.total // Gio}, Ruche {verbe}")
    # kubelet expulse des pods sous 15 % libres (imagefs.available, valeur par défaut).
    if reste < u.total * 0.20:
        c.bloque(
            f"il resterait {max(reste, 0) // Gio} Gio libres sur {u.total // Gio}, il en faut 20 % :"
            " un disque presque plein gêne le serveur, et Kubernetes expulse des pods sous 15 %."
            " Libérez de la place, baissez ruche_taille ou changez ruche_disque"
        )


def memoire(c):
    m = re.search(r"MemAvailable:\s+(\d+)", lire("/proc/meminfo"))
    libre = int(m[1]) // 1024 if m else 0
    c.info(f"mémoire disponible : {libre} Mio")
    if libre < 1024:
        c.attention(
            f"{libre} Mio de mémoire disponibles : Kubernetes ne compte pas les conteneurs de Ruche,"
            " et peut expulser des pods si la mémoire manque"
        )


def ruche_ecoute(port):
    return any("ruche" in l for l in (lancer("ss", "-Htlnp", f"sport = :{port}") or "").splitlines())


def repond(port):
    """Quelqu'un répond sur ce port. Un simple `ss` ne suffit pas : un
    LoadBalancer ou un hostPort de Kubernetes détourne le port sans l'ouvrir."""
    adresses = {"127.0.0.1"}
    for a in json.loads(lancer("ip", "-j", "-4", "route", "get", "1.1.1.1") or "[]"):
        adresses.add(a.get("prefsrc", "127.0.0.1"))
    for a in adresses:
        try:
            with socket.create_connection((a, port), timeout=2):
                return True
        except OSError:
            continue
    return bool((lancer("ss", "-Htln", f"sport = :{port}") or "").strip())


def ports(c, o):
    for nom, port in (("ruche_https_port", o.https), ("ruche_http_port", o.http)):
        if ruche_ecoute(port):
            c.info(f"port {port} : tenu par Ruche")
        elif repond(port):
            c.bloque(f"port {port} déjà pris : arrêtez ce qui l'occupe, ou changez {nom}")
        else:
            c.info(f"port {port} libre")


def reseau(c):
    for r in json.loads(lancer("ip", "-j", "-4", "route", "show", "table", "all") or "[]"):
        dst, dev = r.get("dst", ""), r.get("dev", "?")
        if dst == "default" or dev.startswith("rb-"):
            continue
        try:
            n = ipaddress.ip_network(dst, strict=False)
        except ValueError:
            continue
        # Une route plus large (10.0.0.0/8 vers un VPN) ne gêne pas : les ponts
        # de Ruche, plus précis, passent devant.
        if n.subnet_of(RESEAU):
            c.bloque(f"la route {dst} ({dev}) est dans {RESEAU}, que Ruche utilise pour ses conteneurs")
            return


def pare_feu(c, o):
    regles = lancer("iptables", "-S") or ""
    nft = lancer("nft", "list", "ruleset") or ""
    ferme = (
        re.search(r"^-P (INPUT|FORWARD) DROP", regles, re.M)
        or re.search(r"hook (input|forward) [^}]*?policy drop", nft)
        or lancer("systemctl", "is-active", "firewalld")
    )
    if not ferme:
        return

    def accepte(chaine, motif):
        return re.search(rf"^-A \S*{chaine}\S* .*{motif}.*-j ACCEPT", regles, re.M | re.I)

    # Les deux sens : entrée (DNS et sorties des conteneurs) et traversée
    # (services d'un même projet, que Kubernetes fait passer par le pare-feu).
    interne = re.escape(f"-s {RESEAU} -d {RESEAU}")
    manque = []
    if not accepte("input", interne):
        manque.append(f"ufw allow from {RESEAU} to {RESEAU}")
    if not accepte("forward", interne):
        manque.append(f"ufw route allow from {RESEAU} to {RESEAU}")
    if not accepte("input", rf"--dport {o.https}\b"):
        manque.append(f"ufw allow {o.https}/tcp")
    if manque:
        c.attention(
            f"un pare-feu est actif et ces règles n'y ont pas été trouvées (écrites ici pour ufw) : {' ; '.join(manque)}"
        )
    else:
        c.info("pare-feu actif, règles de Ruche en place")


def kubernetes(c):
    traces = [p for p in ("/etc/kubernetes", "/etc/rancher", "/var/lib/kubelet", "/var/snap/microk8s") if os.path.exists(p)]
    if not traces:
        c.info("aucun Kubernetes trouvé")
        return
    c.info(f"Kubernetes présent ({', '.join(traces)})")
    ipvs = len(lire("/proc/net/ip_vs").splitlines()) > 3
    if glob.glob("/sys/class/net/cali*"):
        c.attention("Calico : vérifiez qu'il ne choisira pas un pont rb-* comme adresse du nœud (IP_AUTODETECTION_METHOD)")

    prefixe = next((p for p in (["kubectl"], ["k3s", "kubectl"], ["/var/lib/rancher/rke2/bin/kubectl"], ["microk8s", "kubectl"]) if shutil.which(p[0])), None)
    config = next((k for k in KUBECONFIGS if os.path.exists(k)), None)
    sortie = None
    if prefixe:
        sortie = lancer(*prefixe, *(["--kubeconfig", config] if config else []), "get", "services", "-A", "-o", "json", delai=60)
    if sortie is None:
        c.attention("services de Kubernetes illisibles (kubectl) : sans gravité s'il est arrêté pour de bon, sinon vérifiez qu'aucun NodePort n'est entre 30000 et 30299")
        return
    pris = []
    for s in json.loads(sortie)["items"]:
        nom = f"{s['metadata']['namespace']}/{s['metadata']['name']}"
        for p in s["spec"].get("ports") or []:
            if p.get("nodePort") in PLAGE:
                pris.append(f"{nom}:{p['nodePort']}")
        for ip in s["spec"].get("clusterIPs") or []:
            if ip != "None" and ipaddress.ip_address(ip) in RESEAU:
                c.bloque(f"le service Kubernetes {nom} ({ip}) est dans {RESEAU}, que Ruche utilise")
    if pris and ipvs:
        c.bloque(f"Ruche fermerait ces NodePort (30000 à 30299, kube-proxy en IPVS) : {', '.join(pris)}")
    elif pris:
        c.attention(f"NodePort dans la plage de Ruche (30000 à 30299), à surveiller : {', '.join(pris)}")


class Constats:
    def __init__(self):
        self.r = {"bloque": [], "attention": [], "infos": []}

    def bloque(self, m):
        self.r["bloque"].append(m)

    def attention(self, m):
        self.r["attention"].append(m)

    def info(self, m):
        self.r["infos"].append(m)


def main():
    a = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    a.add_argument("--https", type=int, default=443)
    a.add_argument("--http", type=int, default=80)
    a.add_argument("--disque", default=IMAGE)
    a.add_argument("--taille", type=taille, default="20G")
    a.add_argument("--accepter-disque-non-chiffre", action="store_true")
    a.add_argument("--texte", action="store_true", help="sortie lisible au lieu de JSON")
    o = a.parse_args()
    os.environ["PATH"] = os.environ.get("PATH", "") + ":/usr/local/bin:/usr/sbin:/sbin:/snap/bin"

    c = Constats()
    systeme(c)
    disque(c, o)
    memoire(c)
    ports(c, o)
    reseau(c)
    pare_feu(c, o)
    kubernetes(c)
    if o.texte:
        for cle, signe in (("infos", " "), ("attention", "!"), ("bloque", "✗")):
            for m in c.r[cle]:
                print(f"{signe} {m}")
    else:
        print(json.dumps(c.r, ensure_ascii=False))


if __name__ == "__main__":
    main()
