//! Rendre leurs volumes aux services, dans le démon.
//!
//! Chaque service noté l'est dans [`Avancement`] avant d'être relancé : coupée
//! n'importe où, la même commande ne refait que ce qui manque.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::SystemTime;

use ruche_api::{Live, Porteur, Restauration, Sealer};
use ruche_coffre::Instantane;
use ruche_config::{
    DisqueSpec, Kind, Lieu, Object, ObjectKey, SecretSpec, ServiceSpec, Usage, UsageDisque,
};
use ruche_core::Name;
use ruche_debug::trame::Trame;
use ruche_runtime::volume::volume_dir;
use ruche_state::{Command, Local, StateNode, Store};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::mpsc;

use super::super::Echec;
use super::super::etat::{Essai, secondes};
use super::super::generation;
use super::super::machine::MACHINE;
use super::super::processus::{Illisibles, Marque};
use super::super::reprise::cle;
use super::super::restaurer::{Coupure, Depuis, Ou, Poste, coupee, douteuses, jusque};
use super::super::s3::CleS3;
use super::super::service::{
    Coffre, disques, est_une_base, interne, nom_depot, nom_machine, refusee,
};
use super::{
    Attendu, Avancement, BLOB_GENERATION, Endroit, Etape, MARGE_EPOQUES, PAR, Source, Suite,
    abandonnee, declare, engagee, lointain::disque_de, nom, nombre, rate, registre_de,
};

/// Qui arrête un service parti sans ses volumes : son serveur est perdu.
const SANS_VOLUMES: [&str; 3] = [PAR, "node evict", "node sauver"];

const NON_REMIS: &str = "relancé à la main avant d'avoir ses volumes : ils n'ont pas été remis";

/// Ce que la commande demande au démon.
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Demande {
    /// Où est le disque maintenant ; sinon, là où il était.
    pub dossier: Option<Endroit>,
    /// Clé d'accès à ce disque, si c'est un stockage S3. Elle remplace celle que l'état
    /// remonté porte : après un piratage, on l'a changée.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cle_s3: Option<CleS3>,
    /// Commencer, dans un cluster qui a gardé son état. Sinon, continuer.
    pub volumes: Option<Volumes>,
}

/// Une machine perdue, dont seuls les volumes reviennent.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Volumes {
    /// Son nom.
    pub nom: String,
    /// Copie de son état, lue pour les noms et les jetons.
    pub copie: String,
    /// Son dépôt.
    pub source: Source,
    /// Voir [`Avancement::limite`].
    pub limite: Option<u64>,
    /// Numéro de génération à écrire dans ses dépôts.
    pub generation: u64,
    /// Ses jetons d'isolement.
    pub epoques: BTreeMap<String, u64>,
}

/// Ce que les disques n'ont pas donné.
struct Vus {
    /// Ceux qui ne se lisent pas.
    pannes: Vec<String>,
    /// Copies illisibles des autres, dépôt par dépôt.
    illisibles: Vec<(Name, Illisibles)>,
}

/// Un service rendu, à relancer.
struct Rendu {
    spec: ServiceSpec,
    relancer: bool,
}

pub(super) fn a_garder(s: &ServiceSpec) -> bool {
    s.volumes.values().any(|v| !v.ephemere)
}

/// Une base passe d'abord : les applications l'attendent.
pub(in crate::coffre) fn d_abord(s: &ServiceSpec) -> bool {
    est_une_base(s) || s.sauvegarde.as_ref().is_some_and(|r| r.export.is_some())
}

impl Coffre {
    /// Vrai si un disque dit que ce serveur a été remonté ailleurs.
    pub(in crate::coffre) fn remplacee(&self) -> bool {
        let suivi = self.suivis.lire();
        let mut tous = suivi.values().flat_map(BTreeMap::values);
        tous.any(|s| matches!(&s.essai, Essai::Manquee(_, e) if e.code == "R1713"))
    }

    /// Voir `GET /v1/restaurer-machine`.
    pub(in crate::coffre) fn serveur(&self) -> Value {
        let mut v = vue(&self.state, &self.ici.local);
        let state = self.state.read();
        let placement = self.state.placement(&state);
        // Celle d'un service arrêté faute de volumes est souvent sortie du cluster.
        let perdus = specs(&state)
            .into_iter()
            .filter(|s| Porteur::de(&state, &placement, s).perdue && self.vide(&state, s));
        v["sans_machine"] = json!(perdus.map(nom).collect::<Vec<_>>());
        let vides = specs(&state).into_iter();
        let vides = vides.filter(|s| placement.lance(&state, s) && self.vide(&state, s));
        v["sans_volumes"] = json!(vides.map(nom).collect::<Vec<_>>());
        v
    }

