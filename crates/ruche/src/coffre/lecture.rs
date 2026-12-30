//! Relire un dépôt, côté processus : lister, vérifier, extraire un export, rendre
//! des volumes.
//!
//! Rien n'est changé dans le dépôt, à part le verrou que restic y pose ; quand il ne
//! peut pas l'être, la lecture se fait sans lui, et le dit. Les
//! ordres viennent l'un après l'autre, sauf [`Ordre::Arreter`], entendu pendant
//! le travail : le processus rend alors le verrou, et sort. Tué, il le laisserait,
//! et restic refuserait d'ouvrir le dépôt pendant 30 minutes.

use std::fs::File;
use std::io::{self, Write};
use std::ops::ControlFlow;
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::sync::mpsc::{Receiver, channel};
use std::time::{Duration, Instant};

use ruche_coffre::{CoffreError, Depot, Progres, Rendu, repond_encore};
use ruche_runtime::volume::Identite;

use super::etat::secondes;
use super::processus::{
    Attendu, EXPORT, EnDeux, Illisibles, Nouvelle, Ordre, Ouvrir, Place, Restant, Revenu, TOUT,
    Usage, Voix, coupure, interne, lire, lire_petit, mauvais_disque, rate,
};
use super::veille::{Battement, Surveille};
use super::{Echec, cle};

/// Entre deux nouvelles de ce qui avance.
const RYTHME: Duration = Duration::from_secs(1);
/// Noms gardés de ce qui manque : autant que pour un volume seul.
const NOMS: usize = 1000;

/// Donne `ruche.cle`, ouvre le dépôt, puis suit les ordres jusqu'à la fin du canal.
pub(super) fn servir(
    canal: &UnixStream,
    mut place: Place,
    voix: &Voix,
    battement: &Battement,
) -> Result<(), Echec> {
    let rate = |e| rate(&place.nom, e);
    let support = Arc::new(Surveille::ouvrir(&place, battement).map_err(rate)?);
    let cle = lire_petit(&support, cle::FICHIER).map_err(|e| du_disque(&support, rate(e)))?;
    voix.dire(&Nouvelle::Cle(cle.unwrap_or_default()))?;
    let Ordre::Ouvrir(ouvrir) = lire(canal).map_err(interne)? else {
        return Err(interne("ordre inattendu"));
    };
    let depot = ouvrir_depot(support.clone(), &ouvrir, &place.nom);
    let depot = depot.map_err(|e| du_disque(&support, e))?;
    drop(ouvrir);
    voix.dire(&Nouvelle::Pret(depot.id().to_owned()))?;

    let ecoute = canal.try_clone().map_err(interne)?;
    let arret = Arc::new(AtomicBool::new(false));
    let (tx, ordres) = channel();
    let (vu, coupe) = (arret.clone(), place.coupe);
    std::thread::spawn(move || {
        while let Ok(ordre) = lire(&ecoute) {
            match ordre {
                // Le travail en cours s'arrête, ou il n'y en a plus : la boucle des ordres
                // finit, et le verrou du dépôt est rendu.
                Ordre::Arreter => return vu.store(true, SeqCst),
                o => {
                    let _ = tx.send(o);
                }
            }
        }
        // Dans un fil de test, rien ne tue le travail en cours.
        vu.store(true, SeqCst);
        coupe();
    });
    let mut avance = Annonce {
        voix,
        arret: &arret,
        dite: Instant::now(),
    };
    let fait = obeir(&support, &depot, &mut place, ordres, &mut avance);
    fait.map_err(|e| du_disque(&support, e))
}

