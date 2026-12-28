//! Suivi des dépôts Git déclarés (`kind = "depot"`).
//!
//! Le maître lit la branche, décide si son dernier commit passe seul, et
//! l'envoie comme un ensemble. Tout ce qui doit survivre à un changement de
//! maître est dans l'état ([`ruche_state::depot`]) ; [`Suiveur`] ne garde en
//! mémoire que ce qu'il peut relire.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use futures::future::BoxFuture;
use http_body_util::BodyExt;
use hyper::body::Incoming;
use hyper::{Request, Response, StatusCode};
use ruche_audit::Outcome;
use ruche_authz::{Identity, Role, RoleBinding, Verb};
use ruche_config::{DepotSpec, Kind, Object, ObjectKey};
use ruche_core::{Name, PLATFORM};
use ruche_git::{Contenu, Lecture, Signature};
use ruche_state::Store;
use ruche_state::depot::{self, Accepte, Applique, Etat, Pause, Suivi, Vu};
use serde_json::{Value, json};

use crate::audit::unavailable;
use crate::ensemble::{Commit, Demande, Fichier, envoyer};
use crate::server::{ApiContext, Body, coded, commit, error, json_body, read_json, verb_check};

/// Entre deux lectures d'une branche.
const LECTURE: Duration = Duration::from_secs(60);
/// Premier nouvel essai d'un commit refusé, doublé à chaque fois.
const ESSAI: Duration = Duration::from_secs(60);
const ESSAI_MAX: Duration = Duration::from_secs(15 * 60);
/// Caractères gardés d'une raison, écrite dans l'état.
const RAISON: usize = 4000;
/// Lignes gardées de ce qu'un commit changerait.
const LIGNES: usize = 200;

/// Lit un dépôt, dans un processus à part.
pub trait LecteurGit: Send + Sync {
    /// Dernier commit de la branche. `connu` : déjà lu ; `base` : en service.
    fn lire(
        &self,
        depot: DepotSpec,
        connu: Option<String>,
        base: Option<String>,
    ) -> BoxFuture<'_, Result<Lecture, String>>;
}

/// Ce que cette machine a lu d'un dépôt.
struct Memoire {
    depot: DepotSpec,
    source: String,
    /// Dernier commit lu, avec celui qui était alors en service.
    lu: Option<(Contenu, Option<String>)>,
    lire_a: Instant,
    /// La dernière lecture a réussi.
    joint: bool,
    essayer_a: Instant,
    echecs: u32,
    /// Ce qui a été décidé pour `lu` : montré de nouveau après une panne.
    bilan: Option<Suivi>,
    /// Révision de l'état où rien ne s'écartait du commit en service.
    conforme: Option<u64>,
}

/// Suit tous les dépôts déclarés.
pub struct Suiveur {
    ctx: ApiContext,
    lecteur: Arc<dyn LecteurGit>,
    memoires: BTreeMap<Name, Memoire>,
}

impl std::fmt::Debug for Suiveur {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Suiveur").finish_non_exhaustive()
    }
}

/// Reconnaît une déclaration : si elle change, le commit en service est relu.
fn source(d: &DepotSpec) -> String {
    let texte = serde_json::to_vec(d).unwrap_or_default();
    let h = ring::digest::digest(&ring::digest::SHA256, &texte);
    h.as_ref()[..8].iter().map(|b| format!("{b:02x}")).collect()
}

pub(crate) fn cle(nom: &Name) -> ObjectKey {
    ObjectKey {
        kind: Kind::Depot,
        namespace: PLATFORM.parse().expect("namespace valide"),
        name: nom.clone(),
    }
}

/// Cet objet, d'un ensemble de ce nom, est-il encore dans un dépôt suivi ?
pub(crate) fn tient(s: &Store, nom: &Name, objet: &ObjectKey) -> bool {
    let parti = |x: Suivi| x.en_trop.contains(&objet.to_string());
    s.get(&cle(nom)).is_some() && !depot::suivi(s, nom).is_some_and(parti)
}

fn declares(s: &Store) -> Vec<DepotSpec> {
    let tous = s.list(Kind::Depot, None).into_iter();
    tous.filter_map(|v| match &v.value {
        Object::Depot(d) => Some(d.clone()),
        _ => None,
    })
    .collect()
}

fn court(commit: &str) -> &str {
    commit.get(..12).unwrap_or(commit)
}

