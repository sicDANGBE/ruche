//! Ce qui ne va pas dans les copies de cette machine : `ruche sauvegarde`, `ruche status`,
//! `ruche doctor`, `ruche monitor` et les alertes le disent tous d'ici.
//!
//! Un problème, une ligne, avec quoi faire. Rien pour qui n'a déclaré aucun disque de
//! sauvegarde. Un titre nomme une alerte : ce qui change d'un jour à l'autre va dans le
//! détail.

use std::collections::BTreeMap;
use std::time::SystemTime;

use ruche_api::{Porteur, Sealer, sans_copie};
use ruche_config::{Kind, Lieu, Object};
use serde_json::{Value, json};

use super::Echec;
use super::etat::{Essai, Suivi, secondes};
use super::horaire::ATTEND;
use super::machine::MACHINE;
use super::service::{Coffre, destinations, disques, nom_machine};

const JOUR: u64 = 24 * 3600;
/// Âge de la dernière copie complète d'un service sans horaire, avant de le dire.
const VIEILLE: u64 = 30 * JOUR;
/// Services nommés dans un détail.
const NOMMES: usize = 5;

/// Un problème.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Probleme {
    code: &'static str,
    titre: String,
    detail: String,
    remede: String,
    /// La ligne du service le dit déjà.
    dit: bool,
}

/// Copies prévues qui manquent sur un disque.
struct Manques {
    passages: u32,
    depuis: u64,
    /// Par code : ce qui s'est passé, et pour quels services.
    causes: BTreeMap<String, (Echec, Vec<String>)>,
}

/// « a, b, c, d, e et 3 autres »
fn nommer(noms: &[String]) -> String {
    let debut = noms[..noms.len().min(NOMMES)].join(", ");
    match noms.len().saturating_sub(NOMMES) {
        0 => debut,
        1 => format!("{debut} et 1 autre"),
        n => format!("{debut} et {n} autres"),
    }
}

/// Deux passages prévus de suite sans copie complète, ou un seul que rien n'a refait en un
/// jour : l'horaire est peut-être hebdomadaire. De même deux passages coupés en route : une
/// seule coupure se rattrape au retour.
fn dure(s: &Suivi, maintenant: u64) -> bool {
    let un = s.manques == 1 || s.coupures >= 2;
    s.manques >= 2 || (un && maintenant.saturating_sub(s.depuis) >= JOUR)
}

fn manquees(disque: &str, m: &Manques) -> Probleme {
    let sur = format!("copies prévues manquées sur « {disque} »");
    let mut causes = m.causes.values();
    let services: Vec<&String> = causes.clone().flat_map(|(_, s)| s).collect();
    let titre = match services[..] {
        [seul] => format!("{seul} : {sur}"),
        _ => sur,
    };
    let fois = match m.passages {
        0 => "commencées, puis coupées à chaque fois".to_owned(),
        1 => "un passage".to_owned(),
        n => format!("{n} passages de suite"),
    };
    let raisons = causes.clone();
    let raisons = raisons.map(|(e, s)| format!("{} : {} : {}", nommer(s), e.code, e.texte));
    let raisons: Vec<String> = raisons.collect();
    Probleme {
        code: "R1680",
        titre,
        detail: format!(
            "{fois}, depuis le {} ; {}",
            ruche_core::utc(m.depuis * 1000),
            raisons.join(" ; ")
        ),
        remede: match causes.next() {
            Some((e, _)) if e.code == "R1725" => {
                "laissez cette machine allumée jusqu'à la fin de la copie, ou choisissez une autre `heure`"
            }
            Some((e, _)) => e.aide(),
            None => "",
        }
        .into(),
        dit: false,
    }
}

impl Coffre {
    /// Tout ce qui ne va pas, pour l'API et pour les autres écrans.
    pub fn problemes(&self) -> Vec<Value> {
        let tous = self.examiner(secondes(SystemTime::now())).into_iter();
        let un = |p: Probleme| {
            json!({
                "code": p.code,
                "titre": p.titre,
                "detail": p.detail,
                "remede": p.remede,
                "dit": p.dit,
            })
        };
        tous.map(un).collect()
    }

    /// Code et titre de chacun, pour `ruche monitor` et les autres machines.
    pub fn soucis(&self) -> Vec<(String, String)> {
        let tous = self.examiner(secondes(SystemTime::now())).into_iter();
        tous.map(|p| (p.code.to_owned(), p.titre)).collect()
    }

