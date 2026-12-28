//! La machine d'un service que personne n'a nommée : fonctions pures.

use std::cmp::Reverse;

use ruche_config::{Kind, Object, ServiceSpec};
use ruche_core::human;
use ruche_lien::Role;
use ruche_state::{Placement, Registre, Store};

use crate::services::{cpu_promised_to, promised_to, system_share};

/// Ce qu'une machine peut recevoir.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Offre {
    /// Son numéro.
    pub id: u64,
    /// Elle répond en ce moment.
    pub presente: bool,
    /// Sa mémoire, en octets, si elle l'a dite.
    pub memoire: Option<u64>,
    /// Ses processeurs, si elle les a dits.
    pub processeurs: Option<u32>,
    /// Leur sorte : `x86_64`, `aarch64`.
    pub sorte: String,
}

/// Pourquoi chaque machine est écartée.
pub type Refus = Vec<String>;

fn autres<'a>(etat: &'a Store, groupe: &[&ServiceSpec]) -> Vec<&'a ServiceSpec> {
    let du_groupe =
        |s: &ServiceSpec| (groupe.iter()).any(|g| g.namespace == s.namespace && g.name == s.name);
    let tous = etat.list(Kind::Service, None).into_iter();
    tous.filter_map(|v| match &v.value {
        Object::Service(s) if !du_groupe(s) => Some(s),
        _ => None,
    })
    .filter(|s| etat.stopped(&s.namespace, &s.name).is_none())
    .collect()
}

/// Vrai si ce service, qui lit un secret, ne peut pas rester sur ce témoin : il
/// ne la nomme pas.
pub fn interdite(r: &Registre, s: &ServiceSpec, id: u64) -> bool {
    let nommee = s.node.is_some() && r.place(s.node.as_ref()) == Some(id);
    let temoin = r.numero(id).is_some_and(|m| m.role == Role::Temoin);
    temoin && !nommee && s.secrets().next().is_some()
}

