//! Volumes présents sur ce disque que l'état ne connaît pas : laissés par un
//! service supprimé avant que Ruche ne les note, ou sans taille déclarée.

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use ruche_api::NoeudError;
use ruche_core::{Name, NamespacePath};
use ruche_runtime::{quota, volume};
use ruche_state::restes::{self, declare, inconnus, nom};
use ruche_state::{Command, Placement, StateNode, VolumeKey};

use crate::coffre::reprise::A_L_ESSAI;

/// Service à qui est ce dossier : `<equipe>_<service>` ou
/// `<equipe>_<projet>_<service>`. Un nom n'a jamais de `_`.
fn service(dossier: &str) -> Option<(NamespacePath, Name)> {
    let (ns, service) = dossier.rsplit_once('_')?;
    Some((ns.replace('_', "/").parse().ok()?, service.parse().ok()?))
}

/// Volumes de ce disque. Les copies de débogage et tout ce que Ruche n'a pas
/// nommé n'en sont pas. Une erreur ne dit rien : mieux vaut ne rien conclure.
pub(crate) fn dossiers(racine: &Path) -> io::Result<Vec<VolumeKey>> {
    let mut out = vec![];
    for d in std::fs::read_dir(racine)? {
        let d = d?;
        let nom = d.file_name();
        let Some((namespace, service)) = nom.to_str().and_then(service) else {
            continue;
        };
        if !d.file_type()?.is_dir() {
            continue;
        }
        for v in std::fs::read_dir(d.path())? {
            let v = v?;
            let volume = v.file_name().to_str().and_then(|n| n.parse().ok());
            if let (Some(volume), true) = (volume, v.file_type()?.is_dir()) {
                out.push(VolumeKey {
                    namespace: namespace.clone(),
                    service: service.clone(),
                    volume,
                });
            }
        }
    }
    Ok(out)
}

/// Place d'un dossier et de ce qu'il contient, liens non suivis.
fn occupe(dossier: &Path) -> io::Result<u64> {
    use std::os::unix::fs::MetadataExt;
    let mut total = std::fs::symlink_metadata(dossier)?.blocks() * 512;
    let mut a_voir = vec![dossier.to_path_buf()];
    while let Some(d) = a_voir.pop() {
        for e in std::fs::read_dir(&d)? {
            let e = e?;
            let m = e.metadata()?;
            total += m.blocks() * 512;
            if m.is_dir() {
                a_voir.push(e.path());
            }
        }
    }
    Ok(total)
}

/// Volumes neufs des essais de restauration en cours.
fn a_l_essai(racine: &Path) -> Vec<PathBuf> {
    let dans = |d: PathBuf| {
        let l = std::fs::read_dir(d).into_iter().flatten().flatten();
        l.map(|e| e.path())
    };
    let essais = dans(racine.join("_neufs")).flat_map(dans);
    let essais = essais.filter(|d| {
        let nom = d.file_name().map(|n| n.to_string_lossy());
        nom.is_some_and(|n| n.starts_with(A_L_ESSAI))
    });
    essais.flat_map(dans).collect()
}

/// Place d'un volume, si le noyau la compte.
fn compte(racine: &Path, v: &VolumeKey) -> Option<u64> {
    let de = format!("{}/{}", v.namespace, v.service);
    let dossier = volume::volume_dir(racine, &de, v.volume.as_str());
    quota::usage(&dossier).ok().flatten().map(|u| u.used)
}

/// Place d'un volume, jamais nulle : zéro voudrait dire « pas mesurée ».
fn mesurer(racine: &Path, v: &VolumeKey) -> io::Result<u64> {
    let de = format!("{}/{}", v.namespace, v.service);
    let dossier = volume::volume_dir(racine, &de, v.volume.as_str());
    let compte = quota::usage(&dossier).ok().flatten().map(|u| u.used);
    let place = match compte {
        Some(n) => n,
        None => occupe(&dossier)?,
    };
    Ok(place.max(1))
}

/// Ce que ce disque porte.
#[derive(Debug, Default, PartialEq)]
pub(crate) struct Releve {
    /// Tous ses volumes.
    pub presents: BTreeSet<VolumeKey>,
    /// Place de ceux qu'aucun service ne déclare, quand l'état ne l'a pas.
    pub mesures: BTreeMap<VolumeKey, u64>,
}

