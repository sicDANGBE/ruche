# Installer Ruche avec Ansible

**Ce playbook ne sert plus à installer ni à mettre à jour Ruche.** Utilisez `ruche install`
puis `sudo ruche update`, sur le serveur : [guide d'installation](../../docs/guide-installation.md).
Les deux reprennent les données et les réglages d'une installation faite par le playbook.

Restent utiles ici : `relier.yml`, pour [relier des machines](../../docs/guide-cluster.md), et
[Remplacer un Kubernetes](#remplacer-un-kubernetes). La suite est gardée pour les
installations existantes.

Le playbook installe Ruche sur un ou plusieurs serveurs. Il ne modifie ni le
pare-feu, ni la partition racine, ni un Kubernetes en place, et s'arrête avant
toute modification s'il trouve un conflit.

- Serveur neuf : suivez les étapes 1 à 3.
- Ruche remplace Kubernetes : commencez par
  [Remplacer un Kubernetes](#remplacer-un-kubernetes).
- Ruche s'installe à côté : lisez aussi
  [À côté d'un Kubernetes](#à-côté-dun-kubernetes).

Sur votre poste : `ansible-core`, un accès SSH au serveur et, pour compiler
Ruche, Rust avec la cible musl (`rustup target add x86_64-unknown-linux-musl`,
paquet `musl-tools`). Sur le serveur : Linux 5.19 ou plus récent, systemd, Python 3.

## 1. Contrôler, sans rien modifier

```sh
cd deploy/ansible
cp inventaire.exemple.yml inventaire.yml     # puis l'adresse du serveur
ansible-playbook installer.yml --tags verifier
```

Ajoutez `-K` si le compte SSH passe par `sudo` avec un mot de passe. Le résultat
a trois listes : `bloque` empêche l'installation, `attention` est à lire,
`infos` décrit le serveur.

## 2. Installer

```sh
ansible-playbook installer.yml
```

Puis **sur le serveur, en root**. Ansible ne voit jamais les parts de la clé :

```sh
ruche init               # affiche 3 parts : rangez-les à 3 endroits
systemctl start ruche
ruche unlock             # 2 parts, une par ligne ; rien ne s'affiche
ruche status
```

Suivez ensuite le [guide de démarrage](../../docs/guide-demarrage.md) à partir de
l'étape 4.

| Sur le serveur | |
|---|---|
| `/usr/local/bin/ruche` | le binaire |
| `/var/lib/ruche.img`, monté sur `/var/lib/ruche` | toutes les données, dans un fichier de taille fixe (`ruche_taille`) : Ruche ne peut pas remplir le disque du serveur. `ruche_disque` le place ailleurs |
| `ruche.service`, `var-lib-ruche.mount` | les unités systemd |

## 3. Recevoir le HTTPS

Ruche écoute sur 443 et demande lui-même ses certificats à Let's Encrypt. Le
nom de domaine doit donc pointer vers le serveur, et le port 443 être joignable
depuis Internet : chez vous, redirigez-le depuis votre box. Sans certificat,
une `porte` ne répond pas en HTTPS.

## 4. Mettre à jour

Relancez `ansible-playbook installer.yml`. Vos services **continuent de
tourner** : conteneurs, volumes et secrets ne changent pas, `ruche restart` est
inutile. Si le binaire ou un réglage change, Ruche redémarre et revient déverrouillé :

| | Coupé |
|---|---|
| Services, liaisons entre eux, base de données | rien |
| Sites en HTTPS | quelques secondes |
| Sorties vers Internet (`envol`) | quelques secondes |
| Service qui tombe pendant ce temps | relancé dès que Ruche revient |

La première fois, depuis une version qui ne gardait pas la clé, il revient
**verrouillé** : lancez `ruche unlock` avec 2 parts. Il en va de même après chaque
redémarrage du serveur. Un nouveau pare-feu ne s'applique, lui aussi, qu'au déverrouillage.

Un service déjà lancé ne reçoit `HTTPS_PROXY` (ajouté après la première version)
qu'à son prochain `ruche restart` : à faire seulement s'il a un `envol` et
n'arrive pas à sortir.

Avant de toucher au serveur, le playbook s'arrête si le disque de Ruche n'est
plus celui de l'installation, a disparu ou ne se lit plus. Il ne repart jamais
d'un disque vide à la place du vôtre.

## 5. Donner plus de place à Ruche

Les données de Ruche sont à part pour qu'il ne puisse jamais remplir le disque
du système. Cet espace grandit **pendant que Ruche tourne**, sans arrêt ni
`ruche unlock`. Il ne se réduit pas.

| `ruche_disque` | Pour l'agrandir |
|---|---|
| un fichier (défaut, `/var/lib/ruche.img`) | augmentez `ruche_taille`, relancez le playbook |
| un volume LVM, **conseillé en production** | `lvextend -r -L +100G /dev/vg0/ruche` sur le serveur |
| un disque entier, agrandi chez l'hébergeur | relancez le playbook |

Avec LVM, un disque ajouté au serveur (ici `/dev/sdc`, vierge) rejoint l'espace de Ruche ainsi :

```sh
pvcreate /dev/sdc
vgextend vg0 /dev/sdc
lvextend -r -l +100%FREE /dev/vg0/ruche
```

Le volume repose alors sur les deux disques : si l'un meurt, les données sont
perdues. Il faut du RAID dessous, ou des sauvegardes ailleurs.

Pour un disque entier, donnez son nom stable (`/dev/disk/by-id/…`) : `/dev/sdb`
peut changer au redémarrage. Le playbook formate un disque vierge, et refuse
celui qui contient déjà autre chose.

### Changer de disque

Passer du fichier à un autre emplacement demande, lui, un arrêt des services et
un `ruche unlock`.

1. `ansible-playbook desinstaller.yml` : arrête tout, garde les données.
2. Sur le serveur, en root, selon la destination :

   ```sh
   # un fichier sur un autre disque
   cp --sparse=never /var/lib/ruche.img /srv/ssd/ruche.img
   # ou un volume LVM ou un disque vierge, au moins aussi grand que le fichier
   dd if=/var/lib/ruche.img of=/dev/vg0/ruche bs=4M conv=fsync status=progress
   ```

3. `mv /var/lib/ruche.img /var/lib/ruche.img.ancien`, à effacer une fois les
   services vérifiés.
4. Mettez le nouveau chemin dans `ruche_disque`, puis `ansible-playbook installer.yml`
   et `ruche unlock`. L'espace en plus est pris au passage.

### Limiter la taille des volumes

Le playbook prépare le disque pour que Ruche impose le `size` des volumes, sauf s'il
est déjà monté : une mise à jour n'arrête rien. Pour un disque installé avant cette
version, passez une fois par `desinstaller.yml`, `installer.yml` puis `ruche unlock`.
Détails et limites : [guide d'installation](../../docs/guide-installation.md#limiter-la-taille-des-volumes).

## 6. Relier les serveurs en cluster

`ansible-playbook relier.yml`, avec `ruche_maitre` dans l'inventaire :
[Relier plusieurs machines](../../docs/guide-cluster.md).

## 7. Retirer

```sh
ansible-playbook desinstaller.yml                                 # garde les données
ansible-playbook desinstaller.yml -e ruche_effacer_donnees=true   # efface tout, sans retour
```

## Remplacer un Kubernetes

Les services s'arrêtent à l'étape 3 et reviennent un par un à l'étape 5.

1. **Inventaire**, sur le nœud. Il ne modifie rien, et n'écrit que le nom des
   secrets et des variables, jamais leur valeur :

   ```sh
   sudo python3 inventaire-kubernetes.py > inventaire.md
   ```

   Les lignes « ⚠ à adapter » signalent ce que Ruche ne sait pas reprendre tel quel.

2. **Copiez hors du serveur ce que vous voulez garder** : un export de chaque base
   (`pg_dump`, `mysqldump`), les dossiers listés par l'inventaire, la valeur des
   secrets. Désinstaller Kubernetes efface ses volumes locaux.

3. **Retirez Kubernetes** : `k3s-uninstall.sh` pour k3s, `rke2-uninstall.sh` pour
   RKE2, `kubeadm reset` pour kubeadm, `snap remove microk8s` pour MicroK8s.
   Redémarrez ensuite le serveur, pour effacer ses règles réseau.

4. **Installez Ruche** : étapes 1 et 2 ci-dessus.

5. **Recréez les services**, un projet à la fois, puis rechargez les données :
   [Passer de Kubernetes à Ruche](../../docs/guide-depuis-kubernetes.md).

## À côté d'un Kubernetes

Kubernetes garde 443. Mettez `ruche_https_port: 8443` et `ruche_http_port: 8880`
dans l'inventaire ; l'entrée de Kubernetes passe alors à Ruche les noms qui le
concernent, sans déchiffrer. Let's Encrypt fonctionne à travers ce passage.

- **Traefik** (k3s) : adaptez et appliquez [traefik-vers-ruche.yaml](traefik-vers-ruche.yaml),
  et retirez-le avant de désinstaller Ruche.
- **ingress-nginx** : même principe avec l'annotation `ssl-passthrough`, qui
  demande `--enable-ssl-passthrough` au contrôleur. Non essayé.

Par ce chemin, Ruche voit l'adresse de Traefik à la place de celle du visiteur.
Une `porte` qui filtre par adresse ou limite le débit par visiteur ne le
distingue donc plus.

- Kubernetes ne compte pas la mémoire des conteneurs de Ruche. Si elle manque, il
  peut expulser des pods.
- Ruche se réserve les ports 30000 à 30299, dans la plage des NodePort. Avec
  kube-proxy en mode iptables, un NodePort de cette plage répond toujours. En
  mode IPVS, Ruche le fermerait : le contrôle bloque alors l'installation.
- Installé sur Debian 13 ; essayé en VM Ubuntu 24.04 avec k3s 1.37, avec et sans
  ufw. Non essayé avec Calico, Cilium, IPVS, SELinux ni sur ARM.
