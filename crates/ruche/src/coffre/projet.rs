//! Essai d'un projet entier : `ruche sauvegarde essayer -n <projet>`.
//!
//! Chaque service est rendu de sa dernière copie sur des volumes neufs, puis tous sont lancés
//! à part, ensemble : ils se trouvent par leurs noms, et chacun doit être prêt. Rien ne sort
//! de leur réseau ([`super::banc`]) : ils ont les vrais secrets, et un vrai courriel partirait
//! sinon. Ni le service ni ses volumes ne sont touchés, aucun port n'est ouvert, et ce que les
//! services écrivent n'est ni montré ni gardé.
//!
//! Seulement à la demande : il faut la place et la mémoire d'un projet de plus. Comme les
//! autres essais, il laisse passer copies et restaurations, et le démarrage balaie ce qu'un
//! démon tué a laissé.

use std::collections::BTreeMap;
use std::time::Instant;

use ruche_api::{Porteur, Restauration, sans_copie};
use ruche_config::{Kind, Object, ServiceSpec};
use ruche_core::{Name, NamespacePath, human};
use serde_json::{Value, json};
use tokio::sync::mpsc;

use super::Echec;
use super::essai::reporte;
use super::hote::Volumes;
use super::reprise::{Lieux, Neufs, nom};
use super::restaurer::{Coupure, Poste, Prete, derniere};
use super::service::{Coffre, cle_objet, destinations, rien};

/// Début des clés dans l'état local, suivi du projet.
const PREFIXE: &str = "coffre/projet/";
/// Place laissée libre par service, en plus de sa copie et de 5 %.
const MARGE: u64 = 64 << 20;

/// Un service à relancer.
struct Role {
    spec: ServiceSpec,
    /// Il a une copie à rendre.
    copie: bool,
    /// Ce que l'essai ne peut pas dire de lui.
    notes: Vec<String>,
    /// Pourquoi, prêt ou non, une restauration y perdrait quelque chose.
    manque: Option<String>,
}

/// Des volumes prêts, effacés quand il disparaît.
enum Rendu {
    Copie(Box<Prete>),
    Vide(Neufs),
}

/// Les services d'un projet, et ceux qui ne seront pas relancés avec pourquoi.
type Troupe = (Vec<Role>, Vec<(Name, String)>);

impl Coffre {
    /// Relance un projet à part avec ses dernières copies. `resultat` : `pret`, `echec` ou
    /// `reporte`. L'erreur : rien à essayer.
    pub(super) async fn essayer_projet(
        &self,
        ns: &NamespacePath,
        maintenant: i64,
    ) -> Result<Value, Echec> {
        let _en_cours = self.entrer().await?;
        let (roles, absents) = self.troupe(ns)?;
        let reporter =
            |raison: String| Ok(json!({ "projet": ns, "resultat": "reporte", "raison": raison }));
        if let Some(raison) = self.empechement(0, true) {
            return reporter(raison.into());
        }
        let limites = roles.iter().map(|r| r.spec.resources.memory.0).sum();
        if let Some(raison) = self.trop_pour(limites) {
            return reporter(raison);
        }
        if let Some(raison) = self.place_pour(&roles).await? {
            return reporter(raison);
        }
        let _tour = self.essais.prendre()?;
        let debut = Instant::now();
        let (mut coupure, fil) = self.coupure();
        let essai = self.relancer_a_part(ns, roles, &mut coupure);
        let services = match self.sauf_a_ceder(&fil, essai).await {
            Ok(s) => s,
            Err(e) if reporte(&e) => return reporter(e.texte),
            Err(e) => return Err(e.sans_detail()),
        };
        let prets = services.iter().all(|s| s["pret"] == true);
        let entier = services.iter().all(|s| s["manque"].is_null());
        let absents: Vec<Value> = absents
            .iter()
            .map(|(n, r)| json!({ "service": n, "raison": r }))
            .collect();
        let v = json!({
            "projet": ns,
            "resultat": if prets { "pret" } else { "echec" },
            "mauvais": !prets || !entier,
            "a": maintenant,
            "secondes": debut.elapsed().as_secs_f64(),
            "services": services,
            "absents": absents,
        });
        let octets = serde_json::to_vec(&v).expect("sérialisation sans échec");
        if let Err(e) = self
            .essais
            .local()
            .ecrire(&format!("{PREFIXE}{ns}"), &octets)
        {
            ruche_journal::error!("essai du projet {ns} non enregistré : {e}");
        }
        Ok(v)
    }