    /// Vrai si le service attend des volumes que cette machine n'a pas.
    fn vide(&self, state: &Store, s: &ServiceSpec) -> bool {
        let Some(par) = state.stopped(&s.namespace, &s.name) else {
            return false;
        };
        let racine = self.hote.racine();
        let ici = |n: &str| volume_dir(&racine, &nom(s), n).is_dir();
        a_garder(s)
            && (SANS_VOLUMES.contains(&par)
                || !s
                    .volumes
                    .iter()
                    .any(|(n, v)| !v.ephemere && ici(n.as_str())))
    }

    /// Lance la suite, dans sa propre tâche.
    pub(in crate::coffre) fn remonter(self: Arc<Self>, demande: Value) -> Live {
        let (input, recu) = mpsc::channel(8);
        let (dire, output) = mpsc::channel(64);
        tokio::spawn(async move {
            let poste = Poste(dire);
            let (raison, code) = match self.mener_serveur(demande, &poste, recu).await {
                Ok(v) => {
                    let bon = sans_reserve(&v);
                    poste.donner(&v).await;
                    ("terminé".to_owned(), i32::from(!bon))
                }
                Err(e) => {
                    ruche_journal::warn!("serveur pas entièrement remonté : {e}");
                    poste.donner(&refusee(&e)).await;
                    (e.to_string(), 1)
                }
            };
            let _ = poste.0.send(Trame::Cloture { raison, code }).await;
        });
        Live { input, output }
    }

    async fn mener_serveur(
        &self,
        demande: Value,
        poste: &Poste,
        recu: mpsc::Receiver<Trame>,
    ) -> Result<Value, Echec> {
        let _en_cours = self.entrer().await?;
        let (_place, annule) = self.reprises.inscrire(MACHINE)?;
        // Un essai lui laisse la mémoire, la place et les disques.
        let _appel = self.essais.ecarter().await;
        let mut coupure = Coupure {
            arret: self.arret.subscribe(),
            annule,
            recu,
            essai: false,
        };
        let demande: Demande = match demande.is_null() {
            true => Demande::default(),
            false => serde_json::from_value(demande).map_err(rate)?,
        };
        if self.state.partielle() {
            return Err(rate(
                "cette machine n'a pas encore reçu tout l'état du cluster : attendez, puis relancez",
            ));
        }
        let ici = self.ici_id()?;
        if self.keyring.copie(ici).await.is_err() {
            return Err(Echec::new("R1400", "Ruche est verrouillé"));
        }
        let mut a = self.commencer(demande.volumes).await?;
        self.situer(&mut a, demande.dossier).await?;
        if let Some(cle) = &demande.cle_s3 {
            self.remplacer_cle(&a, cle, poste).await?;
        }
        self.marquer_loin(&a, poste).await?;
        self.completer_images(&mut a, poste, &mut coupure).await?;

        let mut rendus = self.deja_rendus(&a);
        let mut pas_prets = vec![];
        for r in &rendus {
            self.relancer(r).await?;
        }
        let (reste, vus) = self.par_ordre(&mut a, poste, &mut coupure).await?;
        let total = reste.len();
        for (i, (spec, candidats)) in reste.into_iter().enumerate() {
            let service = nom(&spec);
            poste
                .avis(format!("{service} ({} sur {total})", i + 1))
                .await;
            let mut date = None;
            let essai = self.rendre_un(&spec, &a, candidats, &vus, &mut date, poste, &mut coupure);
            let suite = match essai.await {
                Ok(suite) => suite,
                Err(e) if coupee(&e) => return Err(e),
                Err(e) => {
                    ruche_journal::warn!("{service} : pas remonté : {e}");
                    poste.avis(format!("{service} : {}", e.texte)).await;
                    Suite::Manque(e.sans_detail())
                }
            };
            let rendu = suite.faite();
            let Some(x) = a.services.get_mut(&service) else {
                continue;
            };
            x.suite = suite;
            x.copie = date.filter(|_| rendu);
            let relancer = x.relancer;
            // Avant de le relancer : ses volumes ne seront plus remplacés.
            a.ecrire(&self.ici.local)?;
            if !rendu {
                continue;
            }
            let r = Rendu { spec, relancer };
            self.relancer(&r).await?;
            if r.relancer && d_abord(&r.spec) {
                poste
                    .avis(format!("{service} : démarrage de la base"))
                    .await;
                let pret = coupure
                    .sous(async { Ok(self.repart(&r.spec).await) })
                    .await?;
                if let Err(e) = pret {
                    pas_prets.push(json!({ "service": service, "raison": e }));
                }
                continue;
            }
            rendus.push(r);
        }

        let attendus: Vec<&Rendu> = rendus.iter().filter(|r| r.relancer).collect();
        if !attendus.is_empty() && self.hote.lance() {
            poste
                .avis(format!("démarrage de {} service(s)", attendus.len()))
                .await;
        }
        let prets = attendus.iter().map(|r| self.repart(&r.spec));
        let prets = futures::future::join_all(prets);
        let prets = coupure.sous(async { Ok(prets.await) }).await?;
        for (r, pret) in attendus.iter().zip(prets) {
            if let Err(e) = pret {
                pas_prets.push(json!({ "service": nom(&r.spec), "raison": e }));
            }
        }
        // L'état remonté est d'avant un `cle --renouveler`.
        let en_service = crate::keyring::numero_copie(&self.state, ici).unwrap_or(u64::MAX);
        let cle_remplacee = !a.volumes_seuls && self.plus_grand().await > en_service;
        self.bilan(&a, pas_prets, &vus.pannes, cle_remplacee)
    }