/// Suit ces ordres, l'un après l'autre.
fn obeir(
    support: &Surveille,
    depot: &Depot,
    place: &mut Place,
    ordres: Receiver<Ordre>,
    avance: &mut Annonce<'_>,
) -> Result<(), Echec> {
    let voix = avance.voix;
    let mut chercheur = None;
    for ordre in ordres {
        let fait = match ordre {
            Ordre::Trouver(m) => {
                let c = match &mut chercheur {
                    Some(c) => c,
                    None => chercheur.insert(depot.chercheur().map_err(|e| echec(&e))?),
                };
                match c.trouver(&m).map_err(|e| echec(&e))? {
                    Some(clair) => {
                        super::relecture::en_tranches(&clair, |t, fin| {
                            voix.dire(&Nouvelle::Morceau(t.to_vec(), fin))
                        })?;
                        continue;
                    }
                    None => Nouvelle::Introuvable,
                }
            }
            Ordre::Prelever(a) => {
                let mut pas = super::relecture::Pas::new(a.debit);
                // Le temps de lire : sans celui de choisir, ni celui passé à ralentir.
                let mut lu = Duration::ZERO;
                let mut debut = Instant::now();
                let r = depot.prelever(
                    &a.copie,
                    a.graine,
                    a.max,
                    &a.dossiers,
                    &mut |fait, n, demandes| {
                        match fait {
                            0 => lu = Duration::ZERO,
                            _ => lu += debut.elapsed(),
                        }
                        pas.attendre(demandes);
                        debut = Instant::now();
                        avance.passe(fait, n)
                    },
                );
                lu += debut.elapsed();
                Nouvelle::Preleve(Box::new(r.map_err(|e| echec(&e))?), lu)
            }
            Ordre::Lister(service) => lister(support, depot, &service, voix)?,
            Ordre::Verifier(id) => {
                let r = depot.verifier(&id, &mut |f, t| avance.passe(f, t));
                r.map_err(|e| echec(&e))?;
                Nouvelle::Verifiee
            }
            Ordre::Extraire(id) => {
                let tube = place.tube.take();
                let tube = tube.ok_or_else(|| interne("tube de l'export absent"))?;
                extraire(depot, &id, tube, avance)?;
                // Sortir ferme le tube : sa fin suit la réponse.
                return voix.dire(&Nouvelle::Extrait {
                    sans_verrou: depot.lu_sans_verrou(),
                });
            }
            Ordre::Rendre { id, base_uid } => {
                let r = rendre(depot, &id, base_uid, &place.volumes, avance)?;
                // Une vraie restauration garde ce qu'elle a sauvé ; un essai ne sauve rien.
                let essai = place.usage == Usage::RendreAPart;
                if essai && r.manquants_total > 0 && !repond_encore(support) {
                    return Err(muet());
                }
                Nouvelle::Rendue(Box::new(r))
            }
            Ordre::RendreEnDeux(o) => {
                let racine = place.volumes.iter().find(|(n, _)| n == TOUT);
                let racine = racine.ok_or_else(|| interne("dossier des volumes absent"))?;
                match o.suite {
                    false => debuter(depot, &o, &racine.1, avance)?,
                    true => suivre(depot, &o, &racine.1, avance)?,
                }
            }
            _ => return Err(interne("ordre inattendu")),
        };
        voix.dire(&fait)?;
    }
    Ok(())
}

/// Ouvre un dépôt tel qu'il est : ni créé, ni mis à jour. Une génération plus
/// récente que la nôtre n'empêche pas de lire.
fn ouvrir_depot(support: Arc<Surveille>, o: &Ouvrir, nom: &str) -> Result<Depot, Echec> {
    let mut depot = match Depot::ouvrir(support, &o.mot_de_passe) {
        Ok(d) => d,
        Err(CoffreError::Absent) => return Err(mauvais_disque(nom)),
        Err(CoffreError::MotDePasse) => {
            let x = mauvais_disque(nom);
            let texte = format!("{} : son dépôt refuse le mot de passe", x.texte);
            return Err(Echec::new(&x.code, texte));
        }
        Err(e) => return Err(echec(&e)),
    };
    o.jeton.iter().for_each(|j| depot.signer(j.clone()));
    match o.attendu.as_ref().is_some_and(|id| id != depot.id()) {
        true => Err(mauvais_disque(nom)),
        false => Ok(depot),
    }
}

