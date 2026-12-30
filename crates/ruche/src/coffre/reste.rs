//! `demarrer_apres` : le service est reparti, le reste de ses fichiers arrive.
//!
//! La première partie d'une restauration a rempli des volumes neufs, avec tous leurs
//! dossiers et les fichiers voulus tôt, puis les a échangés comme d'ordinaire
//! ([`super::reprise`]). Un [`Reste`] dit ce qui manque encore à un volume. Tant que ce
//! volume est en place, une tâche par service relance `ruche __coffre`, qui finit de le
//! remplir ; ailleurs (`--annuler`, une autre restauration), son reste dort, et le ménage
//! garde la copie d'où il vient. Ce qui n'a pas pu arriver devient une [`Perte`] : dite, et
//! comptée dans chaque copie du service, jusqu'à `--renoncer`.
//!
//! ```text
//! volumes/_gardes/<projet_service>/<n>/.suite/<volume>    atelier, juste après l'échange
//! volumes/<projet_service>/.suite/<n>/<volume>            le même, dès que la suite commence
//! ```
//!
//! L'atelier dit lui-même où en est la suite (`Depot::rendre_suite`) : rien d'ici ne
//! s'écrit pour chaque fichier, et une coupure n'importe où ne perd rien.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Instant;

use ruche_cli::jour;
use ruche_coffre::{NonCopie, Progres};
use ruche_config::ServiceSpec;
use ruche_core::human;
use ruche_runtime::volume::Identite;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::watch;

use super::Echec;
use super::estimation::Mesuree;
use super::hote::Atelier;
use super::processus::{EnDeux, Nouvelle, Ordre, TOUT, Usage};
use super::reprise::{ATELIERS, Echange, Lieux, Perte, Reprise, cle, nom};
use super::restaurer::{Coupure, Depuis, Place, Poste};
use super::service::{Coffre, Enfant, cle_objet, duree, interne, refus};

/// Où une suite en était, dans l'état local : à montrer si le disque n'est plus là.
const PREFIXE: &str = "coffre/reste/";
/// Entre deux écritures de cet endroit.
const NOTER: std::time::Duration = std::time::Duration::from_secs(60);
/// Un dossier que le service a ôté avant l'arrivée de ses fichiers.
const DISPARU: &str =
    "dossier effacé, déplacé ou remplacé par le service avant l'arrivée de ses fichiers";
/// Titres d'alerte.
const EN_COURS: &str = "restauration pas finie, aucune copie du service pendant ce temps";
const PERDUS: &str = "des fichiers d'une restauration ne sont pas revenus";
/// Fichiers perdus nommés, au plus.
const NOMS: usize = 100;
/// Attente la plus longue entre deux essais, en nombre de la plus courte.
const PLUS_TARD: u32 = 20;
/// Ce qu'il faut de temps pour qu'un débit veuille dire quelque chose.
const MESURE: std::time::Duration = std::time::Duration::from_secs(5);

/// Ce qui doit encore arriver dans un volume restauré.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reste {
    /// Garde de l'échange qui les a mis en place : elle nomme aussi l'atelier.
    pub numero: u64,
    /// Volume à finir, son inode et sa naissance ([`Identite`]) : ils le suivent partout.
    pub volume: String,
    pub inode: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ne: Option<u64>,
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
    volume: String,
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
    vues: Mutex<BTreeMap<String, Vec<Vue>>>,
    /// Échanges et renoncements qui attendent, ou tiennent : aucune suite ne part.
    suspendus: Mutex<BTreeMap<String, usize>>,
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
        {
            let mut suspendus = tenir(&self.coffre.restes.suspendus);
            if let Some(n) = suspendus.get_mut(&self.service) {
                *n -= 1;
                if *n == 0 {
                    suspendus.remove(&self.service);
                }
            }
        }
        self.coffre.lancer_reste(&self.service);
    }
}

