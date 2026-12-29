//! `demarrer_apres` : le service est reparti, le reste de ses fichiers arrive.
//!
//! La première partie d'une restauration a rempli des volumes neufs, avec tous leurs
//! dossiers et les fichiers voulus tôt, puis les a échangés comme d'ordinaire
//! ([`super::reprise`]). Un [`Reste`] dit ce qui manque encore, à quels volumes. Tant que
//! ces volumes sont en place, une tâche par service relance `ruche __coffre`, qui finit de
//! les remplir ; ailleurs (`--annuler`, une autre restauration), le reste dort.
//!
//! ```text
//! volumes/_gardes/<projet_service>/<n>/.suite/<volume>    atelier, juste après l'échange
//! volumes/<projet_service>/.suite/<n>/<volume>            le même, dès que la suite commence
//! ```
//!
//! L'atelier dit lui-même où en est la suite (`Depot::rendre_suite`) : rien d'ici ne
//! s'écrit pour chaque fichier, et une coupure n'importe où ne perd rien.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Instant;

use ruche_cli::jour;
use ruche_coffre::Progres;
use ruche_config::ServiceSpec;
use ruche_core::human;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::watch;

use super::Echec;
use super::hote::Atelier;
use super::processus::{EnDeux, Nouvelle, Ordre, TOUT, Usage};
use super::reprise::{self, ATELIERS, Echange, Lieux, Reprise, cle, nom};
use super::restaurer::{Coupure, Depuis, Place, Poste};
use super::service::{Coffre, cle_objet, duree, interne, refus};

/// Où une suite en était, dans l'état local : à montrer si le disque n'est plus là.
const PREFIXE: &str = "coffre/reste/";
/// Entre deux écritures de cet endroit.
const NOTER: std::time::Duration = std::time::Duration::from_secs(60);
/// Attente la plus longue entre deux essais, en nombre de la plus courte.
const PLUS_TARD: u32 = 20;
/// Ce qu'il faut de temps pour qu'un débit veuille dire quelque chose.
const MESURE: std::time::Duration = std::time::Duration::from_secs(5);

/// Ce qui doit encore arriver dans des volumes restaurés.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reste {
    /// Garde de l'échange qui les a mis en place : elle nomme aussi l'atelier.
    pub numero: u64,
    /// Volumes à finir, et leur inode : il les suit partout.
    pub volumes: Vec<(String, u64)>,
    /// Dépôt d'où vient la copie.
    pub depuis: Depuis,
    /// Numéro de la copie.
    pub copie: String,
    /// Sa date.
    pub date: u64,
    /// `demarrer_apres`, tel qu'il était : les réglages ont pu changer depuis.
    pub tot: Vec<String>,
    /// Fichiers laissés à la suite.
    pub fichiers: u64,
    /// Leur taille.
    pub octets: u64,
}

/// Où en est une suite.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Vue {
    numero: u64,
    fichiers: u64,
    octets: u64,
    /// Octets par seconde, depuis le dernier départ.
    #[serde(skip)]
    debit: Option<u64>,
    /// Pourquoi elle attend.
    #[serde(skip)]
    erreur: Option<Echec>,
}

/// Suites de cette machine, par service.
#[derive(Debug, Default)]
pub(super) struct Restes {
    travaux: Mutex<BTreeMap<String, Travail>>,
    vues: Mutex<BTreeMap<String, Vue>>,
}

/// Tâche en cours.
#[derive(Debug)]
struct Travail {
    arret: watch::Sender<bool>,
    /// Se ferme quand elle a fini.
    fin: watch::Receiver<()>,
}

fn tenir<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Ce qui arrête une suite : ses volumes vont bouger, ou Ruche s'arrête.
struct Arret {
    suspendu: watch::Receiver<bool>,
    ferme: watch::Receiver<bool>,
}

impl Arret {
    async fn attendre(&mut self) {
        tokio::select! {
            _ = self.suspendu.wait_for(|a| *a) => {}
            _ = self.ferme.wait_for(|a| *a) => {}
        }
    }
}

/// Suite arrêtée tant qu'on la garde ; elle repart ensuite, s'il en reste une.
pub(super) struct Suspendue<'a> {
    coffre: &'a Coffre,
    service: String,
}