    /// L'avancement gardé, ou un neuf pour les volumes d'une machine perdue.
    async fn commencer(&self, neuf: Option<Volumes>) -> Result<Avancement, Echec> {
        let garde = Avancement::lire(&self.ici.local)?;
        let v = match (garde, neuf) {
            (None, None) => return Err(rate("aucune n'est commencée ici")),
            (Some(a), _) if a.etape == Etape::Abandonnee => return Err(abandonnee(&a)),
            (Some(a), _) if a.etape != Etape::Services => {
                return Err(rate(
                    "l'état n'est pas entièrement posé : arrêtez Ruche, puis relancez la commande",
                ));
            }
            (Some(a), None) => return Ok(a),
            (Some(a), Some(v)) if a.copie == v.copie => return Ok(a),
            (Some(a), Some(_)) if a.reste() && !a.volumes_seuls => {
                return Err(rate(format!("celle de « {} » n'est pas finie", a.nom)));
            }
            (_, Some(v)) => v,
        };
        if !self.state.en_cluster() {
            return Err(rate("cette machine n'est pas dans un cluster"));
        }
        // Un nombre faux bloquerait ces volumes pour toujours.
        if v.epoques.values().any(|n| *n > u64::MAX / 4) || v.generation > generation::MAX {
            return Err(rate("jetons impossibles"));
        }
        let services = {
            let state = self.state.read();
            let placement = self.state.placement(&state);
            let vides = specs(&state).into_iter();
            let vides = vides.filter(|s| placement.lance(&state, s) && self.vide(&state, s));
            let vides = vides.map(|s| {
                let par = state.stopped(&s.namespace, &s.name);
                let a = Attendu {
                    relancer: par.is_some_and(|p| SANS_VOLUMES.contains(&p)),
                    suite: Suite::Attend,
                    copie: None,
                };
                (nom(s), a)
            });
            vides.collect::<BTreeMap<_, _>>()
        };
        let epoques = v.epoques.into_iter().map(|(k, n)| (k, n + MARGE_EPOQUES));
        let releve = self.ici.local.relever_epoques(&epoques.collect());
        releve.map_err(rate)?;
        // Celui des autres machines ne doit pas reculer.
        let actuelle = nombre(self.state.read().blob(BLOB_GENERATION).unwrap_or_default());
        if v.generation > actuelle {
            let c = Command::PutBlob {
                key: BLOB_GENERATION.into(),
                value: v.generation.to_string().into_bytes(),
            };
            self.state.write(c).await.map_err(rate)?;
        }
        // Revenue, l'ancienne machine n'écrira plus sur ces copies.
        let (source, n) = (v.source.clone(), v.generation);
        let marquer = tokio::task::spawn_blocking(move || {
            let ici = source.dossier.dossier();
            let siens = ici.and_then(|d| super::depots(d).ok());
            let siens = siens.unwrap_or_default().into_iter();
            let mut siens = siens.filter(|d| d.machine == source.machine);
            siens.try_for_each(|d| d.marquer(n))
        });
        if let Err(e) = marquer.await.map_err(rate)? {
            ruche_journal::warn!("génération des copies de « {} » : {e}", v.nom);
        }
        let a = Avancement {
            generation: v.generation,
            etape: Etape::Services,
            volumes_seuls: true,
            nom: v.nom,
            copie: v.copie,
            source: v.source,
            limite: v.limite,
            images: BTreeSet::new(),
            perdues: BTreeMap::new(),
            reglages: None,
            services,
        };
        a.ecrire(&self.ici.local)?;
        Ok(a)
    }