impl Reste {
    /// Le même, pour le volume que cet échange met en place.
    pub(super) fn poser(&self, e: &Echange) -> Reste {
        let m = e.mouvements.iter().find(|m| m.volume == self.volume);
        Reste {
            numero: e.garde,
            inode: m.and_then(|m| m.neuf).unwrap_or_default(),
            ne: m.and_then(|m| m.neuf_ne),
            ..self.clone()
        }
    }

    /// Le volume à finir.
    pub(super) fn id(&self) -> Identite {
        let (inode, ne) = (self.inode, self.ne);
        Identite { inode, ne }
    }

    /// Phrase pour `ruche status`, `ruche restaurer` et une copie refusée. Ce qui précède
    /// « ; » nomme l'alerte : rien n'y change en route.
    fn dire(&self, vue: &Vue) -> String {
        let octets = self.octets.saturating_sub(vue.octets);
        let mut dit = format!(
            "{EN_COURS} ; de celle du {}, il manque encore {} sur {} ({} fichier(s))",
            jour(self.date),
            human(octets),
            human(self.octets),
            self.fichiers.saturating_sub(vue.fichiers),
        );
        if let Some(e) = &vue.erreur {
            // Le ménage d'un disque attend toute suite qui le lit.
            dit += &format!(
                " ; en attendant, aucun ménage sur « {} », qui se remplit ; elle attend, et réessaie seule : {}",
                self.depuis.disque.name, e.texte
            );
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

    /// Ce qui arrive encore dans chaque volume en place, et où cela en est.
    fn restes_de(&self, service: &str) -> Vec<(Reste, Vue)> {
        let Ok(note) = self.notes.lire(service) else {
            return vec![];
        };
        let lieux = self.lieux(service);
        let actifs = note.actifs(&lieux).into_iter();
        actifs.map(|r| (r.clone(), self.vue(service, r))).collect()
    }

    /// Le tout, additionné.
    fn reste_de(&self, service: &str) -> Option<(Reste, Vue)> {
        self.restes_de(service).into_iter().reduce(|a, b| {
            let ((mut r, mut v), (r2, v2)) = (a, b);
            r.fichiers += r2.fichiers;
            r.octets = r.octets.saturating_add(r2.octets);
            r.date = r.date.min(r2.date);
            v.fichiers += v2.fichiers;
            v.octets = v.octets.saturating_add(v2.octets);
            v.debit = v.debit.or(v2.debit);
            v.erreur = v.erreur.or(v2.erreur);
            (r, v)
        })
    }

    fn vue(&self, service: &str, r: &Reste) -> Vue {
        let sienne = |v: &&Vue| v.numero == r.numero && v.volume == r.volume;
        let mut vues = tenir(&self.restes.vues);
        let ici = vues.entry(service.to_owned()).or_default();
        if let Some(v) = ici.iter().find(sienne) {
            return v.clone();
        }
        let lues = self.ici.local.lire(&format!("{PREFIXE}{service}"));
        let lues = lues.ok().flatten().unwrap_or_default();
        let lues: Vec<Vue> = serde_json::from_slice(&lues).unwrap_or_default();
        let v = lues.iter().find(sienne).cloned().unwrap_or_else(|| Vue {
            numero: r.numero,
            volume: r.volume.clone(),
            ..Vue::default()
        });
        ici.push(v.clone());
        v
    }

    fn voir(&self, service: &str, r: &Reste, f: impl FnOnce(&mut Vue)) {
        let mut vues = tenir(&self.restes.vues);
        let vues = vues.get_mut(service).into_iter().flatten();
        let mut siennes = vues.filter(|v| v.numero == r.numero && v.volume == r.volume);
        if let Some(v) = siennes.next() {
            f(v);
        }
    }

    fn oublier_vue(&self, service: &str, r: &Reste) {
        if let Some(vues) = tenir(&self.restes.vues).get_mut(service) {
            vues.retain(|v| v.numero != r.numero || v.volume != r.volume);
        }
    }

    /// Montre pourquoi la suite attend, et le dit une fois au journal, pas à chaque essai.
    fn attendre_dit(&self, service: &str, r: &Reste, pourquoi: &Echec) {
        let mut connue = false;
        self.voir(service, r, |v| {
            connue = v.erreur.as_ref().is_some_and(|e| e.texte == pourquoi.texte);
            v.debit = None;
            v.erreur = Some(pourquoi.sans_detail());
        });
        if !connue {
            ruche_journal::warn!("{service} : suite de la restauration en attente : {pourquoi}");
        }
    }

    /// Pour la suite d'après un redémarrage. Manquée, l'atelier le dira.
    fn noter_vue(&self, service: &str) {
        let vues = tenir(&self.restes.vues).get(service).cloned();
        let vues = vues.filter(|v| !v.is_empty());
        let octets = vues.and_then(|v| serde_json::to_vec(&v).ok());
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
        // Avant `travaux` : qui suspend compte d'abord, puis regarde les travaux.
        let suspendus = tenir(&self.restes.suspendus);
        let mut travaux = tenir(&self.restes.travaux);
        let occupe = suspendus.contains_key(service) || travaux.contains_key(service);
        if occupe || *self.arret.borrow() {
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

    /// Arrête la suite d'un service, et attend que plus rien ne touche à ses volumes. Un
    /// processus pris dans un disque figé n'est pas sorti : rien ne doit bouger, et c'est
    /// l'erreur. À appeler sous le tour du service.
    pub(super) async fn suspendre_reste(&self, service: &str) -> Result<Suspendue<'_>, Echec> {
        *tenir(&self.restes.suspendus)
            .entry(service.to_owned())
            .or_default() += 1;
        let suspendue = Suspendue {
            coffre: self,
            service: service.to_owned(),
        };
        let fin = tenir(&self.restes.travaux).get(service).map(|t| {
            t.arret.send_replace(true);
            t.fin.clone()
        });
        let Some(mut fin) = fin else {
            return Ok(suspendue);
        };
        let sortie = async { while fin.changed().await.is_ok() {} };
        if tokio::time::timeout(self.delais.suite_fin, sortie)
            .await
            .is_ok()
        {
            return Ok(suspendue);
        }
        // Quand il sortira enfin, elle reprendra.
        if let Some(moi) = self.moi.upgrade() {
            let service = service.to_owned();
            tokio::spawn(async move {
                while fin.changed().await.is_ok() {}
                moi.lancer_reste(&service);
            });
        }
        Err(Echec::new(
            "R1720",
            format!(
                "la suite de la restauration précédente ne s'arrête pas : un disque ne répond plus depuis {} ; rien n'a bougé",
                duree(self.delais.suite_fin)
            ),
        ))
    }

    async fn tourner_reste(&self, service: &str, suspendu: watch::Receiver<bool>) {
        let ferme = self.arret.subscribe();
        let mut arret = Arret { suspendu, ferme };
        let mut attente = self.delais.suite;
        for tour in 0.. {
            // Chacun son tour : un volume qui attend n'arrête pas les autres.
            let restes = self.restes_de(service);
            let Some((reste, vue)) = restes.get(tour % restes.len().max(1)) else {
                return;
            };
            let pourquoi = match self.passer_reste(service, reste, &mut arret).await {
                Ok(None) => return,
                Ok(Some(fait)) => {
                    let fini = tokio::select! {
                        r = self.finir_reste(service, reste, &fait) => r,
                        () = arret.attendre() => return,
                    };
                    match fini {
                        Ok(()) => {
                            attente = self.delais.suite;
                            continue;
                        }
                        Err(e) => e,
                    }
                }
                Err(e) => e,
            };
            self.attendre_dit(service, reste, &pourquoi);
            // Des fichiers sont passés : le disque répond, l'attente repart de zéro.
            attente = match self.vue(service, reste).fichiers > vue.fichiers {
                true => self.delais.suite,
                false => (attente * 2).min(self.delais.suite * PLUS_TARD),
            };
            tokio::select! {
                () = tokio::time::sleep(attente) => {}
                () = arret.attendre() => return,
            }
        }
    }

    /// Un passage de la suite d'un volume, jusqu'au bout si rien ne l'arrête. Rien : on
    /// l'arrête, ou son service n'est plus là. Le processus est toujours sorti au retour :
    /// deux n'écrivent jamais dans un même atelier.
    async fn passer_reste(
        &self,
        service: &str,
        reste: &Reste,
        arret: &mut Arret,
    ) -> Result<Option<Progres>, Echec> {
        let _en_cours = self.entrer().await?;
        let lieux = self.lieux(service);
        // Effacé, ou parti sur une autre machine : la suite l'attend.
        let Some(Ok(s)) = cle(service).map(|k| self.service(&k)) else {
            return Ok(None);
        };
        let (n, v) = (reste.numero, &reste.volume);
        // Hors du choix qui suit : abandonné, il bougerait encore après nous.
        let l = lieux.clone();
        let range = tokio::task::spawn_blocking(move || l.ranger_atelier(n));
        range.await.map_err(interne)??;
        let ouvrir = async {
            let atelier = Atelier {
                volume: lieux.en_place(v),
                atelier: lieux.atelier(n).join(v),
            };
            let base_uid = self.hote.ateliers(&s, vec![atelier]).await?;
            let tout = vec![(TOUT.to_owned(), lieux.en_place(""))];
            let e = self.relire(&reste.depuis, Usage::Suivre, tout, None);
            Ok((e.await?, base_uid))
        };
        // Rien n'est encore demandé au processus : l'abandonner suffit.
        let (mut e, base_uid) = tokio::select! {
            r = ouvrir => r?,
            () = arret.attendre() => return Ok(None),
        };
        let ordre = Ordre::RendreEnDeux(EnDeux {
            id: reste.copie.clone(),
            base_uid,
            tot: reste.tot.clone(),
            volumes: vec![(v.clone(), Some((reste.inode, reste.ne)))],
            ateliers: PathBuf::from(ATELIERS).join(n.to_string()),
            suite: true,
        });
        let fait = match e.dire(&ordre).await {
            Ok(()) => tokio::select! {
                r = self.ecouter(service, reste, &mut e) => r.map(Some),
                () = arret.attendre() => Ok(None),
            },
            Err(x) => Err(x),
        };
        if let Err(x) = &fait {
            self.attendre_dit(service, reste, x);
        }
        e.arreter().await;
        fait
    }

    /// Suit ce que le processus dit, jusqu'à la fin.
    async fn ecouter(
        &self,
        service: &str,
        reste: &Reste,
        e: &mut Enfant,
    ) -> Result<Progres, Echec> {
        let mut depart: Option<(Instant, u64)> = None;
        let mut notee = Instant::now();
        let mut dernier = 0;
        loop {
            match e.lire().await {
                Ok(Nouvelle::Passes(fichiers, octets)) => {
                    let (debut, premiers) = *depart.get_or_insert((Instant::now(), octets));
                    dernier = octets;
                    let temps = debut.elapsed();
                    self.voir(service, reste, |v| {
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
                Ok(Nouvelle::Suivie(fait)) if fait.fini => {
                    // Coupée, seul son dernier passage est chronométré.
                    if let Some((debut, premiers)) = depart.filter(|_| dernier > 0) {
                        let octets = dernier.saturating_sub(premiers);
                        let m = Mesuree::new(octets, debut.elapsed(), true);
                        let disque = reste.depuis.disque.name.as_str();
                        self.essais.mesurer(service, |v| v.noter_suite(disque, m));
                    }
                    return Ok(fait);
                }
                r => return Err(refus(r)),
            }
        }
    }

    /// Tout est arrivé : la note l'oublie, puis l'atelier s'efface.
    async fn finir_reste(&self, service: &str, r: &Reste, fait: &Progres) -> Result<(), Echec> {
        let _tour = self.file(&format!("service {service}")).lock_owned().await;
        let mut note = self.notes.lire(service)?;
        note.restes.retain(|x| x != r);
        let total = fait.manquants_total + fait.disparus_total;
        if total > 0 {
            let disparus = fait.disparus.iter().map(|d| NonCopie {
                chemin: d.clone(),
                raison: DISPARU.into(),
            });
            let fichiers = disparus.chain(fait.manquants.iter().cloned());
            note.pertes.push(Perte {
                volume: r.volume.clone(),
                inode: r.inode,
                ne: r.ne,
                copie: r.copie.clone(),
                date: r.date,
                total,
                fichiers: fichiers.take(NOMS).collect(),
            });
        }
        // D'abord la note : sans elle, l'atelier dit encore où l'on en est.
        self.notes.ecrire(service, &note)?;
        self.jeter_atelier(service, &note, r);
        ruche_journal::info!(
            "{service} : volume `{}` {}, {} fichier(s) arrivés après le démarrage, {} laissés comme le service les a écrits, {total} manquants",
            r.volume,
            match total {
                0 => "rendu en entier",
                _ => "pas rendu en entier",
            },
            fait.fichiers.saturating_sub(fait.laisses + total),
            fait.laisses,
        );
        // Une copie due pendant ce temps part maintenant.
        self.horaires.revoir.notify_one();
        Ok(())
    }

    /// L'atelier de ce volume ne sert plus. Les autres du même échange, peut-être.
    fn jeter_atelier(&self, service: &str, note: &Reprise, r: &Reste) {
        let partage = note.restes.iter().any(|x| x.numero == r.numero);
        let sien = partage.then_some(r.volume.as_str());
        self.lieux(service).jeter_atelier(r.numero, sien);
        self.oublier_vue(service, r);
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
        let lieux = self.lieux(&service);
        // Ce qui a été montré, et rien d'autre.
        let voulus = |note: &Reprise| -> (Vec<Reste>, Vec<Perte>) {
            let restes = note.actifs(&lieux).into_iter().cloned();
            let pertes = note.pertes(&lieux).into_iter().cloned();
            (restes.collect(), pertes.collect())
        };
        let montres = voulus(&self.notes.lire(&service)?);
        let premiere = montres.1.first();
        let mut v = match (self.reste_de(&service), premiere) {
            (Some((reste, vue)), _) => reste.json(&vue),
            (None, Some(p)) => json!({ "copie": p.copie, "date": p.date }),
            (None, None) => return Err(rien()),
        };
        v["proposition"] = json!("renoncer");
        v["service"] = json!(service);
        v["manquants_total"] = json!(montres.1.iter().map(|p| p.total).sum::<u64>());
        self.demander(&v, poste, coupure, place).await?;
        let arret = coupure.arret.clone();
        let _tour = self.tour(&service, poste, arret).await?;
        let _suite = self.suspendre_reste(&service).await?;
        let mut note: Reprise = self.notes.lire(&service)?;
        // Entre-temps, la suite a pu finir : ce qui a manqué alors n'a pas été montré.
        if voulus(&note) != montres {
            return Err(Echec::new(
                "R1736",
                "la restauration a avancé pendant la question : regardez `ruche sauvegarde`, puis relancez",
            ));
        }
        note.restes.retain(|r| !montres.0.contains(r));
        note.pertes.retain(|p| !montres.1.contains(p));
        self.notes.ecrire(&service, &note)?;
        for r in &montres.0 {
            self.jeter_atelier(&service, &note, r);
        }
        Ok(json!({
            "fait": "ces fichiers n'arriveront pas ; les copies reprennent, sans eux"
        }))
    }

    /// Une copie prise maintenant n'aurait pas tout, et se dirait complète.
    pub(super) fn sans_reste(&self, service: &str) -> Result<(), Echec> {
        match self.reste_de(service) {
            None => Ok(()),
            Some((r, v)) => Err(Echec::new("R1750", r.dire(&v))),
        }
    }

    /// Ce qui arrive encore à chaque volume de ce service, en une phrase.
    pub(super) fn restes_dits(&self, service: &str) -> Vec<(String, String)> {
        let restes = self.restes_de(service).into_iter();
        restes
            .map(|(r, v)| (r.volume.clone(), r.dire(&v)))
            .collect()
    }

    /// Vrai si une suite lit une copie de ce disque.
    pub(super) fn reste_sur(&self, disque: &str) -> Result<bool, Echec> {
        for s in self.notes.services()? {
            let (note, lieux) = (self.notes.lire(&s)?, self.lieux(&s));
            let mut actifs = note.actifs(&lieux).into_iter();
            if actifs.any(|r| r.depuis.disque.name.as_str() == disque) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Copies dont une suite a besoin, même en sommeil : `--annuler` peut y revenir.
    pub(super) fn proteges(&self) -> Result<BTreeSet<String>, Echec> {
        let mut copies = BTreeSet::new();
        for s in self.notes.services()? {
            copies.extend(self.notes.lire(&s)?.restes.into_iter().map(|r| r.copie));
        }
        Ok(copies)
    }

    /// Ce qu'une copie de ce service n'aura pas, faute d'être revenu : les premiers, et
    /// leur nombre.
    pub(super) fn manquants_de(&self, service: &str) -> Result<(Vec<NonCopie>, u64), Echec> {
        let note = self.notes.lire(service)?;
        let (mut noms, mut total) = (vec![], 0);
        for p in note.pertes(&self.lieux(service)) {
            total += p.total;
            noms.extend(p.fichiers.iter().map(|f| NonCopie {
                chemin: f.chemin.clone(),
                raison: format!("pas revenu de la copie du {} : {}", jour(p.date), f.raison),
            }));
        }
        Ok((noms, total))
    }

    /// Ce qui n'est pas revenu, en une phrase.
    pub(super) fn perte_dite(&self, service: &str) -> Option<String> {
        let (ns, nom) = service.rsplit_once('/')?;
        let note = self.notes.lire(service).ok()?;
        let lieux = self.lieux(service);
        let pertes = note.pertes(&lieux);
        let premiere = pertes.first()?;
        let total: u64 = pertes.iter().map(|p| p.total).sum();
        Some(format!(
            "{PERDUS} ; {total} fichier(s) de la copie du {} : `ruche sauvegarde` les nomme, et les copies se disent incomplètes jusqu'à `ruche restaurer {nom} -n {ns} --renoncer`",
            jour(premiere.date)
        ))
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
        let lieux = self.lieux(service);
        let pertes = note.pertes(&lieux);
        let manques = pertes.first().map(|p| {
            json!({
                "copie": p.date,
                "total": pertes.iter().map(|p| p.total).sum::<u64>(),
                "fichiers": pertes.iter().flat_map(|p| &p.fichiers).take(NOMS).collect::<Vec<_>>(),
            })
        });
        [json!(reste), json!(manques)]
    }

    /// Pour `ruche status`, par service.
    pub(super) fn alertes_restes(&self) -> Vec<(String, String)> {
        let mut dites = vec![];
        for s in self.notes.services().unwrap_or_default() {
            let reste = self.reste_de(&s).map(|(r, v)| r.dire(&v));
            let siennes = reste.into_iter().chain(self.perte_dite(&s));
            dites.extend(siennes.map(|d| (s.clone(), d)));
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
            volume: "v".into(),
            inode: 0,
            ne: None,
            depuis: Depuis::d_essai(),
            copie: "ab".into(),
            date: 0,
            tot: vec![],
            fichiers: 10,
            octets: 200 << 30,
        };
        let mut v = Vue {
            numero: 1,
            volume: "v".into(),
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
        let menage = format!("aucun ménage sur « {} »", r.depuis.disque.name);
        assert!(dit.contains(&menage), "{dit}");
        assert!(r.json(&v)["secondes"].is_null());
    }
}
