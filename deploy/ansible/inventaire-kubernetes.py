#!/usr/bin/env python3
"""Inventaire en lecture seule d'un Kubernetes, avant de passer à Ruche.

Liste ce qu'il faudra recréer, et ce que Ruche ne sait pas encore reprendre.
Des secrets et des variables, il n'écrit que les noms, jamais les valeurs.

    sudo python3 inventaire-kubernetes.py > inventaire.md
"""

import json
import os
import re
import shutil
import subprocess
import sys

SYSTEME = {"kube-system", "kube-public", "kube-node-lease"}
KUBECONFIGS = [
    "/etc/rancher/k3s/k3s.yaml",
    "/etc/rancher/rke2/rke2.yaml",
    "/etc/kubernetes/admin.conf",
    "/root/.kube/config",
]
CHARGES = "deployments,statefulsets,daemonsets,cronjobs"


def commande():
    os.environ["PATH"] += ":/usr/local/bin:/snap/bin:/var/lib/rancher/rke2/bin"
    for c in (["kubectl"], ["k3s", "kubectl"], ["microk8s", "kubectl"]):
        if shutil.which(c[0]):
            break
    else:
        sys.exit("kubectl introuvable : lancez ce script sur le nœud Kubernetes")
    config = next((k for k in KUBECONFIGS if os.path.exists(k)), None)
    if config and "KUBECONFIG" not in os.environ and c[0] != "microk8s":
        c += ["--kubeconfig", config]
    return c


KUBECTL = commande()


def kubectl(*args, obligatoire=False):
    r = subprocess.run([*KUBECTL, *args], capture_output=True, text=True, check=False)
    if r.returncode and obligatoire:
        sys.exit(f"kubectl {' '.join(args)} : {r.stderr.strip()}")
    return r.stdout if r.returncode == 0 else ""


def objets(types, obligatoire=False):
    brut = kubectl("get", types, "-A", "-o", "json", obligatoire=obligatoire)
    tous = json.loads(brut)["items"] if brut else []
    return [o for o in tous if o["metadata"].get("namespace") not in SYSTEME]


def nom(o):
    return f"{o['metadata'].get('namespace', '-')}/{o['metadata']['name']}"


def octets(chemin):
    r = subprocess.run(["du", "-shx", chemin], capture_output=True, text=True, check=False)
    return r.stdout.split()[0] if r.stdout else "taille inconnue"


def manques(o, pod):
    """Ce que Ruche ne sait pas reprendre tel quel."""
    kind, out = o["kind"], []
    if kind == "CronJob":
        out.append("tâche planifiée")
    if kind == "DaemonSet":
        out.append("DaemonSet (agent de nœud)")
    if (o["spec"].get("replicas") or 0) > 1:
        out.append(f"{o['spec']['replicas']} instances (Ruche en lance une)")
    if len(pod["containers"]) > 1:
        out.append("plusieurs conteneurs dans un pod : un service chacun")
    if pod.get("initContainers"):
        out.append("conteneur d'initialisation")
    if pod.get("imagePullSecrets"):
        out.append("registre privé")
    if pod.get("hostNetwork") or pod.get("hostPID"):
        out.append("accès au réseau ou aux processus de l'hôte")
    for c in pod["containers"]:
        if c.get("command") or c.get("args"):
            out.append(f"commande de démarrage personnalisée ({c['name']})")
        if (c.get("securityContext") or {}).get("privileged"):
            out.append(f"conteneur privilégié ({c['name']})")
    for v in pod.get("volumes") or []:
        if "configMap" in v:
            out.append(f"fichier de configuration monté ({v['configMap'].get('name')})")
    return out


def charges():
    print("\n## Services\n")
    for o in objets(CHARGES, obligatoire=True):
        spec = o["spec"].get("jobTemplate", o)["spec"]
        pod = spec["template"]["spec"]
        print(f"- **{nom(o)}** ({o['kind']})")
        for c in pod["containers"]:
            ports = ", ".join(f"{p['containerPort']}/{p.get('protocol', 'TCP')}" for p in c.get("ports") or [])
            print(f"  - image `{c['image']}`" + (f", ports {ports}" if ports else ""))
            if c.get("env"):
                print(f"  - variables : {', '.join(e['name'] for e in c['env'])}")
        for v in pod.get("volumes") or []:
            if "persistentVolumeClaim" in v:
                print(f"  - volume `{v['persistentVolumeClaim']['claimName']}`")
            elif "hostPath" in v:
                print(f"  - dossier de l'hôte `{v['hostPath']['path']}`")
        for m in manques(o, pod):
            print(f"  - ⚠ à adapter : {m}")


def donnees():
    print("\n## Données à copier si vous voulez les garder\n")
    vus = False
    for v in objets("persistentvolumes"):
        s, ref = v["spec"], v["spec"].get("claimRef") or {}
        chemin = (s.get("local") or s.get("hostPath") or {}).get("path")
        ou = f"`{chemin}` ({octets(chemin)})" if chemin and os.path.isdir(chemin) else "hors de ce disque"
        print(f"- {ref.get('namespace', '-')}/{ref.get('name', '-')} : {ou}")
        vus = True
    if not vus:
        print("Aucun volume persistant.")


def entrees():
    print("\n## Entrées\n")
    for i in objets("ingresses"):
        for r in i["spec"].get("rules") or []:
            print(f"- {r.get('host', '(tout nom)')} → {nom(i)}")
    for i in objets("ingressroutes.traefik.io") + objets("ingressroutetcps.traefik.io"):
        for r in i["spec"].get("routes") or []:
            noms = re.findall(r"`([^`]+)`", r.get("match", ""))
            print(f"- {', '.join(noms)} → {nom(i)}")
    for i in objets("httproutes.gateway.networking.k8s.io"):
        print(f"- {', '.join(i['spec'].get('hostnames') or ['(tout nom)'])} → {nom(i)}")
    for s in objets("services"):
        if s["spec"].get("type") in ("NodePort", "LoadBalancer"):
            ports = ", ".join(f"{p['port']}/{p.get('protocol', 'TCP')}" for p in s["spec"]["ports"])
            print(f"- port ouvert sans nom de domaine : {nom(s)} ({ports})")


def secrets():
    print("\n## Secrets et configurations (noms seulement)\n")
    # Le gabarit ne sort que les noms : les valeurs ne quittent pas kubectl.
    gabarit = (
        '{{range .items}}{{.metadata.namespace}}|{{.metadata.name}}|{{.type}}|'
        '{{range $k, $v := .data}}{{$k}} {{end}}{{"\\n"}}{{end}}'
    )
    for ligne in kubectl("get", "secrets", "-A", "-o", f"go-template={gabarit}").splitlines():
        ns, n, genre, cles = ligne.split("|", 3)
        if ns not in SYSTEME and not genre.startswith(("helm.sh/", "kubernetes.io/service-account")):
            print(f"- secret {ns}/{n} : {', '.join(cles.split())}")
    for c in objets("configmaps"):
        if c["metadata"]["name"] != "kube-root-ca.crt":
            print(f"- configuration {nom(c)} : {', '.join(c.get('data') or {})}")


if __name__ == "__main__":
    print("# Inventaire Kubernetes")
    charges()
    donnees()
    entrees()
    secrets()