    /// Suit un disque monté ailleurs que sur l'ancien serveur : son objet aussi, pour
    /// que les copies suivantes y aillent.
    async fn situer(&self, a: &mut Avancement, dossier: Option<Endroit>) -> Result<(), Echec> {
        if let Some(d) = dossier.filter(|d| *d != a.source.dossier) {
            a.source.dossier = d;
            a.ecrire(&self.ici.local)?;
        }
        if a.volumes_seuls {
            return Ok(());
        }
        let neuf = {
            let state = self.state.read();
            let d = declare(&state, &a.source);
            d.and_then(|mut d| a.source.dossier.poser(&mut d).then_some(d))
        };
        if let Some(d) = neuf {
            let c = Command::Put(Box::new(Object::Disque(d)));
            self.state.write(c).await.map_err(rate)?;
        }
        Ok(())
    }

    /// Pose cette clé dans le secret du stockage d'où viennent les copies, si elle en diffère.
    async fn remplacer_cle(&self, a: &Avancement, cle: &CleS3, poste: &Poste) -> Result<(), Echec> {
        let d = disque_de(&self.state.read(), &a.source);
        // Sans disque déclaré, la suite dira lequel créer.
        let Some(d) = d else { return Ok(()) };
        let Lieu::S3 { secret, .. } = d.lieu else {
            return Err(rate(format!(
                "une clé S3 est donnée, et {} n'est pas un stockage S3",
                a.source.dossier
            )));
        };
        if self.cle_s3(&d.name, &secret).is_ok_and(|k| k == *cle) {
            return Ok(());
        }
        let key = ObjectKey {
            kind: Kind::Secret,
            namespace: "plateforme".parse().map_err(interne)?,
            name: secret,
        };
        let verrouille = |_| Echec::new("R1400", "Ruche est verrouillé");
        let ns = self.keyring.ensure_ns_key(&key.namespace).await;
        ns.map_err(verrouille)?;
        let source = self.keyring.seal(&key, cle.texte().as_bytes());
        let source = source.map_err(verrouille)?;
        let garde = self.state.read().get(&key).map(|v| v.value.clone());
        let modified = Some(SystemTime::now());
        let s = match garde {
            Some(Object::Secret(s)) => SecretSpec {
                source,
                generated: None,
                modified,
                ..s
            },
            _ => SecretSpec {
                name: key.name.clone(),
                namespace: key.namespace,
                source,
                usage: Usage::default(),
                replaces: None,
                generated: None,
                modified,
            },
        };
        let nom = key.name;
        let c = Command::Put(Box::new(Object::Secret(s)));
        self.state.write(c).await.map_err(rate)?;
        poste
            .avis(format!(
                "la clé d'accès donnée remplace celle du secret `{nom}`"
            ))
            .await;
        Ok(())
    }

    /// Écrit le numéro de génération dans les stockages : pour les dossiers, la commande
    /// l'a fait. Tant que ce n'est pas fait, l'ancien serveur pourrait encore y écrire.
    async fn marquer_loin(&self, a: &Avancement, poste: &Poste) -> Result<(), Echec> {
        let siens: Vec<DisqueSpec> = {
            let state = self.state.read();
            let source = disque_de(&state, &a.source);
            if source.is_none() && a.source.dossier.dossier().is_none() {
                return Err(Echec::new(
                    "R1706",
                    format!(
                        "aucun disque déclaré ici ne mène à {} : créez-le, puis relancez",
                        a.source.dossier
                    ),
                ));
            }
            let mut siens: Vec<DisqueSpec> = match a.volumes_seuls {
                true => source.into_iter().collect(),
                false => disques(&state).cloned().collect(),
            };
            siens.retain(|d| d.lieu.machine().is_none());
            siens
        };
        for d in siens {
            let m = Marque {
                machine: a.source.machine,
                de: None,
                vers: a.generation,
            };
            if let Err(e) = self.marquer_distant(&d, m).await {
                let dit = format!(
                    "non marqué, l'ancien serveur pourrait encore y écrire : {}",
                    e.texte
                );
                ruche_journal::warn!("{dit}");
                poste.avis(dit).await;
            }
        }
        Ok(())
    }