/// Pourquoi ce commit ne passe pas seul.
fn reserve(d: &DepotSpec, c: &Contenu) -> Option<String> {
    let signature = match &c.signature {
        _ if d.signatures.is_empty() => {
            Some("aucune clé dans `signatures` : chaque commit demande un accord".into())
        }
        Signature::Valide(_) => None,
        Signature::Absente => Some("il n'est pas signé".into()),
        Signature::Inconnue(k) => Some(format!("la clé qui l'a signé n'est pas déclarée ({k})")),
        Signature::Invalide(e) => Some(e.clone()),
    };
    signature.or_else(|| {
        let suite = "il ne suit pas le commit en service : branche réécrite, ou ramenée en arrière";
        (!c.suit).then(|| suite.into())
    })
}

/// Le dépôt n'est qu'un membre des projets qu'il nomme.
fn identite(d: &DepotSpec, commit: &str) -> Identity {
    let portees = d.namespaces.iter().cloned();
    Identity {
        name: format!("depot/{}@{}", d.name, court(commit)),
        roles: portees
            .map(|scope| RoleBinding {
                role: Role::Member,
                scope,
            })
            .collect(),
        robot: true,
        ..Identity::default()
    }
}

impl Suiveur {
    /// Suit les dépôts de cet état.
    pub fn new(ctx: ApiContext, lecteur: Arc<dyn LecteurGit>) -> Self {
        Suiveur {
            ctx,
            lecteur,
            memoires: BTreeMap::new(),
        }
    }

    /// Un seul lecteur dans le cluster : le maître, déverrouillé.
    fn menee_ici(&self) -> bool {
        let chef = self.ctx.state.vue().is_ok_and(|v| v.chef == Some(v.id));
        chef && !self.ctx.sealer.is_locked() && !self.ctx.sealer.temoin()
    }

    /// Fait ce qui est dû. À appeler toutes les quelques secondes.
    pub async fn tour(&mut self, maintenant: Instant) {
        if !self.menee_ici() {
            self.memoires.clear();
            return;
        }
        let depots = declares(&self.ctx.state.read());
        self.memoires
            .retain(|n, m| depots.iter().any(|d| d.name == *n && *d == m.depot));
        let memoires = depots.into_iter().map(|d| {
            let m = self.memoires.remove(&d.name);
            m.unwrap_or_else(|| Memoire {
                source: source(&d),
                depot: d,
                lu: None,
                lire_a: maintenant,
                joint: false,
                essayer_a: maintenant,
                echecs: 0,
                bilan: None,
                conforme: None,
            })
        });
        // Ensemble : un serveur lent ne retarde pas les autres dépôts.
        let suivis = memoires.collect::<Vec<_>>().into_iter().map(|mut m| async {
            self.suivre(&mut m, maintenant).await;
            (m.depot.name.clone(), m)
        });
        let suivis = futures::future::join_all(suivis).await;
        self.memoires.extend(suivis);
    }