    /// Le dernier essai de chaque projet qui existe encore ici.
    pub(super) fn projets_essayes(&self) -> Vec<Value> {
        let local = self.essais.local();
        let state = self.state.read();
        let cles = local.cles(PREFIXE).unwrap_or_default().into_iter();
        cles.filter(|c| {
            let ns = c[PREFIXE.len()..].parse::<NamespacePath>();
            ns.is_ok_and(|ns| !state.list(Kind::Service, Some(&ns)).is_empty())
        })
        .filter_map(|c| serde_json::from_slice(&local.lire(&c).ok()??).ok())
        .collect()
    }

    /// Qui relancer. Une partie du projet sur une autre machine : il ne peut pas l'être d'ici.
    fn troupe(&self, ns: &NamespacePath) -> Result<Troupe, Echec> {
        if !self.hote.lance() {
            return Err(rien("ce démon ne lance aucun conteneur"));
        }
        let state = self.state.read();
        let placement = self.state.placement(&state);
        let (mut roles, mut absents, mut loin) = (vec![], vec![], vec![]);
        for v in state.list(Kind::Service, Some(ns)) {
            let Object::Service(s) = &v.value else {
                continue;
            };
            if s.namespace != *ns {
                continue;
            }
            let porteur = Porteur::de(&state, &placement, s);
            if !porteur.ici {
                loin.push(format!("`{}`", s.name));
                continue;
            }
            if let Some(par) = state.stopped(ns, &s.name) {
                absents.push((s.name.clone(), format!("arrêté par {par}")));
                continue;
            }
            let copie = destinations(&state, &porteur, s).is_ok();
            let mut notes = vec![];
            if !copie && s.volumes.values().any(|v| !v.ephemere) {
                notes.push("aucune copie de ses volumes : lancé avec des volumes vides".into());
            }
            if !s.containers.is_empty() {
                notes.push("sans ses conteneurs ajoutés".into());
            }
            if s.copies > 1 {
                notes.push(format!("une seule copie sur {}", s.copies));
            }
            let mut spec = s.clone();
            if let Some(r) = &mut spec.sauvegarde {
                // Tout doit être là avant de le lancer.
                r.demarrer_apres.clear();
            }
            roles.push(Role {
                spec,
                copie,
                notes,
                manque: sans_copie(&state, &placement, s),
            });
        }
        for v in state.list(Kind::Tache, Some(ns)) {
            let k = v.value.key();
            if k.namespace == *ns {
                absents.push((k.name, "une tâche : elle n'est pas lancée".into()));
            }
        }
        if !loin.is_empty() {
            return Err(rien(format!(
                "le projet `{ns}` tourne en partie sur une autre machine ({}) : ses données n'en viennent pas pour un essai",
                loin.join(", ")
            )));
        }
        if roles.is_empty() {
            return Err(Echec::new(
                "R1726",
                format!("aucun service à relancer dans le projet `{ns}`"),
            ));
        }
        Ok((roles, absents))
    }

    /// Pourquoi la place manque pour tous ensemble. Chacun est regardé de plus près avant
    /// d'être rendu.
    async fn place_pour(&self, roles: &[Role]) -> Result<Option<String>, Echec> {
        let mut voulu = 0u64;
        for r in roles.iter().filter(|r| r.copie) {
            let copies = self.suivis.lire();
            let siennes = copies.get(&nom(&cle_objet(&r.spec)));
            let tailles = siennes.into_iter().flat_map(BTreeMap::values);
            let mut taille = tailles
                .filter_map(|s| derniere(s))
                .map(|c| c.octets)
                .max()
                .unwrap_or(0);
            if r.spec.load.is_some() {
                // Un export ne dit pas la taille de la base.
                let gardes = r.spec.volumes.iter().filter(|(_, v)| !v.ephemere);
                let gardes = gardes.map(|(n, _)| n.to_string()).collect();
                taille = taille.max(self.hote.occupe(&r.spec, gardes).await);
            }
            voulu = voulu.saturating_add(taille + taille / 20 + MARGE);
        }
        voulu = voulu.saturating_add(self.place_gardee());
        let libre = self.hote.libre()?.saturating_sub(self.a_venir());
        Ok((voulu > libre).then(|| {
            format!(
                "pas assez de place pour une seconde fois ses données : il faut {}, il reste {}",
                human(voulu),
                human(libre)
            )
        }))
    }

