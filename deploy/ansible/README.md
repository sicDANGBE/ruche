# Installer Ruche avec Ansible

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
ruche unlock             # 2 parts, une par ligne, puis Ctrl-D
ruche status
```

Suivez ensuite le [guide de démarrage](../../docs/guide-demarrage.md) à partir de
l'étape 6.

| Sur le serveur | |
|---|---|
| `/usr/local/bin/ruche` | le binaire |
| `/var/lib/ruche.img`, monté sur `/var/lib/ruche` | toutes les données, dans un fichier de taille fixe (`ruche_taille`) : Ruche ne peut pas remplir le disque du serveur |
| `ruche.service`, `var-lib-ruche.mount` | les unités systemd |

## 3. Recevoir le HTTPS

Ruche écoute sur 443 et demande lui-même ses certificats à Let's Encrypt. Le
nom de domaine doit donc pointer vers le serveur, et le port 443 être joignable
depuis Internet : chez vous, redirigez-le depuis votre box. Sans certificat,
une `porte` ne répond pas en HTTPS.

## 4. Mettre à jour

Relancez `ansible-playbook installer.yml`. Si le binaire ou un réglage change,
Ruche redémarre **verrouillé** : ses conteneurs continuent, mais ses sites ne
répondent plus en HTTPS jusqu'à `ruche unlock`. Il en va de même après un
redémarrage du serveur. Gardez 2 parts à portée de main. Un nouveau pare-feu ne
s'applique, lui aussi, qu'au déverrouillage.

`ruche_taille` ne sert qu'à la création du fichier-disque.

## 5. Retirer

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

5. **Recréez les services** en partant de `examples/maison`, un namespace à la
   fois, puis rechargez les données. Depuis le serveur, seul `root` joint un
   conteneur : `sudo psql -h <adresse> -U <rôle> -d <base> < export.sql`.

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