    /// Tire de nouveau les couches que la copie laissait au registre. Sans elles, le
    /// service le dira : rien d'autre n'attend.
    async fn completer_images(
        &self,
        a: &mut Avancement,
        poste: &Poste,
        coupure: &mut Coupure,
    ) -> Result<(), Echec> {
        if a.images.is_empty() {
            return Ok(());
        }
        let puller = crate::images::tireur(&self.ici.reglages.miroirs).map_err(interne)?;
        for i in a.images.clone() {
            poste.avis(format!("image {i} : couches d'origine")).await;
            let tirer = ruche_image::completer(&i, &self.ici.images, &puller);
            match coupure.sous(async { Ok(tirer.await) }).await? {
                Ok(()) => {
                    a.images.remove(&i);
                    a.ecrire(&self.ici.local)?;
                }
                Err(e) => poste.avis(format!("image {i} pas complétée : {e}")).await,
            }
        }
        Ok(())
    }

    fn deja_rendus(&self, a: &Avancement) -> Vec<Rendu> {
        let faits = a.services.iter();
        let faits = faits.filter(|(_, x)| x.suite.faite());
        let rendus = faits.filter_map(|(n, x)| {
            Some(Rendu {
                spec: self.service(&cle(n)?).ok()?,
                relancer: x.relancer,
            })
        });
        rendus.collect()
    }

    /// Lève l'arrêt posé par la restauration ; celui de quelqu'un reste.
    async fn relancer(&self, r: &Rendu) -> Result<(), Echec> {
        let (ns, n) = (&r.spec.namespace, &r.spec.name);
        let par = self.state.read().stopped(ns, n).map(ToOwned::to_owned);
        if r.relancer && par.is_some_and(|p| SANS_VOLUMES.contains(&&*p)) {
            let fait = self.state.write(Command::start(ns, n)).await;
            fait.map_err(rate)?;
        }
        Ok(())
    }

    /// Services qui restent, chacun avec les dépôts qui ont sa copie : les bases, puis
    /// les autres, du plus petit au plus gros. Avec eux, ce qui ne se lit pas.
    async fn par_ordre(
        &self,
        a: &mut Avancement,
        poste: &Poste,
        coupure: &mut Coupure,
    ) -> Result<(Vec<(ServiceSpec, Vec<Depuis>)>, Vus), Echec> {
        let restent = a.services.iter();
        let restent = restent.filter(|(_, x)| !x.suite.faite());
        let noms: Vec<String> = restent.map(|(n, _)| n.clone()).collect();
        let mut specs = vec![];
        for n in &noms {
            match cle(n).map(|k| self.service(&k)) {
                Some(Ok(s)) => specs.push(s),
                // Effacé depuis : plus rien à lui rendre.
                _ => {
                    a.services.remove(n);
                }
            }
        }
        let mut copies: BTreeMap<String, Vec<(Depuis, Instantane)>> = BTreeMap::new();
        let mut illisibles = vec![];
        let mut pannes: Vec<String> = vec![];
        if specs.iter().any(a_garder) {
            let noms: Vec<String> = specs.iter().map(nom).collect();
            let mut premiere = None;
            let mut lus = 0;
            let (depots, muets) = coupure.sous(async { Ok(self.depots(a).await) }).await?;
            for m in muets {
                poste.avis(&m).await;
                pannes.push(m);
            }
            for d in depots {
                let ancien = d.depot.ancien();
                let quoi = match ancien {
                    true => "lecture d'un ancien dépôt du disque",
                    false => "lecture du disque",
                };
                poste.avis(format!("{quoi} « {} »", d.disque.name)).await;
                match coupure.sous(self.copies_de(&d, &noms)).await {
                    Ok((lues, abimees)) => {
                        lus += 1;
                        illisibles.push((d.disque.name.clone(), abimees));
                        for (n, l) in lues {
                            if let Some(i) = jusque(l, a.limite).pop() {
                                copies.entry(n).or_default().push((d.clone(), i));
                            }
                        }
                    }
                    Err(e) if coupee(&e) => return Err(e),
                    // Il n'est pas sur ce disque : rien ne dit qu'il y a été.
                    Err(e) if ancien && e.code == "R1703" => {}
                    // Rien n'y a jamais été copié.
                    Err(e) if e.code == "R1726" => {}
                    Err(e) => {
                        let dit = format!("disque « {} » : {}", d.disque.name, e.texte);
                        poste.avis(&dit).await;
                        if !pannes.contains(&dit) {
                            pannes.push(dit);
                        }
                        premiere = premiere.or(Some(e));
                    }
                }
            }
            // Sans aucun disque lisible, chaque service échouerait pour la même raison.
            if let Some(e) = premiere.filter(|_| lus == 0) {
                return Err(e);
            }
        }
        let mut suite: Vec<_> = specs
            .into_iter()
            .map(|s| {
                let siennes = copies.remove(&nom(&s)).unwrap_or_default();
                let taille = siennes.iter().map(|(_, i)| i.octets).max().unwrap_or(0);
                let mut siennes = siennes;
                // La plus récente, même de peu : personne ne choisira.
                siennes.sort_by_key(|(_, i)| std::cmp::Reverse(i.date));
                let depuis: Vec<Depuis> = siennes.into_iter().map(|(d, _)| d).collect();
                ((!d_abord(&s), taille), s, depuis)
            })
            .collect();
        suite.sort_by_key(|(rang, ..)| *rang);
        let vus = Vus { pannes, illisibles };
        Ok((suite.into_iter().map(|(_, s, d)| (s, d)).collect(), vus))
    }