    async fn suivre(&self, m: &mut Memoire, maintenant: Instant) {
        let nom = &m.depot.name.clone();
        let (applique, accepte, suivi, pause, revision) = {
            let s = self.ctx.state.read();
            let (a, b) = (depot::applique(&s, nom), depot::accepte(&s, nom));
            let pause = depot::pause(&s, nom).is_some();
            (a, b, depot::suivi(&s, nom), pause, s.revision())
        };
        let base = applique.as_ref().map(|a| a.commit.clone());
        let en_service = applique.as_ref().filter(|a| a.source == m.source);
        if maintenant >= m.lire_a {
            m.lire_a = maintenant + LECTURE;
            // Lu avant qu'un autre commit n'entre en service : à relire.
            m.lu.take_if(|(_, b)| *b != base);
            // Relu en entier après un démarrage : son contenu montre les écarts.
            let connu = m.lu.as_ref().map(|(c, _)| c.commit.clone());
            let lecture = self.lecteur.lire(m.depot.clone(), connu, base.clone());
            let lecture = lecture.await;
            m.joint = lecture.is_ok();
            match lecture {
                Ok(Lecture::Neuf(c)) => {
                    m.lu = Some((*c, base.clone()));
                    (m.bilan, m.conforme) = (None, None);
                    (m.echecs, m.essayer_a) = (0, maintenant);
                }
                Ok(Lecture::Inchange) => {}
                Err(raison) => {
                    let s = Suivi {
                        etat: Etat::Injoignable,
                        vu: suivi.as_ref().and_then(|s| s.vu.clone()),
                        raison: Some(raison.chars().take(RAISON).collect()),
                        ..suivi
                            .clone()
                            .unwrap_or_else(|| simple(Etat::Injoignable, None))
                    };
                    return self.noter(nom, suivi.as_ref(), &s).await;
                }
            }
            if let Some(b) = &m.bilan {
                self.noter(nom, suivi.as_ref(), b).await;
            }
        }
        // Une panne garde le dernier commit lu, mais ne l'applique pas.
        let Some((lu, _)) = m.lu.as_ref().filter(|_| m.joint) else {
            return;
        };
        let accord = accepte.filter(|a| a.commit == lu.commit).map(|a| a.par);
        let accord = accord.or_else(|| match (&lu.signature, reserve(&m.depot, lu)) {
            (Signature::Valide(k), None) => Some(format!("clé {k}")),
            _ => None,
        });
        let accord = accord.filter(|_| !pause);
        let fini = match m.bilan.as_ref().map(|b| b.etat) {
            // Un changement fait ailleurs peut s'en écarter.
            Some(Etat::AJour) => pause || m.conforme == Some(revision),
            // Un accord vient d'arriver.
            Some(Etat::Attente) => accord.is_none(),
            _ => maintenant < m.essayer_a,
        };
        if fini {
            return;
        }
        let s = match en_service.filter(|a| a.commit == lu.commit) {
            Some(_) if pause => {
                let connu = suivi.filter(|s| s.vu.as_ref() == Some(&vu(lu)));
                connu.unwrap_or_else(|| simple(Etat::AJour, Some(vu(lu))))
            }
            Some(a) => {
                let s = self.corriger(m, lu, a, suivi).await;
                m.conforme = (s.etat == Etat::AJour).then_some(revision);
                s
            }
            None => self.essayer(m, lu, accord, applique.clone(), pause).await,
        };
        if s.etat == Etat::Echec {
            let attente = ESSAI * 2u32.saturating_pow(m.echecs.min(10));
            m.essayer_a = maintenant + attente.min(ESSAI_MAX);
            m.echecs += 1;
        }
        let ancien = depot::suivi(&self.ctx.state.read(), nom);
        self.noter(nom, ancien.as_ref(), &s).await;
        m.bilan = Some(s);
    }

    /// Envoie ce commit, au nom du dépôt.
    async fn envoi(
        &self,
        m: &Memoire,
        lu: &Contenu,
        avant: Option<Applique>,
        nouveau: Applique,
        essai: bool,
    ) -> Result<Value, String> {
        let d = &m.depot;
        let fichiers = lu.fichiers.as_ref().map_err(Clone::clone)?.iter();
        let fichiers = fichiers.map(|f| Fichier {
            nom: f.nom.clone(),
            texte: f.texte.clone(),
        });
        let demande = Demande {
            nom: d.name.clone(),
            fichiers: fichiers.collect(),
            retirer: d.retirer,
            prendre: false,
            essai,
        };
        let commit = Commit {
            depot: d.clone(),
            avant,
            nouveau,
        };
        let id = identite(d, &lu.commit);
        let r = envoyer(&self.ctx, &id, &demande, Some(&commit)).await;
        let (statut, v) = lire_reponse(r).await;
        match statut.is_success() {
            true => Ok(v),
            false => Err(refus(&v)),
        }
    }

    /// Applique ce commit, ou montre ce qu'il changerait s'il lui faut un accord.
    async fn essayer(
        &self,
        m: &Memoire,
        lu: &Contenu,
        accord: Option<String>,
        avant: Option<Applique>,
        pause: bool,
    ) -> Suivi {
        let nouveau = Applique {
            commit: lu.commit.clone(),
            titre: lu.titre.clone(),
            par: accord.clone().unwrap_or_default(),
            le: maintenant(),
            source: m.source.clone(),
        };
        let essai = accord.is_none();
        let v = match self.envoi(m, lu, avant, nouveau, essai).await {
            Ok(v) => v,
            Err(raison) => return echec(lu, &raison),
        };
        if essai {
            let reserve = reserve(&m.depot, lu);
            let suspendu = pause.then(|| match &reserve {
                Some(r) => format!("suivi en pause ; {r}"),
                None => "suivi en pause".into(),
            });
            return Suivi {
                raison: suspendu.or(reserve),
                objets: changements(&v),
                en_trop: en_trop(&v),
                ..simple(Etat::Attente, Some(vu(lu)))
            };
        }
        let (nom, commit) = (&m.depot.name, court(&lu.commit));
        ruche_journal::info!("dépôt {nom} : commit {commit} en service");
        Suivi {
            en_trop: en_trop(&v),
            ..simple(Etat::AJour, Some(vu(lu)))
        }
    }