/// Relève ce disque ; `None` tant que l'on ne sait pas où sont les services.
pub(crate) fn trouver(state: &StateNode, racine: &Path) -> Option<Releve> {
    // Le disque d'abord : un service parti entre-temps est déjà noté.
    let vus = dossiers(racine).ok()?;
    let machine = numero(state)?;
    let inconnus = inconnus(&state.read(), machine, &vus);
    let lents = inconnus.iter();
    let lents = lents.filter_map(|v| Some((v.clone(), mesurer(racine, v).ok()?)));
    // Compté par le noyau, donc sans relire : il a pu dépasser sa taille.
    let vifs = vus.iter().filter(|v| !inconnus.contains(v));
    let vifs = vifs.filter_map(|v| Some((v.clone(), compte(racine, v)?)));
    let vifs: BTreeMap<_, _> = vifs.chain(lents).collect();
    let mesures = {
        let etat = state.read();
        let neufs = restes::mesurer(&etat, machine, &vifs, false);
        let neufs: BTreeSet<_> = neufs
            .iter()
            .filter_map(|(b, _)| restes::du_blob(b))
            .collect();
        vifs.into_iter()
            .filter(|(v, _)| neufs.contains(v))
            .collect()
    };
    Some(Releve {
        presents: vus.into_iter().collect(),
        mesures,
    })
}

/// Place de chaque volume de ce disque, quand il la compte.
pub(crate) fn places(racine: &Path) -> BTreeMap<String, u64> {
    let vus = dossiers(racine).unwrap_or_default().into_iter();
    vus.filter_map(|v| Some((nom(&v), compte(racine, &v)?)))
        .collect()
}

/// Ce qui reste aux images : la place libre, moins ce que chaque volume peut
/// encore prendre sur ce qui lui est promis.
fn place_libre(libre: u64, volumes: impl IntoIterator<Item = (u64, u64)>) -> u64 {
    let dus = volumes.into_iter();
    let dus = dus.map(|(promis, occupe)| promis.saturating_sub(occupe));
    libre.saturating_sub(dus.fold(0, u64::saturating_add))
}

/// Octets que les images peuvent prendre sans toucher à la place promise aux
/// volumes. `None` : aucune équipe au disque limité n'en a ici.
///
/// `mesures` garde la place des volumes que le noyau ne compte pas : les relire
/// à chaque contrôle prendrait trop de temps.
pub(crate) fn place_des_images(
    state: &StateNode,
    racine: &Path,
    mesures: &Mutex<BTreeMap<VolumeKey, u64>>,
) -> Option<u64> {
    let promis = {
        let machine = numero(state)?;
        restes::promis(&state.read(), machine)?
    };
    let s = rustix::fs::statvfs(racine).ok()?;
    let mut mesures = mesures.lock().unwrap_or_else(|e| e.into_inner());
    let volumes = promis.into_iter().map(|(v, n)| {
        let occupe = compte(racine, &v).unwrap_or_else(|| match mesures.get(&v) {
            Some(n) => *n,
            // Pas encore créé : rien à retenir.
            None => mesurer(racine, &v).map_or(0, |n| *mesures.entry(v).or_insert(n)),
        });
        (n, occupe)
    });
    // Un essai de restauration rend sa place, et s'arrête si elle manque : il ne doit faire
    // refuser aucun envoi.
    let essais = a_l_essai(racine).into_iter();
    let essais = essais.filter_map(|d| Some(quota::usage(&d).ok()??.used));
    let libre = s.f_bavail * s.f_frsize + essais.sum::<u64>();
    Some(place_libre(libre, volumes))
}

/// Écarte un volume de ce disque, sauf si un service le déclare ici. Sous le
/// verrou des volumes : aucun n'est créé entre le contrôle et la fin.
pub(crate) fn ecarter(state: &StateNode, racine: &Path, v: &VolumeKey) -> Result<(), NoeudError> {
    let refuser = |m: String, aide: &str| NoeudError::new("R0901", m, aide);
    let Some(machine) = numero(state) else {
        let msg = "cette machine ne sait pas encore où sont les services".to_owned();
        return Err(refuser(msg, "réessayez dans un instant"));
    };
    if declare(&state.read(), machine, v) {
        return Err(ruche_api::volume_declare(v));
    }
    let de = format!("{}/{}", v.namespace, v.service);
    volume::ecarter(racine, &de, v.volume.as_str()).map_err(|e| {
        refuser(
            format!("volume non effacé : {e}"),
            "voyez `ruche doctor disque`",
        )
    })
}