    /// Nom de cette machine, tel que le registre le connaît. Seule, il ne sert à rien.
    fn nom_ici(&self) -> Name {
        let nom = self.ici_id().map(|id| nom_machine(&self.state.read(), id));
        let nom = nom.ok().and_then(|n| n.parse().ok());
        nom.unwrap_or_else(|| "ici".parse().expect("nom permis"))
    }

    /// Où chercher : le dépôt de l'ancien serveur, ses autres disques branchés, puis leurs
    /// dépôts d'avant un `cle --renouveler`, et ceux que l'état ne connaît pas. Avec eux,
    /// les disques qui n'ont pas pu être regardés.
    async fn depots(&self, a: &Avancement) -> (Vec<Depuis>, Vec<String>) {
        let (mut anciens, mut muets) = (vec![], vec![]);
        // Avant de lire l'état ici : elles le lisent aussi.
        let mut presents = vec![];
        let ici = self.nom_ici();
        if a.volumes_seuls {
            let d = disque_de(&self.state.read(), &a.source);
            let d = d.unwrap_or_else(|| sans_nom(&a.source, &ici));
            match self.presents(&d, a.source.machine).await {
                Ok(n) => presents = n,
                Err(e) => muets.push(e.texte),
            }
        } else {
            let declares: Vec<_> = disques(&self.state.read()).cloned().collect();
            for d in &declares {
                let (siens, panne) = self.anciens(d).await;
                anciens.extend(siens);
                muets.extend(panne.map(|e| format!("disque « {} » : {}", d.name, e.texte)));
            }
        }
        let state = self.state.read();
        let connu = disque_de(&state, &a.source);
        let source = Depuis {
            disque: connu.clone().unwrap_or_else(|| sans_nom(&a.source, &ici)),
            depot: Ou::Serveur(a.source.clone()),
            avant: None,
        };
        let mut tous = vec![source];
        if !a.volumes_seuls {
            let autres =
                disques(&state).filter(|d| connu.as_ref().is_none_or(|c| c.name != d.name));
            tous.extend(autres.map(|d| Depuis {
                disque: d.clone(),
                depot: Ou::Ici,
                avant: None,
            }));
            // Déjà le premier, quand l'état en vient.
            let source = |d: &Depuis| {
                a.source.dossier == Endroit::de(&d.disque)
                    && matches!(d.depot, Ou::Ancien(n) if n == a.source.numero)
            };
            tous.extend(anciens.into_iter().filter(|d| !source(d)));
        } else {
            let mut numeros = crate::keyring::anciens_depots(&state, a.source.machine);
            numeros.extend(presents);
            numeros.retain(|n| *n != a.source.numero);
            numeros.sort_unstable_by_key(|n| std::cmp::Reverse(*n));
            numeros.dedup();
            let anciens = numeros.into_iter().map(|numero| Depuis {
                disque: tous[0].disque.clone(),
                depot: Ou::Serveur(Source {
                    numero,
                    // L'état n'en a que la clé : elle suffit à le reconnaître.
                    id: String::new(),
                    ..a.source.clone()
                }),
                avant: None,
            });
            let anciens: Vec<_> = anciens.collect();
            tous.extend(anciens);
        }
        (tous, muets)
    }