    /// Remet comme dans le commit en service ce qui a été changé ailleurs.
    async fn corriger(
        &self,
        m: &Memoire,
        lu: &Contenu,
        a: &Applique,
        ancien: Option<Suivi>,
    ) -> Suivi {
        let envoi = self.envoi(m, lu, Some(a.clone()), a.clone(), false);
        let v = match envoi.await {
            Ok(v) => v,
            Err(raison) => {
                return echec(lu, &format!("un écart n'a pas pu être corrigé : {raison}"));
            }
        };
        let objets = changements(&v);
        let mut s = simple(Etat::AJour, Some(vu(lu)));
        s.en_trop = en_trop(&v);
        if !objets.is_empty() {
            let nom = &m.depot.name;
            ruche_journal::warn!("dépôt {nom} : écarts corrigés : {}", objets.join(", "));
            (s.objets, s.corrige) = (objets, Some(maintenant()));
        } else if let Some(x) = ancien.filter(|x| x.corrige.is_some() && x.vu == s.vu) {
            (s.objets, s.corrige) = (x.objets, x.corrige);
        }
        s
    }

    /// N'écrit que ce qui change : l'état est copié sur toutes les machines.
    async fn noter(&self, nom: &Name, ancien: Option<&Suivi>, s: &Suivi) {
        if ancien == Some(s) {
            return;
        }
        if let Some(r) = &s.raison {
            ruche_journal::warn!("dépôt {nom} : {r}");
        }
        if let Err(e) = self.ctx.state.write(s.ecriture(nom)).await {
            ruche_journal::warn!("dépôt {nom} : suivi non écrit : {e}");
        }
    }
}

fn vu(c: &Contenu) -> Vu {
    Vu {
        commit: c.commit.clone(),
        titre: c.titre.clone(),
        auteur: c.auteur.clone(),
        date: c.date,
    }
}

fn simple(etat: Etat, vu: Option<Vu>) -> Suivi {
    Suivi {
        etat,
        vu,
        raison: None,
        objets: vec![],
        corrige: None,
        en_trop: vec![],
    }
}

fn echec(lu: &Contenu, raison: &str) -> Suivi {
    Suivi {
        raison: Some(raison.chars().take(RAISON).collect()),
        ..simple(Etat::Echec, Some(vu(lu)))
    }
}

/// En secondes Unix.
fn maintenant() -> u64 {
    let le = SystemTime::now().duration_since(UNIX_EPOCH);
    le.unwrap_or_default().as_secs()
}

async fn lire_reponse(r: Response<Body>) -> (StatusCode, Value) {
    let statut = r.status();
    let corps = r.into_body().collect().await;
    let corps = corps.map(|c| c.to_bytes()).unwrap_or_default();
    (statut, serde_json::from_slice(&corps).unwrap_or_default())
}

/// Un refus, comme `ruche apply` l'afficherait.
fn refus(v: &Value) -> String {
    let rendus = v["diagnostics"].as_array().into_iter().flatten();
    let rendus: Vec<&str> = rendus.filter_map(|d| d["rendu"].as_str()).collect();
    if !rendus.is_empty() {
        return rendus.join("\n");
    }
    let texte = |c: &str| v[c].as_str().map(str::to_owned);
    let morceaux = [texte("erreur"), texte("aide")].into_iter().flatten();
    morceaux.collect::<Vec<_>>().join(" ; ")
}

fn changements(v: &Value) -> Vec<String> {
    let objets = v["objets"].as_array().into_iter().flatten();
    let lignes = objets.filter_map(|o| {
        let signe = match o["action"].as_str()? {
            "cree" => '+',
            "change" => '~',
            "retire" => '-',
            _ => return None,
        };
        Some(format!("{signe} {}", o["key"].as_str()?))
    });
    lignes.take(LIGNES).collect()
}

fn en_trop(v: &Value) -> Vec<String> {
    let objets = v["objets"].as_array().into_iter().flatten();
    let trop = objets.filter(|o| o["action"] == "en-trop");
    let noms = trop.filter_map(|o| o["key"].as_str().map(str::to_owned));
    noms.take(LIGNES).collect()
}