    fn examiner(&self, maintenant: u64) -> Vec<Probleme> {
        // Lus avant d'ouvrir l'état : ils le lisent eux-mêmes.
        let (voulus, noms) = (self.horaires_voulus(), self.noms_ici());
        let suivis = self.suivis.lire();
        let sujets = self.sujets().unwrap_or_default();
        let heure = i64::try_from(maintenant).unwrap_or(i64::MAX);
        let verrouille = self.keyring.is_locked();
        let essais = self.essais.soucis(&sujets, verrouille, heure);
        let abimes = self.abimes(&noms, maintenant);
        let machine = self.ici_id().ok();
        let seule = !self.state.en_cluster();
        let state = self.state.read();
        if disques(&state).next().is_none() {
            return vec![];
        }
        let placement = self.state.placement(&state);
        let moi = machine.map(|id| nom_machine(&state, id));

        let mut manques: BTreeMap<String, Manques> = BTreeMap::new();
        let mut noter = |service: &str, disque: &str, arrete: bool| {
            let suivi = suivis.get(service).and_then(|d| d.get(disque));
            let Some(s) = suivi.filter(|s| dure(s, maintenant)) else {
                return;
            };
            // Arrêté exprès, il ne peut rien exporter : ses données ne changent pas. Et une
            // copie qui attend la fin d'une restauration est sur la ligne du service.
            let vaut = |e: &&Echec| e.code != ATTEND && (!arrete || e.code != "R1722");
            let Some(e) = s.echec.as_ref().filter(vaut) else {
                return;
            };
            let siens = manques.entry(disque.to_owned()).or_insert(Manques {
                passages: 0,
                depuis: s.depuis,
                causes: BTreeMap::new(),
            });
            siens.passages = siens.passages.max(s.manques);
            siens.depuis = siens.depuis.min(s.depuis);
            let cause = siens.causes.entry(e.code.clone());
            let cause = cause.or_insert_with(|| (e.clone(), vec![]));
            cause.1.push(service.to_owned());
        };
        for d in noms.iter() {
            noter(MACHINE, d, false);
        }

        let (mut vieilles, mut nulle_part) = (vec![], vec![]);
        let (mut jamais, mut memes) = (vec![], vec![]);
        for v in state.list(Kind::Service, None) {
            let Object::Service(s) = &v.value else {
                continue;
            };
            let porteur = Porteur::de(&state, &placement, s);
            // Un témoin ne copie rien : la ligne de chaque service le dit.
            if !porteur.ici || porteur.temoin {
                continue;
            }
            let nom = format!("{}/{}", s.namespace, s.name);
            if sans_copie(&state, &placement, s).is_some() {
                nulle_part.push(nom);
                continue;
            }
            let Ok(vers) = destinations(&state, &porteur, s) else {
                continue;
            };
            let arrete = state.stopped(&s.namespace, &s.name).is_some();
            vers.iter()
                .for_each(|(d, _)| noter(&nom, d.as_str(), arrete));

            let sur_place = |d: &Lieu| {
                matches!(d, Lieu::Vm { .. })
                    && (seule || moi.as_ref().is_some_and(|m| d.joint_de(m)))
            };
            let connus = || vers.iter().filter_map(|(_, d)| d.as_ref());
            if connus().next().is_some() && connus().all(|d| sur_place(&d.lieu)) {
                memes.push(nom.clone());
            }

            let siens = suivis.get(&nom);
            let siens = vers.iter().filter_map(|(d, _)| siens?.get(d.as_str()));
            let siens: Vec<&Suivi> = siens.collect();
            let bonne = siens
                .iter()
                .filter_map(|s| Some(s.bonne.as_ref()?.date))
                .max();
            // Une autre, en cours, ne change encore rien.
            let faite = |s: &&Suivi| match s.essai {
                Essai::Faite(_) => s.echec.is_none(),
                Essai::EnCours(_) => s.manques > 0 && s.echec.is_none(),
                Essai::Manquee(..) => false,
            };
            // Sans placement connu, son horaire ne l'est pas non plus.
            let a_l_heure = voulus.as_ref().is_none_or(|v| v.contains_key(&nom));
            let vieille = match a_l_heure {
                // Écrites, mais jamais complètes. Une autre, bonne et plus récente, suffit.
                true => siens
                    .iter()
                    .any(|s| faite(s) && dure(s, maintenant) && bonne.is_none_or(|b| b < s.depuis)),
                false => bonne.is_some_and(|b| maintenant.saturating_sub(b) >= VIEILLE),
            };
            if vieille {
                let date = bonne.map(|b| ruche_core::utc(b * 1000));
                let date = date.unwrap_or_else(|| "jamais complète".into());
                vieilles.push(format!("{nom} ({date})"));
            } else if !a_l_heure && bonne.is_none() && !siens.iter().any(faite) {
                jamais.push(nom);
            }
        }
        drop(state);

        let mut tous: Vec<Probleme> = manques.iter().map(|(d, m)| manquees(d, m)).collect();
        let mut dire = |code, titre: &str, services: &[String], suite: &str, remede: &str, dit| {
            if !services.is_empty() {
                tous.push(Probleme {
                    code,
                    titre: titre.into(),
                    detail: nommer(services) + suite,
                    remede: remede.into(),
                    dit,
                });
            }
        };
        dire(
            "W1681",
            "dernière copie complète trop vieille",
            &vieilles,
            "",
            "`ruche sauvegarde` dit ce qui manque aux dernières ; relancez avec `ruche sauvegarde lancer`",
            false,
        );
        dire(
            "W1682",
            "données copiées nulle part",
            &nulle_part,
            "",
            "`defaut = true` dans un disque de sauvegarde, ou `[sauvegarde]` dans le service ; si ces données ne comptent pas, `ephemere = true` sur le volume",
            true,
        );
        dire(
            "W1682",
            "services jamais copiés, et sans horaire",
            &jamais,
            "",
            "`ruche sauvegarde lancer`, ou un horaire dans le disque, comme `heure = \"03:00\"` et `fuseau = \"Europe/Paris\"`",
            false,
        );
        dire(
            "W1683",
            "aucune copie hors de cette machine",
            &memes,
            " : un vol, un feu ou un pirate emporterait les données et leurs copies",
            "ajoutez à `vers` le disque d'une autre machine, un S3 ou un NFS ; vous gardez un second disque ailleurs ? voir W1683 dans docs/guide-sante.md",
            false,
        );
        dire(
            "W1689",
            "copies sans essai de restauration depuis deux semaines",
            &essais.sans,
            "",
            "réglez ce qui est dit, ou lancez-en un : `ruche sauvegarde essayer <service> -n <namespace>`",
            false,
        );
        for (service, disque, detail) in essais.echecs {
            let (ns, n) = service.rsplit_once('/').unwrap_or_default();
            let quoi = match detail.contains("R1728") {
                true => "un autre disque a peut-être une bonne copie ; vérifiez celui-ci",
                false => "vérifiez `export` et `[load]`",
            };
            tous.push(Probleme {
                code: "R1687",
                titre: format!("{service} : sa copie sur « {disque} » ne se recharge pas"),
                detail,
                remede: format!(
                    "{quoi}, recopiez avec `ruche sauvegarde lancer {n} -n {ns}`, puis `ruche sauvegarde essayer {n} -n {ns}`"
                ),
                dit: false,
            });
        }
        for (service, disque, detail) in essais.differents {
            let (ns, n) = service.rsplit_once('/').unwrap_or_default();
            tous.push(Probleme {
                code: "W1688",
                titre: format!("{service} : rechargée, sa copie sur « {disque} » n'est pas identique"),
                detail,
                remede: format!(
                    "comparez `export` et `[load]` : l'un oublie ou change des données ; puis `ruche sauvegarde essayer {n} -n {ns}`. Voir « Recharger une base » dans docs/reference-sauvegarde.md"
                ),
                dit: false,
            });
        }
        for d in &noms {
            let Some(n) = self.suivis.plein_dans(d) else {
                continue;
            };
            let quand = match n {
                0 => "moins d'un jour".to_owned(),
                1 => "1 jour".to_owned(),
                n => format!("{n} jours"),
            };
            tous.push(Probleme {
                code: "W1684",
                titre: format!("disque de sauvegarde « {d} » bientôt plein"),
                detail: format!("dans {quand} environ, au rythme des dernières copies"),
                remede: "faites-y de la place, ou prenez-en un plus grand ; ce que le ménage retire ne rend sa place qu'après 30 jours".into(),
                dit: false,
            });
        }
        for (quoi, dit) in self.menages.arretes(&noms, self.delais.menage) {
            tous.push(Probleme {
                code: "W1685",
                titre: format!("{quoi} : les vieilles copies ne partent plus"),
                detail: dit,
                remede: "« Quand le ménage refuse », dans docs/reference-sauvegarde.md".into(),
                dit: false,
            });
        }
        tous.extend(abimes.into_iter().map(|s| Probleme {
            code: s.code,
            titre: s.titre,
            detail: s.detail,
            remede: s.remede.into(),
            dit: false,
        }));
        tous
    }
}