    /// Rend ses volumes à un service arrêté. `date` : celle de la copie rendue.
    #[allow(clippy::too_many_arguments)]
    async fn rendre_un(
        &self,
        s: &ServiceSpec,
        a: &Avancement,
        candidats: Vec<Depuis>,
        vus: &Vus,
        date: &mut Option<u64>,
        poste: &Poste,
        coupure: &mut Coupure,
    ) -> Result<Suite, Echec> {
        let service = nom(s);
        if !a_garder(s) {
            return Ok(Suite::Rendu(None));
        }
        if self.state.read().stopped(&s.namespace, &s.name).is_none() {
            return Ok(if self.annulable(&service).is_some() {
                // `ruche restaurer <service>` les a remis depuis.
                Suite::Rendu(None)
            } else if candidats.is_empty() && vus.pannes.is_empty() {
                Suite::Incomplet("relancé sans ses données : il n'en a aucune copie".into())
            } else {
                // Ce qu'il a écrit depuis serait perdu.
                Suite::NonRemis(NON_REMIS.into())
            });
        }
        if candidats.is_empty() {
            let doutes = vus.illisibles.iter().filter(|(_, i)| i.nombre > 0);
            let doutes = doutes.map(|(d, i)| douteuses(d, i));
            let tout = std::iter::once("aucune copie de ce service".into()).chain(doutes);
            return Err(Echec::new("R1726", tout.collect::<Vec<_>>().join(" ; ")));
        }
        let (place, _) = self.reprises.inscrire(&service)?;
        let r = Restauration {
            service: cle(&service).ok_or_else(|| rate("nom impossible"))?,
            copie: None,
            depuis: None,
            annuler: false,
            renoncer: false,
            avant: None,
        };
        let prete = self.preparer(s, &r, candidats, a.limite, poste, coupure);
        let mut p = prete.await?;
        p.douter(&vus.illisibles);
        place.lancer()?;
        *date = Some(p.date());
        let manque = p.manque();
        let arrive = p.arrive();
        let dit = manque.iter().chain(&p.alertes).chain(&arrive);
        let dit: Vec<String> = dit.cloned().collect();
        let dit = (!dit.is_empty()).then(|| dit.join(" ; "));
        match self.mettre_arrete(s, &p, poste, coupure).await {
            Ok(_) => Ok(match (manque, dit) {
                (Some(_), Some(dit)) => Suite::Incomplet(dit),
                (_, dit) => Suite::Rendu(dit),
            }),
            // Relancé pendant que ses volumes se préparaient.
            Err(e) if e.code == "R1738" => Ok(Suite::NonRemis(NON_REMIS.into())),
            Err(e) => Err(e),
        }
    }