/// `GET /v1/depots` : où en est chaque dépôt.
pub(crate) fn liste(ctx: &ApiContext, id: &Identity) -> Response<Body> {
    if let Err(r) = verb_check(id, Verb::Read, &cle(&"tous".parse().expect("nom valide"))) {
        return error(StatusCode::FORBIDDEN, r, None);
    }
    let s = ctx.state.read();
    let depots = declares(&s).into_iter().map(|d| {
        json!({
            "nom": d.name,
            "url": d.url,
            "branche": d.branche,
            "dossier": d.dossier,
            "applique": depot::applique(&s, &d.name),
            "suivi": depot::suivi(&s, &d.name),
            "pause": depot::pause(&s, &d.name),
        })
    });
    let depots: Vec<Value> = depots.collect();
    json_body(StatusCode::OK, json!({ "depots": depots }))
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Accord {
    commit: String,
}

/// `POST /v1/depots/<nom>/accepter` : laisse passer le commit en attente, et
/// lui seul.
pub(crate) async fn accepter(
    ctx: &ApiContext,
    id: &Identity,
    nom: &str,
    req: Request<Incoming>,
) -> Response<Body> {
    let Ok(nom) = nom.parse::<Name>() else {
        return error(StatusCode::BAD_REQUEST, "nom invalide", None);
    };
    let k = cle(&nom);
    let cible = k.to_string();
    if let Err(r) = verb_check(id, Verb::Write, &k) {
        crate::server::note(ctx, id, "accepter", &cible, Outcome::Refus).await;
        return error(StatusCode::FORBIDDEN, r, None);
    }
    if let Err(r) = crate::acces::garde_objet(ctx, id, "accepter", Kind::Depot).await {
        return r;
    }
    let a: Accord = match read_json(req).await.map(serde_json::from_value) {
        Ok(Ok(a)) => a,
        Ok(Err(e)) => return error(StatusCode::BAD_REQUEST, format!("demande : {e}"), None),
        Err(r) => return r,
    };
    let (existe, suivi) = {
        let s = ctx.state.read();
        (s.get(&k).is_some(), depot::suivi(&s, &nom))
    };
    if !existe {
        let m = format!("aucun dépôt `{nom}`");
        return error(StatusCode::NOT_FOUND, m, Some("les voir : `ruche depot`"));
    }
    let attendu = suivi.filter(|s| s.etat == Etat::Attente).and_then(|s| s.vu);
    let Some(vu) = attendu.filter(|v| v.commit == a.commit) else {
        return coded(
            StatusCode::CONFLICT,
            "R1902",
            format!("le commit {} n'attend pas d'accord", court(&a.commit)),
            Some("un autre a pu arriver depuis : `ruche depot` montre celui qui attend"),
        );
    };
    let details = json!({ "commit": vu.commit, "titre": vu.titre });
    let trace = commit(ctx, id, "accepter", &cible, Outcome::Ok, Some(details));
    if let Err(e) = trace.await {
        return unavailable(&e);
    }
    let accepte = Accepte {
        commit: vu.commit.clone(),
        par: id.name.clone(),
    };
    match ctx.state.write(accepte.ecriture(&nom)).await {
        Ok(_) => json_body(StatusCode::OK, json!({ "depot": nom, "commit": vu.commit })),
        Err(e) => crate::noeud::ecriture_refusee(&e),
    }
}

/// `POST /v1/depots/<nom>/pause` et `/reprendre`.
pub(crate) async fn pause(
    ctx: &ApiContext,
    id: &Identity,
    nom: &str,
    suspendre: bool,
) -> Response<Body> {
    let Ok(nom) = nom.parse::<Name>() else {
        return error(StatusCode::BAD_REQUEST, "nom invalide", None);
    };
    let k = cle(&nom);
    let cible = k.to_string();
    let action = if suspendre { "pause" } else { "reprendre" };
    if let Err(r) = verb_check(id, Verb::Write, &k) {
        crate::server::note(ctx, id, action, &cible, Outcome::Refus).await;
        return error(StatusCode::FORBIDDEN, r, None);
    }
    let (existe, avant) = {
        let s = ctx.state.read();
        (s.get(&k).is_some(), depot::pause(&s, &nom))
    };
    if !existe {
        let m = format!("aucun dépôt `{nom}`");
        return error(StatusCode::NOT_FOUND, m, Some("les voir : `ruche depot`"));
    }
    let fait = json_body(StatusCode::OK, json!({ "depot": nom, "pause": suspendre }));
    if avant.is_some() == suspendre {
        return fait;
    }
    if let Err(e) = commit(ctx, id, action, &cible, Outcome::Ok, None).await {
        return unavailable(&e);
    }
    let p = Pause {
        par: id.name.clone(),
        le: maintenant(),
    };
    let ordre = depot::suspendre(&nom, suspendre.then_some(&p));
    match ctx.state.write(ordre).await {
        Ok(_) => fait,
        Err(e) => crate::noeud::ecriture_refusee(&e),
    }
}
