# Installer Ruche avec Ansible, à côté d'un Kubernetes

Le playbook installe Ruche sans toucher à ce qui tourne déjà. Il ne modifie ni
Kubernetes, ni le pare-feu, ni la partition racine, et s'arrête avant toute
modification s'il trouve un conflit.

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

Vérifiez que Kubernetes va bien (`kubectl get pods -A`), puis suivez le
[guide de démarrage](../../docs/guide-demarrage.md) à partir de l'étape 6.

| Sur le serveur | |
|---|---|
| `/usr/local/bin/ruche` | le binaire |
| `/var/lib/ruche.img`, monté sur `/var/lib/ruche` | toutes les données, dans un fichier de taille fixe (`ruche_taille`) : Ruche ne peut pas remplir le disque de Kubernetes |
| `ruche.service`, `var-lib-ruche.mount` | les unités systemd |

## 3. Recevoir le HTTPS

Kubernetes garde 443. Ruche écoute sur 8443, et l'entrée de Kubernetes lui passe
les noms qui le concernent, sans déchiffrer. Let's Encrypt fonctionne à travers
ce passage.

- **Traefik** (k3s) : adaptez et appliquez [traefik-vers-ruche.yaml](traefik-vers-ruche.yaml).
- **ingress-nginx** : même principe avec l'annotation `ssl-passthrough`, qui
  demande `--enable-ssl-passthrough` au contrôleur. Non essayé.

Par ce chemin, Ruche voit l'adresse de Traefik à la place de celle du visiteur.
Une `porte` qui filtre par adresse ou limite le débit par visiteur ne le
distingue donc plus.

## 4. Mettre à jour

Relancez `ansible-playbook installer.yml`. Si le binaire ou un réglage change,
Ruche redémarre **verrouillé** : ses conteneurs continuent, mais ses sites ne
répondent plus en HTTPS jusqu'à `ruche unlock`. Il en va de même après un
redémarrage du serveur. Gardez 2 parts à portée de main.

`ruche_taille` ne sert qu'à la création du fichier-disque.

## 5. Retirer

```sh
ansible-playbook desinstaller.yml                                 # garde les données
ansible-playbook desinstaller.yml -e ruche_effacer_donnees=true   # efface tout, sans retour
```

Retirez aussi le passage posé dans Traefik :
`kubectl delete -f traefik-vers-ruche.yaml`.

## Ce qui reste à surveiller

- Kubernetes ne compte pas la mémoire des conteneurs de Ruche. Si elle manque, il
  peut expulser des pods.
- Ruche se réserve les ports 30000 à 30299, dans la plage des NodePort. Avec
  kube-proxy en mode iptables, un NodePort de cette plage répond toujours. En
  mode IPVS, Ruche le fermerait : le contrôle bloque alors l'installation.
- Essayé dans une VM Ubuntu 24.04 avec k3s 1.37 (Traefik, flannel), avec et sans
  ufw. Non essayé avec Calico, Cilium, IPVS, SELinux ni sur ARM.
