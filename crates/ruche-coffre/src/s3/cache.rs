//! Ce que chaque copie relit sans qu'il ait changé, gardé sur cette machine tel qu'il
//! est dans le stockage : chiffré.
//!
//! Rien n'y est cru : le nom d'un fichier est l'empreinte de son contenu, et seul ce
//! que le stockage vient de lister, à la même taille, peut en sortir. Pour ce que la
//! liste ne montre pas, une part est redemandée à chaque ouverture : le fichier lu le
//! plus anciennement de chaque sorte. Sa date ici est celle de cette lecture.

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};

use crate::{Dossier, Empreinte, Support};

/// Dossiers relus en entier à chaque copie.
const ENTIERS: [&str; 2] = ["index", "snapshots"];
const PAQUETS: &str = "data";
/// Tous les dossiers gardés, en partie ou non.
const GARDES: [&str; 3] = [ENTIERS[0], ENTIERS[1], PAQUETS];
/// Une lecture plus grosse n'est pas celle d'un arbre.
const ARBRE: usize = 256 << 10;
/// Un paquet de cette taille est gardé dès sa première lecture ; un plus gros, à la
/// seconde.
const LEGER: u64 = 1 << 20;
/// Un paquet plus gros n'est jamais gardé.
const LOURD: u64 = 32 << 20;
/// Place que prennent les paquets, au plus ; et autant pour les dossiers entiers.
const PLACE: u64 = 512 << 20;

pub(super) struct Cache {
    dossier: Dossier,
    place: u64,
    /// Faux : plus rien n'en sort.
    sert: AtomicBool,
    etat: Mutex<Etat>,
}

#[derive(Default)]
struct Etat {
    /// Ce que le stockage a listé, et sa taille : le reste n'y est peut-être plus.
    listes: BTreeMap<String, u64>,
    /// Écrits par nous : les relire doit relire le stockage.
    ecrits: BTreeSet<String>,
    /// Paquets lus une fois, et pas encore gardés.
    vus: BTreeSet<String>,
    /// Paquets gardés, dont l'empreinte vient d'être vérifiée.
    surs: BTreeSet<String>,
    /// Paquets que le stockage n'a pas rendus entiers : inutile d'insister.
    mauvais: BTreeSet<String>,
    /// Dossiers où le fichier à redemander est déjà choisi.
    choisis: BTreeSet<&'static str>,
    /// Fichiers gardés, mais à redemander au stockage.
    a_relire: BTreeSet<String>,
    /// Place prise par les paquets gardés.
    pris: u64,
    /// Place prise par chacun des dossiers entiers.
    entiers: [u64; ENTIERS.len()],
}

impl Cache {
    /// Prend un dossier qui existe.
    pub(super) fn ouvrir(dossier: &Path) -> io::Result<Self> {
        let dossier = Dossier::ouvrir(dossier)?;
        let _ = dossier.nettoyer();
        Ok(Cache {
            dossier,
            place: PLACE,
            sert: AtomicBool::new(true),
            etat: Mutex::default(),
        })
    }

    /// Vrai si une lecture peut encore en venir.
    pub(super) fn sert(&self) -> bool {
        self.sert.load(Ordering::Relaxed)
    }

    /// Plus rien n'en sortira.
    pub(super) fn fermer(&self) {
        self.sert.store(false, Ordering::Relaxed);
    }

    fn etat(&self) -> MutexGuard<'_, Etat> {
        self.etat.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Un index ou un instantané.
    pub(super) fn lire(&self, nom: &str, max: usize) -> Option<Vec<u8>> {
        let empreinte = entier(nom).filter(|_| self.sert())?;
        let taille = {
            let e = self.etat();
            if e.ecrits.contains(nom) || e.a_relire.contains(nom) {
                return None;
            }
            *e.listes.get(nom)?
        };
        let octets = self.dossier.lire_tout(nom, max).ok()?;
        (octets.len() as u64 == taille && Empreinte::de(&octets) == empreinte).then_some(octets)
    }