/// Rend la place des volumes écartés, à part : des millions de fichiers
/// prennent du temps.
pub(crate) fn finir(racine: &Path) {
    for e in volume::finir_effacements(racine) {
        ruche_journal::warn!("volume à moitié effacé, nouvel essai dans quelques minutes : {e}");
    }
}

/// Numéro de cette machine ; `Some(None)` : elle est seule.
fn numero(state: &StateNode) -> Option<Option<u64>> {
    let etat = state.read();
    match state.placement(&etat) {
        Placement::Seule => Some(None),
        Placement::Inconnu => None,
        Placement::Cluster { moi, .. } => Some(Some(moi)),
    }
}

/// Met l'état d'accord avec ce disque. Un témoin n'écrit pas : il dit ses
/// mesures au maître avec son état.
pub(crate) async fn ranger(state: &StateNode, releve: &Releve) {
    let blobs = {
        let etat = state.read();
        let machine = match state.placement(&etat) {
            Placement::Seule => None,
            Placement::Cluster { moi, registre }
                if registre
                    .numero(moi)
                    .is_some_and(|m| m.role == ruche_lien::Role::Confiance) =>
            {
                Some(moi)
            }
            _ => return,
        };
        let mut blobs = restes::ranger(&etat, machine, &releve.presents);
        blobs.extend(restes::mesurer(&etat, machine, &releve.mesures, false));
        blobs
    };
    if blobs.is_empty() {
        return;
    }
    // Sans majorité, le prochain tour recommence.
    if state.write(Command::PutBlobs(blobs)).await.is_ok() {
        for v in releve.mesures.keys() {
            ruche_journal::info!(
                "volume {} laissé par {}/{} : compté dans le disque de l'équipe",
                v.volume,
                v.namespace,
                v.service
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Un volume sans compte du noyau : ce qu'il tient déjà n'est pas promis
    /// une seconde fois.
    #[tokio::test]
    async fn uncounted_volumes_are_measured() {
        let d = tempfile::tempdir().unwrap();
        let racine = d.path().join("volumes");
        std::fs::create_dir_all(racine.join("b_site_base/data")).unwrap();
        std::fs::write(racine.join("b_site_base/data/f"), vec![1; 64 << 20]).unwrap();
        let state = etat(&d.path().join("etat")).await;
        ranger(&state, &trouver(&state, &racine).unwrap()).await;
        let mesures = Mutex::default();
        assert_eq!(place_des_images(&state, &racine, &mesures), None);
        let t = "api = \"ruche/v1\"\nkind = \"namespace\"\nname = \"b\"\nnamespace = \"plateforme\"\n[quota]\ndisque = \"1Gi\"\n";
        let o = ruche_config::load(Path::new("t"), t).unwrap().object;
        state.write(Command::Put(Box::new(o))).await.unwrap();
        let place = place_des_images(&state, &racine, &mesures).unwrap();
        let s = rustix::fs::statvfs(&racine).unwrap();
        let libre = s.f_bavail * s.f_frsize;
        assert!(place + (32 << 20) > libre, "{place} sur {libre}");
    }

    #[test]
    fn images_get_what_volumes_do_not_need() {
        assert_eq!(place_libre(10, []), 10);
        assert_eq!(place_libre(10, [(5, 2), (4, 0)]), 3);
        assert_eq!(place_libre(10, [(9, 1), (9, 1)]), 0, "jamais négatif");
        // Au-delà de sa taille, un volume ne rend rien aux autres.
        assert_eq!(place_libre(10, [(2, 9), (4, 0)]), 6);
    }

    #[test]
    fn debug_copies_and_backup_folders_are_not_leftovers() {
        let d = tempfile::tempdir().unwrap();
        for p in [
            "b_site_base/data",
            "b_seul/deux",
            "_copies/abc/data",
            "lost+found/x",
            "sauvegarde/data",
            "b_site_base/.efface-data-1",
            // Restaurations et essais : en préparation, remplacés, à effacer, en route.
            "_neufs/b_site_base/3/data",
            "_neufs/b_site_base/essai-4/data",
            "_gardes/b_site_base/1/data",
            "_corbeille/17-0/data",
            "b_site_base/.suite/1/data",
        ] {
            std::fs::create_dir_all(d.path().join(p)).unwrap();
        }
        std::fs::write(d.path().join("b_site_base/data.fence"), "3").unwrap();
        std::fs::write(d.path().join("b_site_base/note"), "").unwrap();
        let mut vus = dossiers(d.path()).unwrap();
        vus.sort();
        let vus = vus
            .iter()
            .map(|v| format!("{}:{}:{}", v.namespace, v.service, v.volume));
        assert_eq!(vus.collect::<Vec<_>>(), ["b:seul:deux", "b/site:base:data"]);
        let essai = d.path().join("_neufs/b_site_base/essai-4/data");
        assert_eq!(a_l_essai(d.path()), [essai]);
        finir(d.path());
        for reste in ["_neufs/b_site_base/3/data", "b_site_base/.suite/1/data"] {
            assert!(d.path().join(reste).is_dir());
        }
    }

    #[test]
    fn size_follows_no_link() {
        let d = tempfile::tempdir().unwrap();
        let (vol, dehors) = (d.path().join("v"), d.path().join("dehors"));
        std::fs::create_dir_all(vol.join("a")).unwrap();
        std::fs::write(&dehors, vec![1; 9 << 20]).unwrap();
        std::fs::write(vol.join("a/f"), vec![1; 2 << 20]).unwrap();
        std::os::unix::fs::symlink(&dehors, vol.join("lien")).unwrap();
        let n = occupe(&vol).unwrap();
        assert!((2 << 20..3 << 20).contains(&n), "{n}");
    }

    async fn etat(d: &Path) -> StateNode {
        StateNode::open(d, 1, ruche_state::Options::default())
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn old_leftovers_are_found_at_startup() {
        let d = tempfile::tempdir().unwrap();
        let racine = d.path().join("volumes");
        std::fs::create_dir_all(racine.join("b_site_base/data")).unwrap();
        std::fs::write(racine.join("b_site_base/data/f"), vec![1; 2 << 20]).unwrap();
        let state = etat(&d.path().join("etat")).await;
        let vus = trouver(&state, &racine).unwrap();
        assert_eq!(vus.mesures.len(), 1);
        ranger(&state, &vus).await;
        let b = "b".parse().unwrap();
        let promis = ruche_state::quota::compter(&state.read(), &b).disque;
        assert!(promis >= 2 << 20, "{promis}");
        // Dossier disparu : il ne compte plus.
        std::fs::rename(racine.join("b_site_base"), d.path().join("ailleurs")).unwrap();
        ranger(&state, &trouver(&state, &racine).unwrap()).await;
        assert!(restes::restes(&state.read(), None).is_empty());
        std::fs::rename(d.path().join("ailleurs"), racine.join("b_site_base")).unwrap();
        ranger(&state, &trouver(&state, &racine).unwrap()).await;
        assert!(trouver(&state, &racine).unwrap().mesures.is_empty());
    }

    #[tokio::test]
    async fn declared_again_during_the_deletion() {
        let d = tempfile::tempdir().unwrap();
        let racine = d.path().join("volumes");
        let vol = racine.join("b_base/data");
        std::fs::create_dir_all(&vol).unwrap();
        let state = etat(&d.path().join("etat")).await;
        let vus = trouver(&state, &racine).unwrap();
        ranger(&state, &vus).await;
        // Contrôlé par l'API, puis déclaré avant que cette machine n'efface.
        let t = format!(
            "api = \"ruche/v1\"\nkind = \"service\"\nname = \"base\"\nnamespace = \"b\"\n[image]\nref = \"docker.io/x/y@sha256:{}\"\n[resources]\ncpu = \"1\"\nmemory = \"64Mi\"\n[probe]\ntcp = true\nport = 80\n[volumes.data]\npath = \"/d\"\n",
            "0".repeat(64)
        );
        let o = ruche_config::load(Path::new("t"), &t).unwrap().object;
        let k = o.key();
        state.write(Command::Put(Box::new(o))).await.unwrap();
        let v = vus.mesures.keys().next().unwrap();
        let e = ecarter(&state, &racine, v).unwrap_err();
        assert_eq!(e.code, "R0837");
        assert!(vol.exists());
        state.write(Command::Delete(k)).await.unwrap();
        ecarter(&state, &racine, v).unwrap();
        assert!(!vol.exists());
    }

    #[tokio::test]
    async fn an_unreadable_folder_changes_nothing() {
        let d = tempfile::tempdir().unwrap();
        let racine = d.path().join("volumes");
        std::fs::write(&racine, "pas un dossier").unwrap();
        let state = etat(&d.path().join("etat")).await;
        assert_eq!(trouver(&state, &racine), None);
    }
}