impl Drop for Suspendue<'_> {
    fn drop(&mut self) {
        self.coffre.lancer_reste(&self.service);
    }
}

impl Reste {
    /// Le même, pour les volumes que cet échange met en place.
    pub(super) fn poser(&self, e: &Echange) -> Reste {
        let inode = |v: &str| {
            let m = e.mouvements.iter().find(|m| m.volume == v);
            m.and_then(|m| m.neuf).unwrap_or_default()
        };
        let volumes = self.volumes.iter().map(|(v, _)| (v.clone(), inode(v)));
        Reste {
            numero: e.garde,
            volumes: volumes.collect(),
            ..self.clone()
        }
    }

    /// Phrase pour `ruche status`, `ruche restaurer` et une copie refusée.
    fn dire(&self, vue: &Vue) -> String {
        let octets = self.octets.saturating_sub(vue.octets);
        let mut dit = format!(
            "restauration de la copie du {} pas finie : il manque encore {} sur {} ({} fichier(s))",
            jour(self.date),
            human(octets),
            human(self.octets),
            self.fichiers.saturating_sub(vue.fichiers),
        );
        if let Some(e) = &vue.erreur {
            dit += &format!(" ; elle attend, et réessaie seule : {}", e.texte);
        } else if let Some(t) = self.encore(vue) {
            dit += &format!(", environ {}", duree(std::time::Duration::from_secs(t)));
        }
        dit
    }

    /// Secondes qu'il faudra encore, à ce rythme.
    fn encore(&self, vue: &Vue) -> Option<u64> {
        let debit = vue.debit.filter(|d| *d > 0 && vue.erreur.is_none())?;
        Some(
            self.octets
                .saturating_sub(vue.octets)
                .div_ceil(debit)
                .max(1),
        )
    }

    fn json(&self, vue: &Vue) -> Value {
        json!({
            "copie": self.copie,
            "date": self.date,
            "disque": self.depuis.disque.name,
            "fichiers": self.fichiers.saturating_sub(vue.fichiers),
            "octets": self.octets.saturating_sub(vue.octets),
            "total": self.octets,
            "secondes": self.encore(vue),
            "attend": vue.erreur.as_ref().map(|e| e.texte.clone()),
        })
    }
}

impl Coffre {
    fn lieux(&self, service: &str) -> Lieux {
        Lieux::new(&self.hote.racine(), service)
    }

    /// La suite des volumes en place, et où elle en est.
    fn reste_de(&self, service: &str) -> Option<(Reste, Vue)> {
        let note = self.notes.lire(service).ok()?;
        let reste = note.actif(&self.lieux(service))?.clone();
        let vue = self.vue(service, &reste);
        Some((reste, vue))
    }

    fn vue(&self, service: &str, r: &Reste) -> Vue {
        let mut vues = tenir(&self.restes.vues);
        if let Some(v) = vues.get(service).filter(|v| v.numero == r.numero) {
            return v.clone();
        }
        let lue = self.ici.local.lire(&format!("{PREFIXE}{service}"));
        let lue = lue.ok().flatten();
        let lue = lue.and_then(|b| serde_json::from_slice::<Vue>(&b).ok());
        let v = lue.filter(|v| v.numero == r.numero).unwrap_or(Vue {
            numero: r.numero,
            ..Vue::default()
        });
        vues.insert(service.to_owned(), v.clone());
        v
    }

    fn voir(&self, service: &str, f: impl FnOnce(&mut Vue)) {
        if let Some(v) = tenir(&self.restes.vues).get_mut(service) {
            f(v);
        }
    }

    /// Pour la suite d'après un redémarrage. Manquée, l'atelier le dira.
    fn noter_vue(&self, service: &str) {
        let vue = tenir(&self.restes.vues).get(service).cloned();
        let octets = vue.and_then(|v| serde_json::to_vec(&v).ok());
        let octets = octets.unwrap_or_default();
        if let Err(e) = (self.ici.local).ecrire(&format!("{PREFIXE}{service}"), &octets) {
            ruche_journal::warn!("{service} : suite d'une restauration non notée : {e}");
        }
    }