    /// Rend chaque copie, puis lance tout. Une copie qui ne se rend pas suffit à juger : les
    /// autres sont encore essayées, mais rien n'est lancé.
    async fn relancer_a_part(
        &self,
        ns: &NamespacePath,
        roles: Vec<Role>,
        coupure: &mut Coupure,
    ) -> Result<Vec<Value>, Echec> {
        let mut lignes: BTreeMap<Name, Value> = BTreeMap::new();
        let mut prets = vec![];
        let mut rendus = vec![];
        for role in roles {
            let mut l = json!({
                "service": role.spec.name,
                "pret": false,
                "manque": role.manque,
                "notes": role.notes,
            });
            match self.rendre_role(&role, coupure).await {
                Ok((rendu, volumes)) => {
                    if let Rendu::Copie(p) = &rendu {
                        (l["disque"], l["prise"]) = (json!(p.disque()), json!(p.date()));
                        if let Some(m) = p.manque() {
                            l["manque"] = json!(m);
                        }
                        let dites = l["notes"].as_array_mut().expect("un tableau");
                        dites.extend(p.alertes.iter().map(|a| json!(a)));
                    }
                    rendus.push(rendu);
                    prets.push((role.spec.clone(), volumes));
                }
                Err(e) if reporte(&e) && e.code != "R1726" => return Err(e),
                Err(e) => l["raison"] = json!(e.sans_detail().to_string()),
            }
            lignes.insert(role.spec.name, l);
        }
        if prets.len() < lignes.len() {
            for (s, _) in prets {
                lignes.get_mut(&s.name).expect("la sienne")["raison"] =
                    json!("pas lancé : il manque un autre service");
            }
            return Ok(lignes.into_values().collect());
        }
        for r in coupure.sous(self.hote.ensemble(ns, prets)).await? {
            let l = lignes.get_mut(&r.service).expect("la sienne");
            match r.pret {
                Ok(d) => (l["pret"], l["secondes"]) = (json!(true), json!(d.as_secs_f64())),
                Err(e) => l["raison"] = json!(e),
            }
        }
        // Plus rien ne s'en sert.
        drop(rendus);
        Ok(lignes.into_values().collect())
    }

    /// Volumes neufs d'un service : de sa copie, vides pour le reste.
    async fn rendre_role(
        &self,
        role: &Role,
        coupure: &mut Coupure,
    ) -> Result<(Rendu, Volumes), Echec> {
        let s = &role.spec;
        let k = cle_objet(s);
        let rendu = if role.copie {
            let (tx, _) = mpsc::channel(1);
            let poste = Poste(tx);
            let r = Restauration {
                service: k,
                copie: None,
                depuis: None,
                annuler: false,
                renoncer: false,
                avant: None,
            };
            let (candidats, pannes) = self.candidats(s, &r, &poste, coupure).await?;
            let mut p = self
                .preparer(s, &r, candidats, None, &poste, coupure)
                .await?;
            p.alertes.extend(pannes);
            Rendu::Copie(Box::new(p))
        } else {
            Rendu::Vide(Lieux::new(&self.hote.racine(), &nom(&k)).neufs(true))
        };
        let dossier = match &rendu {
            Rendu::Copie(p) => p.dossier(),
            Rendu::Vide(n) => &n.dossier,
        };
        let noms: Vec<String> = s.volumes.keys().map(ToString::to_string).collect();
        if noms.is_empty() {
            return Ok((rendu, Volumes::default()));
        }
        let volumes = coupure.sous(self.hote.neufs(s, noms, dossier)).await?;
        Ok((rendu, volumes))
    }
}