/// Machine où mettre ensemble ces services, du même projet. `faute_de_mieux` :
/// là où il manque le moins de place, s'il en manque partout.
pub fn choisir(
    etat: &Store,
    place: &Placement,
    offres: &[Offre],
    groupe: &[&ServiceSpec],
    sorte: &str,
    faute_de_mieux: bool,
) -> Result<u64, Refus> {
    let Placement::Cluster { registre: r, .. } = place else {
        return Err(vec![]);
    };
    let secrets = groupe.iter().any(|s| s.secrets().next().is_some());
    let somme = |l: &[&ServiceSpec]| -> (u64, u64) {
        l.iter().fold((0, 0), |(m, c), s| {
            let (memoire, cpu) = (promised_to(s), cpu_promised_to(s));
            (m.saturating_add(memoire), c.saturating_add(cpu))
        })
    };
    let (veut, veut_cpu) = somme(groupe);
    let autres = autres(etat, groupe);
    let mut refus = Refus::new();
    let mut possibles = Vec::new();
    for (rang, id) in r.ordre.iter().enumerate() {
        let (Some(m), Some(o)) = (r.numero(*id), offres.iter().find(|o| o.id == *id)) else {
            continue;
        };
        // Celle que le service nomme lui convient, quelle qu'elle soit.
        let nommee = matches!(groupe, [s] if s.node.as_ref() == Some(&m.nom));
        let raison = match o.memoire {
            _ if !o.presente => Some("ne répond pas".to_owned()),
            Some(_) if nommee => None,
            _ if r.sans_auto.contains(id) => Some(format!(
                "fermée au placement (`ruche node auto {} oui`)",
                m.nom
            )),
            _ if secrets && m.role == Role::Temoin => {
                Some("témoin : ne reçoit un secret que si vous la nommez".to_owned())
            }
            None => Some("n'a pas encore dit sa mémoire".to_owned()),
            _ if o.sorte != sorte => Some(format!(
                "processeur {} : l'image n'y irait peut-être pas",
                o.sorte
            )),
            _ => None,
        };
        if let Some(raison) = raison {
            refus.push(format!("{} : {raison}", m.nom));
            continue;
        }
        let total = o.memoire.unwrap_or(0);
        let ici: Vec<&ServiceSpec> = (autres.iter().copied())
            .filter(|s| {
                let p = place.de(etat, s);
                p.is_some_and(|p| p.machine == Some(*id) || p.quitte == Some(*id))
            })
            .collect();
        let (promis, promis_cpu) = somme(&ici);
        let utile = total.saturating_sub(system_share(total));
        let reste = utile.saturating_sub(promis);
        if reste < veut {
            refus.push(format!(
                "{} : {} demandés, {} libres",
                m.nom,
                human(veut),
                human(reste)
            ));
        }
        let projet = |donnees: bool| {
            let mut du_projet = ici.iter().filter(|s| s.namespace == groupe[0].namespace);
            du_projet.any(|s| !donnees || s.is_stateful())
        };
        // En millièmes, et en manque quand ça dépasse.
        let part = |total: u64, pris: u64| {
            let (total, pris) = (i128::from(total.max(1)), i128::from(pris));
            (total - pris) * 1000 / total
        };
        let cpu = u64::from(o.processeurs.unwrap_or(1)) * 1000;
        let libre = (
            part(utile, promis.saturating_add(veut)),
            part(cpu, promis_cpu.saturating_add(veut_cpu)),
        );
        let tient = reste >= veut;
        let ensemble = (tient && projet(true), tient && projet(false));
        possibles.push((tient, ensemble, libre, Reverse(rang), *id));
    }
    possibles.sort_unstable();
    match possibles.pop() {
        Some((tient, .., id)) if tient || faute_de_mieux => Ok(id),
        _ => Err(refus),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ruche_lien::ClePublique;
    use ruche_state::{Bus, Command};

    const DSM: u64 = 1;
    const PC: u64 = 2;
    const VPS: u64 = 3;

    fn service(chemin: &str, memoire: &str, fin: &str) -> ServiceSpec {
        let (ns, nom) = chemin.rsplit_once('/').unwrap();
        let t = format!(
            "api = \"ruche/v1\"\nkind = \"service\"\nname = \"{nom}\"\nnamespace = \"{ns}\"\n[image]\nref = \"docker.io/x/y@sha256:{}\"\n[resources]\ncpu = \"1\"\nmemory = \"{memoire}\"\n[probe]\ntcp = true\nport = 80\n{fin}",
            "0".repeat(64)
        );
        let o = ruche_config::load(std::path::Path::new("t"), &t).unwrap();
        let Object::Service(s) = o.object else {
            unreachable!()
        };
        s
    }

    struct Cas {
        etat: Store,
        r: Registre,
        offres: Vec<Offre>,
    }

    impl Cas {
        /// dsm01 : 8 Gio, pc : 32, ionos (témoin) : 2.
        fn neuf() -> Self {
            let k = |b| ClePublique::depuis([b; 32]);
            let mut r = Registre::nouveau("dsm01".parse().unwrap(), k(1), vec![]);
            r.ajouter("pc".parse().unwrap(), k(2), Role::Confiance, vec![]);
            r.ajouter("ionos".parse().unwrap(), k(3), Role::Temoin, vec![]);
            let offre = |id, gio: u64| Offre {
                id,
                presente: true,
                memoire: Some(gio << 30),
                processeurs: Some(8),
                sorte: std::env::consts::ARCH.into(),
            };
            Cas {
                etat: Store::new(Bus::new(4)),
                r,
                offres: vec![offre(DSM, 8), offre(PC, 32), offre(VPS, 2)],
            }
        }

        fn met(&mut self, s: ServiceSpec, sur: u64) {
            let (ns, nom) = (s.namespace.clone(), s.name.clone());
            self.etat.apply(Command::Put(Box::new(Object::Service(s))));
            self.etat.apply(Command::choisir(&ns, &nom, Some(sur)));
        }

        fn choix(&self, s: &ServiceSpec, faute_de_mieux: bool) -> Result<u64, Refus> {
            let p = Placement::Cluster {
                moi: 1,
                registre: self.r.clone(),
            };
            choisir(
                &self.etat,
                &p,
                &self.offres,
                &[s],
                std::env::consts::ARCH,
                faute_de_mieux,
            )
        }
    }

    /// Toutes les copies tournent sur la même machine : elles y comptent toutes.
    #[test]
    fn every_copy_takes_its_room() {
        let mut c = Cas::neuf();
        c.r.ordre = vec![DSM, PC, VPS];
        c.offres[0].memoire = Some(40 << 30);
        let mut s = service("a/x/web", "4Gi", "");
        assert_eq!(c.choix(&s, false), Ok(DSM));
        s.copies = 9;
        assert_eq!(c.choix(&s, false), Ok(DSM));
        c.offres[0].memoire = Some(32 << 30);
        assert!(c.choix(&s, false).is_err(), "36 Gio ne tiennent nulle part");
        // Celles d'un service déjà placé aussi.
        s.copies = 7;
        c.met(s, DSM);
        assert_eq!(c.choix(&service("b/y/api", "4Gi", ""), false), Ok(PC));
    }

    #[test]
    fn the_emptiest_machine_then_the_rest_of_the_project() {
        let mut c = Cas::neuf();
        let web = service("a/x/web", "1Gi", "");
        assert_eq!(c.choix(&web, false), Ok(PC));
        c.met(service("b/gros", "24Gi", ""), PC);
        assert_eq!(c.choix(&web, false), Ok(DSM));
        // À côté des services du même projet, d'abord de ses données.
        c.met(service("a/x/cache", "64Mi", ""), PC);
        assert_eq!(c.choix(&web, false), Ok(PC));
        c.met(
            service("a/x/base", "64Mi", "[volumes.d]\npath = \"/d\"\n"),
            PC,
        );
        assert_eq!(c.choix(&web, false), Ok(DSM), "sa base est sur dsm01");
        // Sauf s'il n'y tient pas.
        c.met(service("b/autre", "7Gi", ""), DSM);
        assert_eq!(c.choix(&web, false), Ok(PC));
        // Arrêté, un service ne prend pas de place.
        c.etat.apply(Command::stop(
            &"b".parse().unwrap(),
            &"autre".parse().unwrap(),
            "alice",
        ));
        assert_eq!(c.choix(&web, false), Ok(DSM));
    }

    #[test]
    fn impossible_machines_say_why() {
        let mut c = Cas::neuf();
        c.offres[0].presente = false;
        c.r.laisser_placer(PC, false);
        let jeton = service("a/x/web", "64Mi", "[env]\nA = { secret = \"jeton\" }\n");
        let refus = c.choix(&jeton, true).unwrap_err();
        assert_eq!(refus[0], "dsm01 : ne répond pas");
        assert!(refus[1].starts_with("pc : fermée"), "{refus:?}");
        assert!(refus[2].starts_with("ionos : témoin"), "{refus:?}");
        assert_eq!(c.choix(&service("a/x/web", "64Mi", ""), false), Ok(VPS));
        let gros = service("a/x/web", "4Gi", "");
        let refus = c.choix(&gros, false).unwrap_err();
        assert_eq!(refus[2], "ionos : 4 Gio demandés, 1,7 Gio libres");
        assert_eq!(c.choix(&gros, true), Ok(VPS), "faute de mieux");
        c.offres[2].sorte = "autre".into();
        assert!(c.choix(&gros, true).is_err());
    }
}