/// Avant de dire du mal d'une copie : un disque débranché, un stockage ou une machine qui ne
/// rend plus rien refuse aussi tout ce qui est bon.
fn du_disque(support: &Surveille, e: Echec) -> Echec {
    if !matches!(&*e.code, "R1723" | "R1728") || repond_encore(support) {
        return e;
    }
    muet().avec(e.to_string())
}

fn muet() -> Echec {
    Echec::new("R1720", "le disque ne répond plus")
}

/// Ce qui empêche de relire. Un nom de fichier n'est que dans le détail.
fn echec(e: &CoffreError) -> Echec {
    if let Some(c) = coupure(e) {
        return c;
    }
    let texte = match e {
        CoffreError::Annule => return super::restaurer::arretee(),
        CoffreError::CopieAbsente(_) => return Echec::new("R1726", e.to_string()),
        CoffreError::IndexAbime(_) => {
            "l'index du dépôt est abîmé, pas forcément les données : `restic repair index` le refait"
        }
        CoffreError::Contenu { .. } | CoffreError::Altere(_) | CoffreError::Inconnu(_) => {
            "la copie est abîmée"
        }
        CoffreError::Ecriture { cause, .. } if plein(cause) => {
            return Echec::new(
                "R1727",
                format!("la copie n'a pas tenu dans le volume neuf : {cause}"),
            )
            .avec(e.to_string());
        }
        CoffreError::Ecriture { cause, .. } => {
            return Echec::new("R1728", format!("écriture impossible : {cause}"))
                .avec(e.to_string());
        }
        _ => "la copie ne se lit pas",
    };
    Echec::new("R1728", texte).avec(e.to_string())
}

/// Le disque, ou le quota du volume.
fn plein(e: &io::Error) -> bool {
    use io::ErrorKind::{QuotaExceeded, StorageFull};
    matches!(e.kind(), StorageFull | QuotaExceeded)
}

/// Dit au plus une fois par seconde où en est un travail, et s'il faut l'arrêter.
struct Annonce<'a> {
    voix: &'a Voix,
    arret: &'a AtomicBool,
    dite: Instant,
}

impl Annonce<'_> {
    fn passe(&mut self, fait: u64, total: u64) -> ControlFlow<()> {
        self.annoncer(|| Nouvelle::Avancement(fait, total))
    }

    fn annoncer(&mut self, quoi: impl FnOnce() -> Nouvelle) -> ControlFlow<()> {
        if self.arret.load(SeqCst) {
            return ControlFlow::Break(());
        }
        if self.dite.elapsed() >= RYTHME {
            self.dite = Instant::now();
            if self.voix.dire(&quoi()).is_err() {
                return ControlFlow::Break(());
            }
        }
        ControlFlow::Continue(())
    }
}

/// Les copies d'un service, de la plus ancienne à la plus récente, une par trame.
fn lister(
    support: &Surveille,
    depot: &Depot,
    service: &str,
    voix: &Voix,
) -> Result<Nouvelle, Echec> {
    let copies = depot.instantanes().map_err(|e| echec(&e))?;
    if !copies.abimes.is_empty() && !repond_encore(support) {
        return Err(muet());
    }
    for i in copies.instantanes {
        if i.service == service {
            voix.dire(&Nouvelle::Copie(Box::new(i)))?;
        }
    }
    Ok(Nouvelle::Liste(Illisibles {
        nombre: copies.abimes.len() as u64,
        // Sans date, elle compte comme la dernière.
        date: copies.abimes_le.map_or(u64::MAX, secondes),
    }))
}

/// Tube de l'export : il compte ce qui passe, et s'arrête sur demande.
struct Sortie<'a, 'b> {
    depot: &'a Depot,
    tube: File,
    fait: u64,
    total: u64,
    avance: &'a mut Annonce<'b>,
}