    /// Garde ce qui vient d'être lu. Ne pas y arriver ne coûte qu'une requête de plus la
    /// prochaine fois.
    pub(super) fn poser(&self, nom: &str, octets: &[u8]) {
        let Some(empreinte) = entier(nom) else {
            return;
        };
        if empreinte != Empreinte::de(octets) {
            // Abîmé : sans copie ici, chaque lecture le dira, et le tour passe au suivant.
            if self.etat().a_relire.contains(nom) {
                let _ = self.dossier.effacer(nom);
            }
            return;
        }
        {
            let mut e = self.etat();
            if e.a_relire.remove(nom) {
                // Déjà compté. L'écrire de nouveau note qu'il vient d'être relu.
                let _ = self.dossier.ecrire(nom, octets);
                return;
            }
            let taille = octets.len() as u64;
            if e.entiers.iter().sum::<u64>() + taille > self.place {
                return;
            }
            let rang = ENTIERS.iter().position(|d| nom.starts_with(d));
            e.entiers[rang.unwrap_or_default()] += taille;
        }
        let _ = self.dossier.ecrire(nom, octets);
    }

    /// Garde ce qui vient d'être écrit, pour la prochaine copie.
    pub(super) fn ecrit(&self, nom: &str, octets: &[u8]) {
        if entier(nom).is_some() {
            self.etat().ecrits.insert(nom.to_owned());
            self.poser(nom, octets);
        }
    }

    /// Un morceau de paquet. Les arbres d'une copie se lisent un par un, et les mêmes à
    /// chaque copie : leur paquet est demandé une fois, par `prendre`, puis gardé.
    /// `prendre` reçoit le nom d'un paquet et la taille qu'il a.
    pub(super) fn plage(
        &self,
        nom: &str,
        debut: u64,
        taille: usize,
        prendre: impl Fn(&str, usize) -> Option<Vec<u8>>,
    ) -> Option<Vec<u8>> {
        let empreinte = paquet(nom).filter(|_| taille <= ARBRE && self.sert())?;
        self.relire_un(&prendre);
        let total = {
            let e = self.etat();
            let total = *e.listes.get(nom)?;
            if e.mauvais.contains(nom) {
                return None;
            }
            if e.surs.contains(nom) {
                return self.dossier.lire(nom, debut, taille).ok();
            }
            total
        };
        let max = usize::try_from(total).ok().filter(|_| total <= LOURD)?;
        let bon = |octets: &Vec<u8>| Empreinte::de(octets) == empreinte;
        let garde = self.dossier.lire_tout(nom, max).ok().filter(bon);
        let octets = match garde {
            Some(octets) => {
                self.etat().surs.insert(nom.to_owned());
                octets
            }
            None => {
                {
                    let mut e = self.etat();
                    let premiere = e.vus.insert(nom.to_owned());
                    if (premiere && total > LEGER) || e.pris + total > self.place {
                        return None;
                    }
                }
                let Some(octets) = prendre(nom, max).filter(bon) else {
                    self.etat().mauvais.insert(nom.to_owned());
                    return None;
                };
                if self.dossier.ecrire(nom, &octets).is_ok() {
                    let mut e = self.etat();
                    e.surs.insert(nom.to_owned());
                    e.pris += total;
                }
                octets
            }
        };
        let debut = usize::try_from(debut).ok()?;
        Some(octets.get(debut..debut.checked_add(taille)?)?.to_vec())
    }