    fn bilan(
        &self,
        a: &Avancement,
        pas_prets: Vec<Value>,
        pannes: &[String],
        cle_remplacee: bool,
    ) -> Result<Value, Echec> {
        let mut rendus = 0;
        let (mut reserves, mut incomplets) = (vec![], vec![]);
        let (mut non_remis, mut manques) = (vec![], vec![]);
        let copies = a.services.iter();
        let copies = copies.filter_map(|(n, x)| Some(json!({ "service": n, "date": x.copie? })));
        let copies: Vec<Value> = copies.collect();
        for (n, x) in &a.services {
            let dit = |raison: &str| json!({ "service": n, "raison": raison });
            rendus += usize::from(x.suite.faite());
            match &x.suite {
                Suite::Rendu(quoi) => reserves.extend(quoi.as_deref().map(dit)),
                Suite::Incomplet(quoi) => incomplets.push(dit(quoi)),
                Suite::NonRemis(quoi) => non_remis.push(dit(quoi)),
                Suite::Manque(e) => {
                    manques.push(json!({ "service": n, "code": e.code, "raison": e.texte }));
                }
                Suite::Attend => manques.push(dit("pas essayé")),
            }
        }
        if !a.reste() && a.images.is_empty() {
            Avancement::effacer(&self.ici.local)?;
        }
        let state = self.state.read();
        let arretes = specs(&state).into_iter().filter(|s| {
            let x = a.services.get(&nom(s));
            x.is_some_and(|x| x.suite.faite()) && state.stopped(&s.namespace, &s.name).is_some()
        });
        // Arrêtés faute de volumes, et leur machine n'est plus là.
        let placement = self.state.placement(&state);
        let perdus = specs(&state).into_iter().filter(|s| {
            let par = state.stopped(&s.namespace, &s.name);
            !a.volumes_seuls
                && a_garder(s)
                && Porteur::de(&state, &placement, s).perdue
                && par.is_some_and(|p| SANS_VOLUMES.contains(&p))
        });
        ruche_journal::info!(
            "serveur « {} » remonté : {rendus} service(s), {} pas remis",
            a.nom,
            manques.len() + non_remis.len()
        );
        Ok(json!({
            "fait": format!("« {} »", a.nom),
            "volumes_seuls": a.volumes_seuls,
            "rendus": rendus,
            "reserves": reserves,
            "incomplets": incomplets,
            "non_remis": non_remis,
            "manques": manques,
            "pas_prets": pas_prets,
            "arretes": arretes.map(nom).collect::<Vec<_>>(),
            "perdus": perdus.map(nom).collect::<Vec<_>>(),
            "images": a.images,
            "perdues": a.perdues,
            "pannes": pannes,
            "copies": copies,
            "cle_remplacee": cle_remplacee,
            "fini": secondes(SystemTime::now()),
        }))
    }
}

/// Vrai si tout est revenu. Un autre disque en panne se nomme, sans plus.
fn sans_reserve(bilan: &Value) -> bool {
    let vide = |n: &str| match &bilan[n] {
        Value::Array(l) => l.is_empty(),
        Value::Object(o) => o.is_empty(),
        _ => true,
    };
    [
        "manques",
        "non_remis",
        "incomplets",
        "pas_prets",
        "images",
        "perdues",
    ]
    .into_iter()
    .all(vide)
}

/// Ce que la commande regarde avant de remplacer quoi que ce soit.
pub(super) fn vue(node: &StateNode, local: &Local) -> Value {
    let avancement = Avancement::lire(local).ok().flatten();
    let ici = node.vue().map_or(0, |v| v.id);
    let state = node.read();
    let objets = Kind::ALL.iter().filter(|k| **k != Kind::Service);
    let objets = objets.flat_map(|k| state.list(*k, None));
    let objets = objets.map(|v| v.value.key().to_string());
    json!({
        "nom": nom_machine(&state, ici),
        "cluster": node.en_cluster(),
        "sert": !node.partielle(),
        "services": specs(&state).into_iter().map(nom).collect::<Vec<_>>(),
        "objets": objets.collect::<Vec<_>>(),
        "generation": nombre(state.blob(BLOB_GENERATION).unwrap_or_default()),
        // Son nom ne dit pas quelle machine c'est : deux peuvent avoir le même.
        "cle": registre_de(&state).and_then(|r| Some(r.numero(ici)?.cle.to_string())),
        "engagee": avancement.as_ref().is_some_and(|a| engagee(&state, a)),
        "avancement": avancement,
    })
}

impl Avancement {
    fn reste(&self) -> bool {
        let mut tous = self.services.values();
        tous.any(|x| !x.suite.faite())
    }
}

fn specs(state: &Store) -> Vec<&ServiceSpec> {
    let tous = state.list(Kind::Service, None).into_iter();
    let tous = tous.filter_map(|v| match &v.value {
        Object::Service(s) => Some(s),
        _ => None,
    });
    tous.collect()
}

/// Pour un disque que l'état ne connaît pas : le nom de son dépôt. Il est sur `ici`,
/// cette machine.
fn sans_nom(s: &Source, ici: &Name) -> DisqueSpec {
    let nom = nom_depot(s.machine, s.numero);
    DisqueSpec {
        name: nom.parse().expect("nom de dépôt permis"),
        namespace: "plateforme".parse().expect("nom permis"),
        usage: UsageDisque::Sauvegarde,
        lieu: Lieu::Vm {
            machine: ici.clone(),
            dossier: s.dossier.to_string(),
        },
        defaut: false,
        quand: None,
        debit_max: None,
        part_max: None,
    }
}
