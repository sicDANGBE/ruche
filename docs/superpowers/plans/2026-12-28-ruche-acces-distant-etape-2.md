# Administrer Ruche à distance : plan de l'étape 2 (installer)

**Spec :** `docs/superpowers/specs/2026-12-27-ruche-acces-distant-design.md`, §4 à §8 et §10.
**Découpée en trois PR**, chacune utile seule. Contraintes de l'étape 1 reprises telles quelles.

## 2a. Administrer une machine à travers le cluster

`ruche cible add ionos --par dsm01`, puis `ruche --sur ionos …`.

1. **Passage** (`ruche/src/cluster/passage.rs`). Le poste ouvre une connexion d'administration à dsm01 et
   y demande `POST /v1/noeuds/ionos/passage` ; dsm01 ouvre un flux du lien vers ionos et recopie les
   octets. Dans ce tuyau, le poste et ionos refont une poignée de main `ruche-admin/1` complète : dsm01
   ne lit rien et ne peut rien changer. ionos n'ouvre aucun port.
   - Seule une machine **de confiance** peut porter un passage : un témoin piraté n'atteint même pas la
     poignée de main des autres.
   - Ouvrir un passage demande d'être une personne déclarée, sans code : il ne donne aucun droit.
     Il marche aussi quand dsm01 est verrouillé.
   - `--admin non` ferme aussi les passages vers cette machine.
   - L'audit d'ionos inscrit `par dsm01` comme origine : le nom vient du lien, pas du poste.
2. **Code du téléphone chez un témoin.** Il n'a pas la clé maître, donc ne peut pas vérifier un code. Lui
   faire demander la réponse à dsm01 donnerait à un témoin piraté de quoi bloquer le téléphone de
   quelqu'un. À la place, une **attestation** : ionos tire un défi, le poste le porte à dsm01, qui vérifie
   le code comme d'habitude et signe « romeo, avec cette clé, a donné son code il y a N secondes, pour
   ionos et ce défi ». ionos contrôle la signature avec la clé de dsm01 dans le registre.
   - Le code ne passe jamais par ionos. L'attestation ne vaut que pour ce défi, cette machine, cette clé,
     ce téléphone.
   - L'âge compte depuis le tirage du défi : aucune horloge à accorder, et l'erreur va vers le refus.
   - Un témoin n'est plus tenu pour « verrouillé » à distance : lire y marche avec la clé.
3. **Poste** (`cible.rs`). `--par` ; sans carte, celle du registre de dsm01, avec l'empreinte affichée.
   Un seul intermédiaire, jamais deux.
4. **Essais.** Machine du milieu qui garde tout ce qui passe : rien de lisible ; qui se fait passer
   pour ionos : refusée ; témoin qui demande un passage : refusé ; attestation rejouée, d'une autre clé, pour une autre
   machine, signée par un témoin : refusée ; clé retirée pendant un `logs -f` à travers le passage : coupé.

## 2b. Installer sans SSH

1. **`ruche install --rejoindre <carte>`** : installe, crée un état dont les parts sont jetées (le cluster a
   les siennes, et l'état d'avant ne porte rien), puis fait `ruche join`. Rien de secret : marche sans
   terminal, donc au premier démarrage d'un serveur loué.
2. **`ruche install --admin <clé>`** : écrit la clé publique dans `premier-admin`. Au démarrage, sans clé
   maître et avec ce fichier, Ruche n'ouvre que le port 30000, à cette seule clé, pour `init`.
3. **`ruche --sur <nom> init`** : la machine prépare tout dans un dossier à part (`neuf`) : clé maître,
   personne, droit `admin`, invitation du téléphone. Le poste montre les parts, puis confirme avec un
   jeton. Alors seulement tout prend sa place, l'empreinte de la clé maître en dernier. Coupure avant : rien
   n'a existé. Coupure après : le démarrage suivant finit le déplacement. Le poste déverrouille et inscrit
   le téléphone dans la foulée.
4. **Refus.** Autre clé ; `--admin` sur une machine qui a déjà sa clé maître ; un état présent sans clé
   maître ; une machine sans adresse privée (elle passe par `--rejoindre`).

## 2c. De l'extérieur, et robots

`ruche admin exterieur oui` (443), `robot = true`. Plan détaillé après 2b.