    /// Redemande au stockage le paquet choisi, une fois. S'il n'est plus bon, il n'est
    /// plus gardé : qui lit ses arbres le voit, dès cette copie.
    fn relire_un(&self, prendre: &impl Fn(&str, usize) -> Option<Vec<u8>>) {
        let (nom, taille) = {
            let mut e = self.etat();
            let nom = e.a_relire.iter().find(|n| paquet(n).is_some()).cloned();
            let Some(nom) = nom else { return };
            e.a_relire.remove(&nom);
            let Some(taille) = e.listes.get(&nom).copied() else {
                return;
            };
            (nom, taille)
        };
        let octets = usize::try_from(taille).ok().and_then(|t| prendre(&nom, t));
        let bon = octets.filter(|o| Some(Empreinte::de(o)) == paquet(&nom));
        if bon.is_some_and(|o| self.dossier.ecrire(&nom, &o).is_ok()) {
            self.etat().surs.insert(nom);
            return;
        }
        let mut e = self.etat();
        if self.dossier.effacer(&nom).is_ok() {
            e.pris = e.pris.saturating_sub(taille);
        }
        e.mauvais.insert(nom);
    }

    /// Oublie un fichier que nous effaçons.
    pub(super) fn oublier(&self, nom: &str) {
        if entier(nom).or(paquet(nom)).is_none() {
            return;
        }
        let mut e = self.etat();
        e.listes.remove(nom);
        e.surs.remove(nom);
        let _ = self.dossier.effacer(nom);
    }

    /// Note ce que le stockage a, et oublie ce qu'il n'a plus.
    pub(super) fn lister(&self, dossier: &str, liste: &[(String, u64)]) {
        let Some(dossier) = GARDES.into_iter().find(|d| *d == dossier) else {
            return;
        };
        let avant = format!("{dossier}/");
        let mut e = self.etat();
        e.listes.retain(|n, _| !n.starts_with(&avant));
        let noms = liste.iter().map(|(n, t)| (format!("{avant}{n}"), *t));
        e.listes
            .extend(noms.filter(|(n, _)| entier(n).or(paquet(n)).is_some()));
        let mut pris = 0;
        let mut gardes = Vec::new();
        for (n, taille) in self.dossier.lister(dossier).unwrap_or_default() {
            let nom = format!("{avant}{n}");
            if e.listes.get(&nom) == Some(&taille) {
                pris += taille;
                gardes.push(nom);
            } else {
                e.surs.remove(&nom);
                let _ = self.dossier.effacer(&nom);
            }
        }
        if !gardes.is_empty() && self.sert() && e.choisis.insert(dossier) {
            let date = |n: &String| self.dossier.date(n).ok();
            e.a_relire.extend(gardes.into_iter().min_by_key(date));
        }
        match ENTIERS.iter().position(|d| *d == dossier) {
            Some(rang) => e.entiers[rang] = pris,
            None => e.pris = pris,
        }
    }
}

/// Empreinte d'un index ou d'un instantané.
fn entier(nom: &str) -> Option<Empreinte> {
    let (dossier, nom) = nom.split_once('/')?;
    ENTIERS.contains(&dossier).then(|| Empreinte::lire(nom))?
}

/// Empreinte d'un paquet.
fn paquet(nom: &str) -> Option<Empreinte> {
    let (debut, id) = nom.strip_prefix("data/")?.split_once('/')?;
    Empreinte::lire(id).filter(|_| id.get(..2) == Some(debut))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn whole_folders_are_bounded_too() {
        let dossier = std::env::temp_dir().join(format!("cache-s3-{}", std::process::id()));
        std::fs::create_dir_all(&dossier).unwrap();
        let mut c = Cache::ouvrir(&dossier).unwrap();
        c.place = 100;
        let nom = |d: &str, o: &[u8]| format!("{d}/{}", Empreinte::de(o));
        let (a, b, d) = ([1; 60], [2; 60], [3; 40]);
        c.poser(&nom("index", &a), &a);
        c.poser(&nom("snapshots", &b), &b);
        c.poser(&nom("snapshots", &d), &d);
        assert_eq!(c.dossier.lister("index").unwrap().len(), 1);
        assert_eq!(c.dossier.lister("snapshots").unwrap().len(), 1);
        // Le stockage n'a plus l'index : sa place se libère.
        c.lister("index", &[]);
        c.poser(&nom("snapshots", &b), &b);
        assert_eq!(c.dossier.lister("snapshots").unwrap().len(), 2);
        std::fs::remove_dir_all(&dossier).unwrap();
    }
}