impl Write for Sortie<'_, '_> {
    fn write(&mut self, octets: &[u8]) -> io::Result<usize> {
        if self.fait == 0 && self.depot.lu_sans_verrou() {
            let dit = self.avance.voix.dire(&Nouvelle::SansVerrou);
            dit.map_err(|_| io::Error::other("arrêté"))?;
        }
        let n = self.tube.write(octets)?;
        self.fait += n as u64;
        match self.avance.passe(self.fait, self.total) {
            ControlFlow::Continue(()) => Ok(n),
            ControlFlow::Break(()) => Err(io::Error::other("arrêté")),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn extraire(depot: &Depot, id: &str, tube: OwnedFd, avance: &mut Annonce<'_>) -> Result<(), Echec> {
    let copies = depot.instantanes().map_err(|e| echec(&e))?.instantanes;
    let total = copies.iter().find(|i| i.id.to_string() == id);
    let mut sortie = Sortie {
        depot,
        tube: tube.into(),
        fait: 0,
        total: total.map_or(0, |i| i.octets),
        avance,
    };
    let lu = depot.flux(id, EXPORT, &mut sortie);
    match lu {
        Ok(_) => Ok(()),
        Err(_) if sortie.avance.arret.load(SeqCst) => Err(super::restaurer::arretee()),
        Err(e) => Err(echec(&e)),
    }
}

/// Chaque volume dans son dossier, qui doit être vide.
fn rendre(
    depot: &Depot,
    id: &str,
    base_uid: u32,
    volumes: &[(String, PathBuf)],
    avance: &mut Annonce<'_>,
) -> Result<Revenu, Echec> {
    let mut tout = Revenu::default();
    for (nom, chemin) in volumes {
        let vers = ouvrir_volume(chemin)?;
        let uid = |id: u32| base_uid.saturating_add(id);
        let deja = tout.octets;
        let r = depot.rendre(id, nom, vers, &uid, &mut |fait, total| {
            avance.passe(deja + fait, deja + total)
        });
        let r = r.map_err(|e| echec(&e))?;
        ajouter(&mut tout, r);
    }
    Ok(tout)
}

fn ajouter(tout: &mut Revenu, r: Rendu) {
    tout.fichiers += r.fichiers;
    tout.octets += r.octets;
    tout.manquants_total += r.manquants_total;
    tout.manquants.extend(r.manquants);
    tout.manquants.truncate(NOMS);
    tout.sans_verrou |= r.sans_verrou;
}

/// De chaque volume, seulement ce dont le service a besoin pour repartir.
fn debuter(
    depot: &Depot,
    o: &EnDeux,
    racine: &Path,
    avance: &mut Annonce<'_>,
) -> Result<Nouvelle, Echec> {
    let mut tout = Revenu::default();
    let uid = |id: u32| o.base_uid.saturating_add(id);
    for (nom, id) in &o.volumes {
        let (vers, atelier) = ouvrir_deux(racine, o, nom, *id)?;
        let tot = siens(&o.tot, nom);
        let deja = tout.octets;
        let r = depot.rendre_debut(&o.id, (nom, &tot), (vers, atelier), &uid, &mut |f, t| {
            avance.passe(deja + f, deja + t)
        });
        let r = r.map_err(|e| echec(&e))?;
        ajouter(&mut tout, r.rendu);
        if let Some(raison) = r.entier {
            tout.entiers.push(format!("volume `{nom}` : {raison}"));
        }
        if r.reste_fichiers > 0 {
            tout.restes.push(Restant {
                volume: nom.clone(),
                fichiers: r.reste_fichiers,
                octets: r.reste_octets,
            });
        }
    }
    Ok(Nouvelle::Rendue(Box::new(tout)))
}

/// Le reste de chaque volume, pendant que le service y écrit.
fn suivre(
    depot: &Depot,
    o: &EnDeux,
    racine: &Path,
    avance: &mut Annonce<'_>,
) -> Result<Nouvelle, Echec> {
    let mut tout = Progres::default();
    let uid = |id: u32| o.base_uid.saturating_add(id);
    #[cfg(test)]
    super::tests::attendre_la_source(&racine.join(TOUT));
    for (nom, id) in &o.volumes {
        let ou = ouvrir_deux(racine, o, nom, *id)?;
        let tot = siens(&o.tot, nom);
        let (fichiers, octets) = (tout.fichiers, tout.octets);
        let r = depot.rendre_suite(&o.id, (nom, &tot), ou, &uid, &mut |f, t| {
            avance.annoncer(|| Nouvelle::Passes(fichiers + f, octets + t))
        });
        let r = r.map_err(|e| echec(&e))?;
        tout.fichiers += r.fichiers;
        tout.octets += r.octets;
        tout.laisses += r.laisses;
        tout.disparus.extend(r.disparus);
        tout.disparus_total += r.disparus_total;
        tout.manquants_total += r.manquants_total;
        tout.manquants.extend(r.manquants);
        tout.manquants.truncate(NOMS);
    }
    tout.fini = true;
    Ok(Nouvelle::Suivie(tout))
}

/// Dossiers de ce volume parmi ceux-là.
fn siens(tot: &[String], volume: &str) -> Vec<String> {
    let siens = tot.iter().filter(|d| ruche_config::est_dans(d, volume));
    siens.cloned().collect()
}

fn ouvrir_deux(
    racine: &Path,
    o: &EnDeux,
    nom: &str,
    id: Attendu,
) -> Result<(OwnedFd, OwnedFd), Echec> {
    let atelier = racine.join(&o.ateliers).join(nom);
    let volume = ouvrir_volume(&racine.join(nom))?;
    // Sur ce qui est ouvert, et non sur le chemin : il ne changera plus.
    let vu = Identite::de(&volume).map_err(interne)?;
    if id.is_some_and(|(inode, ne)| !vu.est(Identite { inode, ne })) {
        let texte = format!("le volume `{nom}` a été remplacé : rien n'y est écrit");
        return Err(Echec::new("R1728", texte));
    }
    Ok((volume, ouvrir_volume(&atelier)?))
}

fn ouvrir_volume(chemin: &Path) -> Result<OwnedFd, Echec> {
    let ouvert = File::open(chemin);
    ouvert
        .map(OwnedFd::from)
        .map_err(|e| Echec::new("R1728", format!("volume à remplir : {e}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Un autre volume a pris la place pendant qu'on ouvrait la copie.
    #[test]
    fn replaced_volume_is_never_filled() {
        let d = tempfile::tempdir().unwrap();
        for nom in ["v", "ateliers/v"] {
            std::fs::create_dir_all(d.path().join(nom)).unwrap();
        }
        let i = Identite::de(File::open(d.path().join("v")).unwrap()).unwrap();
        let o = EnDeux {
            id: "ab".into(),
            base_uid: 0,
            tot: vec![],
            volumes: vec![],
            ateliers: "ateliers".into(),
            suite: true,
        };
        assert!(ouvrir_deux(d.path(), &o, "v", Some((i.inode, i.ne))).is_ok());
        // Un autre inode, puis le même rendu à un volume plus récent.
        for autre in [(i.inode + 1, i.ne), (i.inode, i.ne.map(|n| n - 1))] {
            let e = ouvrir_deux(d.path(), &o, "v", Some(autre)).unwrap_err();
            assert!(e.texte.contains("remplacé"), "{e}");
        }
    }

    /// Le disque plein et le quota du volume demandent de la place, pas une autre
    /// copie.
    #[test]
    fn full_disk_and_quota_ask_for_space() {
        let code = |errno| {
            let cause = io::Error::from_raw_os_error(errno);
            let fichier = "v/f".into();
            echec(&CoffreError::Ecriture { fichier, cause }).code
        };
        // ENOSPC, EDQUOT, EIO.
        assert_eq!([28, 122, 5].map(code), ["R1727", "R1727", "R1728"]);
    }
}