    /// Continue ce qui reste à rendre à ce service, s'il y en a, dans sa propre tâche.
    pub(super) fn lancer_reste(&self, service: &str) {
        let Some(moi) = self.moi.upgrade() else {
            return;
        };
        if self.reste_de(service).is_none() || tokio::runtime::Handle::try_current().is_err() {
            return;
        }
        let mut travaux = tenir(&self.restes.travaux);
        if travaux.contains_key(service) || *self.arret.borrow() {
            return;
        }
        let (arret, vu) = watch::channel(false);
        let (vivant, fin) = watch::channel(());
        travaux.insert(service.to_owned(), Travail { arret, fin });
        let service = service.to_owned();
        tokio::spawn(async move {
            moi.tourner_reste(&service, vu).await;
            moi.noter_vue(&service);
            tenir(&moi.restes.travaux).remove(&service);
            drop(vivant);
        });
    }

    /// Arrête la suite d'un service, et attend que plus rien ne touche à ses volumes.
    /// À appeler sous le tour du service.
    pub(super) async fn suspendre_reste(&self, service: &str) -> Suspendue<'_> {
        let fin = tenir(&self.restes.travaux).get(service).map(|t| {
            t.arret.send_replace(true);
            t.fin.clone()
        });
        if let Some(mut fin) = fin {
            while fin.changed().await.is_ok() {}
        }
        Suspendue {
            coffre: self,
            service: service.to_owned(),
        }
    }

    async fn tourner_reste(&self, service: &str, suspendu: watch::Receiver<bool>) {
        let ferme = self.arret.subscribe();
        let mut arret = Arret { suspendu, ferme };
        let mut attente = self.delais.suite;
        loop {
            let avant = self.reste_de(service).map(|(_, v)| v.fichiers);
            let pourquoi = match self.passer_reste(service, &mut arret).await {
                Ok(None) => return,
                Ok(Some((reste, fait))) => {
                    let fini = tokio::select! {
                        r = self.finir_reste(service, &reste, &fait) => r,
                        () = arret.attendre() => return,
                    };
                    match fini {
                        Ok(()) => return,
                        Err(e) => e,
                    }
                }
                Err(e) => e,
            };
            // Dit une fois au journal, et non à chaque essai.
            let mut connue = false;
            self.voir(service, |v| {
                connue = v.erreur.as_ref() == Some(&pourquoi);
                v.debit = None;
                v.erreur = Some(pourquoi.sans_detail());
            });
            if !connue {
                ruche_journal::warn!(
                    "{service} : suite de la restauration en attente : {pourquoi}"
                );
            }
            // Des fichiers sont passés : le disque répond, l'attente repart de zéro.
            attente = match self.reste_de(service).map(|(_, v)| v.fichiers) > avant {
                true => self.delais.suite,
                false => (attente * 2).min(self.delais.suite * PLUS_TARD),
            };
            tokio::select! {
                () = tokio::time::sleep(attente) => {}
                () = arret.attendre() => return,
            }
        }
    }

    /// Un passage de la suite, jusqu'au bout si rien ne l'arrête. Rien : il n'y en a plus,
    /// ou on l'arrête.
    async fn passer_reste(
        &self,
        service: &str,
        arret: &mut Arret,
    ) -> Result<Option<(Reste, Progres)>, Echec> {
        let _en_cours = self.entrer().await?;
        let note = self.notes.lire(service)?;
        let lieux = self.lieux(service);
        let (Some(k), Some(reste)) = (cle(service), note.actif(&lieux).cloned()) else {
            return Ok(None);
        };
        // Effacé, ou parti sur une autre machine : la suite l'attend.
        let Ok(s) = self.service(&k) else {
            return Ok(None);
        };
        let _ = self.vue(service, &reste);
        let ouvrir = async {
            let (l, n) = (lieux.clone(), reste.numero);
            let range = tokio::task::spawn_blocking(move || l.ranger_atelier(n));
            range.await.map_err(interne)??;
            let ateliers = reste.volumes.iter().map(|(v, _)| Atelier {
                volume: lieux.en_place(v),
                atelier: lieux.atelier(n).join(v),
            });
            let base_uid = self.hote.ateliers(&s, ateliers.collect()).await?;
            let tout = vec![(TOUT.to_owned(), lieux.en_place(""))];
            let mut e = (self.relire(&reste.depuis, Usage::Suivre, tout, None)).await?;
            let ordre = Ordre::RendreEnDeux(EnDeux {
                id: reste.copie.clone(),
                base_uid,
                tot: reste.tot.clone(),
                volumes: reste.volumes.iter().map(|(v, _)| v.clone()).collect(),
                ateliers: PathBuf::from(ATELIERS).join(n.to_string()),
                suite: true,
            });
            e.dire(&ordre).await?;
            Ok(e)
        };
        let mut e = tokio::select! {
            r = ouvrir => r?,
            () = arret.attendre() => return Ok(None),
        };
        let mut depart: Option<(Instant, u64)> = None;
        let mut notee = Instant::now();
        loop {
            let lu = tokio::select! {
                r = e.lire() => r,
                () = arret.attendre() => {
                    e.sortir().await;
                    return Ok(None);
                }
            };
            match lu {
                Ok(Nouvelle::Passes(fichiers, octets)) => {
                    let (debut, premiers) = *depart.get_or_insert((Instant::now(), octets));
                    let temps = debut.elapsed();
                    self.voir(service, |v| {
                        (v.fichiers, v.octets, v.erreur) = (fichiers, octets, None);
                        v.debit = (temps >= MESURE).then(|| {
                            let passes = octets.saturating_sub(premiers) as u128;
                            (passes * 1000 / temps.as_millis()) as u64
                        });
                    });
                    if notee.elapsed() >= NOTER {
                        notee = Instant::now();
                        self.noter_vue(service);
                    }
                }
                Ok(Nouvelle::Suivie(fait)) => {
                    e.sortir().await;
                    return Ok(Some((reste, fait)));
                }
                r => return Err(refus(r)),
            }
        }
    }

    /// Tout est arrivé : la note l'oublie, puis l'atelier s'efface.
    async fn finir_reste(&self, service: &str, r: &Reste, fait: &Progres) -> Result<(), Echec> {
        let _tour = self.file(&format!("service {service}")).lock_owned().await;
        let mut note = self.notes.lire(service)?;
        note.restes.retain(|x| x.numero != r.numero);
        if fait.manquants_total > 0
            && let Some(g) = note.gardes.iter_mut().find(|g| g.numero == r.numero)
        {
            g.manques = Some(reprise::Manques {
                copie: r.date,
                total: fait.manquants_total,
                fichiers: fait.manquants.clone(),
            });
        }
        self.notes.ecrire(service, &note)?;
        self.lieux(service).jeter_atelier(r.numero);
        tenir(&self.restes.vues).remove(service);
        ruche_journal::info!(
            "{service} : restauration finie, {} fichier(s) arrivés après le démarrage, {} laissés comme le service les a voulus, {} manquants",
            fait.fichiers
                .saturating_sub(fait.laisses + fait.manquants_total),
            fait.laisses,
            fait.manquants_total
        );
        // Une copie due pendant ce temps part maintenant.
        self.horaires.revoir.notify_one();
        Ok(())
    }

    /// `--renoncer` : garde les volumes tels qu'ils sont, sans attendre le reste.
    pub(super) async fn renoncer(
        &self,
        s: &ServiceSpec,
        poste: &Poste,
        coupure: &mut Coupure,
        place: &Place,
    ) -> Result<Value, Echec> {
        let service = nom(&cle_objet(s));
        let rien = || {
            Echec::new(
                "R1731",
                format!("rien à quoi renoncer : aucun fichier de `{service}` n'est attendu"),
            )
        };
        let (reste, vue) = self.reste_de(&service).ok_or_else(rien)?;
        let mut v = reste.json(&vue);
        v["proposition"] = json!("renoncer");
        v["service"] = json!(service);
        self.demander(&v, poste, coupure, place).await?;
        let arret = coupure.arret.clone();
        let _tour = self.tour(&service, poste, arret).await?;
        let _suite = self.suspendre_reste(&service).await;
        let mut note: Reprise = self.notes.lire(&service)?;
        if note.actif(&self.lieux(&service)).map(|r| r.numero) != Some(reste.numero) {
            return Err(rien());
        }
        note.restes.retain(|r| r.numero != reste.numero);
        self.notes.ecrire(&service, &note)?;
        self.lieux(&service).jeter_atelier(reste.numero);
        tenir(&self.restes.vues).remove(&service);
        Ok(json!({
            "fait": "le reste de la restauration n'arrivera pas ; les copies reprennent, sans ces fichiers"
        }))
    }

    /// Une copie prise maintenant n'aurait pas tout, et se dirait complète.
    pub(super) fn sans_reste(&self, service: &str) -> Result<(), Echec> {
        match self.reste_de(service) {
            None => Ok(()),
            Some((r, v)) => Err(Echec::new("R1750", r.dire(&v))),
        }
    }

    /// Ce qui arrive encore à ce service, en une phrase.
    pub(super) fn reste_dit(&self, service: &str) -> Option<String> {
        self.reste_de(service).map(|(r, v)| r.dire(&v))
    }

    /// Vrai si une suite lit une copie de ce disque : le ménage pourrait la retirer.
    pub(super) fn reste_sur(&self, disque: &str) -> bool {
        let tous = self.restes_ici();
        tous.iter()
            .any(|(_, r, _)| r.depuis.disque.name.as_str() == disque)
    }

    /// Octets que les suites vont encore écrire.
    pub(super) fn a_venir(&self) -> u64 {
        let tous = self.restes_ici().into_iter();
        let tous = tous.map(|(_, r, v)| r.octets.saturating_sub(v.octets));
        tous.fold(0, u64::saturating_add)
    }

    fn restes_ici(&self) -> Vec<(String, Reste, Vue)> {
        let services = self.notes.services().unwrap_or_default().into_iter();
        let restes = services.filter_map(|s| {
            let (r, v) = self.reste_de(&s)?;
            Some((s, r, v))
        });
        restes.collect()
    }

    /// Pour `ruche sauvegarde` : ce qui arrive encore, et ce qui n'est pas arrivé.
    pub(super) fn reste_json(&self, service: &str) -> [Value; 2] {
        let reste = self.reste_de(service).map(|(r, v)| r.json(&v));
        let note = self.notes.lire(service).unwrap_or_default();
        [json!(reste), json!(note.manques())]
    }

    /// Pour `ruche status`, par service.
    pub(super) fn alertes_restes(&self) -> Vec<(String, String)> {
        let mut dites: Vec<_> = self
            .restes_ici()
            .into_iter()
            .map(|(s, r, v)| {
                let dit = format!("{} ; aucune copie du service pendant ce temps", r.dire(&v));
                (s, dit)
            })
            .collect();
        for s in self.notes.services().unwrap_or_default() {
            let note = self.notes.lire(&s).unwrap_or_default();
            if let Some(m) = note.manques() {
                let dit = format!(
                    "{} fichier(s) de la copie du {} n'ont pas pu revenir : `ruche sauvegarde` les nomme",
                    m.total,
                    jour(m.copie)
                );
                dites.push((s, dit));
            }
        }
        dites
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_is_left_is_told_with_its_time() {
        let r = Reste {
            numero: 1,
            volumes: vec![],
            depuis: Depuis::d_essai(),
            copie: "ab".into(),
            date: 0,
            tot: vec![],
            fichiers: 10,
            octets: 200 << 30,
        };
        let mut v = Vue {
            numero: 1,
            fichiers: 4,
            octets: 80 << 30,
            debit: Some(100 << 20),
            erreur: None,
        };
        let dit = r.dire(&v);
        assert!(
            dit.contains("120 Gio sur 200 Gio (6 fichier(s)), environ 20 min"),
            "{dit}"
        );
        assert_eq!(r.json(&v)["secondes"], 1229);
        // En attente, aucun temps ne veut rien dire.
        v.erreur = Some(Echec::new("R1720", "disque absent"));
        let dit = r.dire(&v);
        assert!(dit.ends_with("réessaie seule : disque absent"), "{dit}");
        assert!(r.json(&v)["secondes"].is_null());
    }
}
