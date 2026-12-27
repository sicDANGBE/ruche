//! Rattacher une machine qui a déjà des services : ce qu'elle a, ce qui s'y
//! oppose, et son entrée dans l'état du cluster en une seule écriture.

use std::collections::{BTreeMap, BTreeSet};

use ruche_config::{Kind, Listen, NamespaceSpec, Object, ObjectKey};
use ruche_core::{Name, NamespacePath};
use ruche_lien::Machine;
use ruche_net::PortRange;
use ruche_state::{Annonce, Command, Store};
use serde::{Deserialize, Serialize};
use zeroize::Zeroize;

use crate::remise::cle_secret;

/// Ce qu'une machine apporte. Les secrets y sont en clair : il ne passe que par
/// le lien, vers le maître.
#[derive(Clone, Default, Serialize, Deserialize)]
pub(super) struct Inventaire {
    /// Ce qu'elle sait lire.
    pub annonce: Option<Annonce>,
    /// Namespaces, services, secrets, portes et envols.
    pub objets: Vec<Object>,
    /// Valeur de chaque secret, par clé d'objet.
    pub valeurs: BTreeMap<String, Vec<u8>>,
    /// Services arrêtés, et par qui.
    pub arretes: Vec<(NamespacePath, Name, String)>,
    /// Clé des volumes de chaque namespace.
    pub volumes: BTreeMap<String, Vec<u8>>,
    /// Certificats et compte de l'autorité, par étiquette.
    pub certificats: BTreeMap<String, Vec<u8>>,
    /// Ports de ses portes `tls`.
    pub ports: PortRange,
}

impl std::fmt::Debug for Inventaire {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Inventaire({} objets)", self.objets.len())
    }
}

impl Zeroize for Inventaire {
    fn zeroize(&mut self) {
        let valeurs = self.valeurs.values_mut();
        let toutes = valeurs.chain(self.volumes.values_mut());
        toutes
            .chain(self.certificats.values_mut())
            .for_each(Zeroize::zeroize);
    }
}

/// Une raison de ne rien rattacher.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Conflit {
    /// Ce qui ne va pas.
    pub quoi: String,
    /// Quoi faire.
    pub remede: String,
}

fn conflit(quoi: String, remede: impl Into<String>) -> Conflit {
    Conflit {
        quoi,
        remede: remede.into(),
    }
}

/// Types d'objets qui suivent une machine. Les autres (personnes, droits,
/// socle) sont ceux du cluster.
const REPRIS: [Kind; 5] = [
    Kind::Namespace,
    Kind::Secret,
    Kind::Service,
    Kind::Envol,
    Kind::Porte,
];

/// Objets d'une machine seule, dans l'ordre où ils s'écrivent, et noms de ce
/// qui ne la suit pas.
pub(super) fn trier(etat: &Store) -> (Vec<Object>, Vec<String>) {
    let repris = REPRIS.iter().flat_map(|k| etat.list(*k, None));
    let repris = repris.map(|v| v.value.clone()).collect();
    let autres = Kind::ALL.iter().filter(|k| !REPRIS.contains(k));
    let autres = autres.flat_map(|k| etat.list(*k, None));
    let mut laisses: Vec<String> = autres
        .map(|v| {
            let k = v.value.key();
            format!("{} {}", k.kind, k.name)
        })
        .collect();
    let facteurs = etat
        .blob_keys("mfa/")
        .filter(|k| etat.blob(k).is_some_and(|b| !b.is_empty()));
    laisses.extend(facteurs.map(|k| format!("second facteur de {}", &k["mfa/".len()..])));
    (repris, laisses)
}

/// Tout ce qui empêche `de` d'apporter cet inventaire dans l'état `etat`.
///
/// Rien n'est à deviner d'une machine louée : elle ne peut ni changer un
/// réglage du cluster, ni se servir d'un secret qu'elle n'apporte pas.
pub(super) fn conflits(etat: &Store, de: &Machine, inv: &Inventaire) -> Vec<Conflit> {
    let mut out = Vec::new();
    let apportes: BTreeMap<ObjectKey, &Object> = inv.objets.iter().map(|o| (o.key(), o)).collect();
    let mut essai = etat.copie();
    for o in &inv.objets {
        essai.essayer(Command::Put(Box::new(chez(o, de))));
    }
    let regles = namespaces_differents(etat, &inv.objets);
    out.extend(regles.iter().map(|n| {
        conflit(
            format!("le namespace `{n}` n'est pas réglé de la même façon ici et dans le cluster"),
            "envoyez le même fichier aux deux, ou donnez un autre nom à l'un des deux",
        )
    }));
    out.extend(sorties_differentes(etat, &apportes));
    for o in &inv.objets {
        let cle = &o.key();
        if !REPRIS.contains(&cle.kind) {
            out.push(conflit(
                format!("objet inattendu : {cle}"),
                "mettez Ruche à jour",
            ));
            continue;
        }
        // Dits plus haut, une fois par namespace.
        if matches!(cle.kind, Kind::Namespace | Kind::Envol) {
            continue;
        }
        let quoi = format!("`{}` de `{}`", cle.name, cle.namespace);
        if etat.get(cle).is_some() {
            out.push(conflit(
                format!("{} {quoi} existe déjà dans le cluster", article(cle.kind)),
                format!(
                    "renommez-en un, ou supprimez celui dont vous ne voulez plus : `ruche delete {} {} -n {}`",
                    cle.kind, cle.name, cle.namespace
                ),
            ));
            continue;
        }
        if let Object::Service(s) = o {
            let absent = |n: &&Name| {
                let c = cle_secret(&s.namespace, n);
                !apportes.contains_key(&c) && etat.get(&c).is_some()
            };
            if let Some(n) = s.secrets().find(absent) {
                out.push(conflit(
                    format!("le service {quoi} se sert du secret `{n}`, qui est celui du cluster"),
                    "déclarez ce secret ici sous un autre nom, ou retirez-le du service",
                ));
            }
        }
        for d in crate::routes::check(&essai, o) {
            out.push(conflit(
                format!("{} {quoi} : {}", article(cle.kind), d.message),
                d.help.unwrap_or_default(),
            ));
        }
        if let (Object::Porte(_), Some(port)) = (o, inv.ports.port(cle))
            && !ports(etat).fixer(cle, port)
        {
            out.push(conflit(
                format!("la porte {quoi} a le port {port}, déjà pris dans le cluster"),
                "supprimez l'une des deux portes et déclarez-la à nouveau : elle recevra un autre port",
            ));
        }
    }
    out
}

/// Le même objet, sur la machine qui l'apporte.
fn chez(o: &Object, de: &Machine) -> Object {
    let mut o = o.clone();
    if let Object::Service(s) = &mut o {
        s.node = Some(de.nom.clone());
    }
    o
}

fn article(k: Kind) -> &'static str {
    match k {
        Kind::Service => "le service",
        Kind::Secret => "le secret",
        Kind::Porte => "la porte",
        Kind::Envol => "l'envol",
        _ => "l'objet",
    }
}

fn ports(etat: &Store) -> PortRange {
    crate::routes::ports_communs(etat).unwrap_or_default()
}

/// Vrai si le cluster a un service, un secret, une porte ou un envol dans `ns`
/// ou plus bas.
fn sert(etat: &Store, ns: &NamespacePath) -> bool {
    let dedans = REPRIS.iter().filter(|k| **k != Kind::Namespace);
    dedans
        .into_iter()
        .any(|k| !etat.list(*k, Some(ns)).is_empty())
}

/// Namespaces dont les réglages ne sont pas les mêmes des deux côtés, alors
/// qu'ils y servent.
fn namespaces_differents(etat: &Store, objets: &[Object]) -> BTreeSet<NamespacePath> {
    let siens: BTreeMap<&NamespacePath, &NamespaceSpec> = objets
        .iter()
        .filter_map(|o| match o {
            Object::Namespace(n) => Some((&n.path, n)),
            _ => None,
        })
        .collect();
    let mut out = BTreeSet::new();
    for (path, n) in &siens {
        let la = etat.chain(path).into_iter().find(|x| x.path == **path);
        let pareil = match &la {
            Some(la) => la == *n,
            // Des services du cluster en dépendraient tout à coup.
            None => !sert(etat, path),
        };
        if !pareil {
            out.insert((*path).clone());
        }
    }
    for o in objets.iter().filter(|o| !matches!(o, Object::Namespace(_))) {
        let chaine = etat.chain(&o.key().namespace);
        let inconnus = chaine.into_iter().filter(|n| !siens.contains_key(&n.path));
        out.extend(inconnus.map(|n| n.path));
    }
    out
}

/// Un envol vaut pour tout un namespace : il doit être le même des deux côtés
/// si les deux y ont quelque chose.
fn sorties_differentes(etat: &Store, apportes: &BTreeMap<ObjectKey, &Object>) -> Vec<Conflit> {
    let ici = |ns: &NamespacePath| {
        let mut cles = apportes.keys().filter(|k| k.kind != Kind::Namespace);
        cles.any(|k| k.namespace.is_within(ns))
    };
    let siens = apportes.iter().filter(|(k, _)| k.kind == Kind::Envol);
    let siens = siens
        .filter(|(k, o)| sert(etat, &k.namespace) && etat.get(k).is_none_or(|v| v.value != ***o));
    let mut cles: BTreeSet<ObjectKey> = siens.map(|(k, _)| k.clone()).collect();
    let leurs = etat
        .list(Kind::Envol, None)
        .into_iter()
        .map(|v| v.value.key());
    cles.extend(leurs.filter(|k| ici(&k.namespace) && !apportes.contains_key(k)));
    cles.into_iter()
        .map(|k| {
            conflit(
                format!(
                    "`envol {}` de `{}` n'est pas le même ici et dans le cluster",
                    k.name, k.namespace
                ),
                "envoyez le même fichier aux deux machines, ou prenez un autre namespace",
            )
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use ruche_lien::{ClePublique, Role};
    use ruche_state::{Bus, Registre};

    fn objet(t: &str) -> Object {
        let t = format!("api = \"ruche/v1\"\n{t}");
        let o = ruche_config::load(std::path::Path::new("t.toml"), &t);
        o.unwrap().object
    }

    fn ns(nom: &str, fin: &str) -> Object {
        objet(&format!(
            "kind = \"namespace\"\nname = \"{nom}\"\nnamespace = \"plateforme\"\nregistres = [\"docker.io\"]\ndomaines = [\"example.org\"]\n{fin}[images]\nniveau = \"compat\"\n"
        ))
    }

    fn service(ns: &str, nom: &str, fin: &str) -> Object {
        objet(&format!(
            "kind = \"service\"\nname = \"{nom}\"\nnamespace = \"{ns}\"\nports = [80]\n[image]\nref = \"docker.io/x/y@sha256:{}\"\n[resources]\ncpu = \"1\"\nmemory = \"64Mi\"\n[probe]\ntcp = true\nport = 80\n{fin}",
            "0".repeat(64)
        ))
    }

    fn porte(ns: &str, nom: &str, hote: &str) -> Object {
        objet(&format!(
            "kind = \"porte\"\nname = \"{nom}\"\nnamespace = \"{ns}\"\n[ecoute]\ntype = \"https\"\nhote = \"{hote}\"\nchemin = \"/\"\n[vers]\nservice = \"{nom}\"\nport = 80\n"
        ))
    }

    fn secret(ns: &str, nom: &str) -> Object {
        objet(&format!(
            "kind = \"secret\"\nname = \"{nom}\"\nnamespace = \"{ns}\"\nvaleur = \"a\"\n"
        ))
    }

    fn envol(ns: &str, nom: &str, vers: &str) -> Object {
        objet(&format!(
            "kind = \"envol\"\nname = \"{nom}\"\nnamespace = \"{ns}\"\n[vers]\ndomaines = [\"{vers}\"]\nports = [443]\n"
        ))
    }

    /// État du cluster avec ces objets, et la machine qui arrive.
    fn cluster(objets: &[Object]) -> (Store, Machine) {
        let k = |b| ClePublique::depuis([b; 32]);
        let mut r = Registre::nouveau("dsm01".parse().unwrap(), k(1), vec![]);
        let pc = r.ajouter("pc".parse().unwrap(), k(2), Role::Confiance, vec![]);
        let mut s = Store::new(Bus::new(16));
        s.apply(r.ecriture());
        for o in objets {
            s.apply(Command::Put(Box::new(o.clone())));
        }
        (s, r.numero(pc).unwrap().clone())
    }

    fn vus(la: &[Object], ici: &[Object]) -> Vec<Conflit> {
        let (etat, pc) = cluster(la);
        let inv = Inventaire {
            objets: ici.to_vec(),
            ..Inventaire::default()
        };
        conflits(&etat, &pc, &inv)
    }

    fn un(la: &[Object], ici: &[Object], quoi: &str, remede: &str) {
        let c = vus(la, ici);
        assert_eq!(c.len(), 1, "{c:#?}");
        assert!(c[0].quoi.contains(quoi), "{c:#?}");
        assert!(c[0].remede.contains(remede), "{c:#?}");
    }

    #[test]
    fn same_service_twice() {
        let maison = ns("maison", "");
        let web = service("maison", "web", "");
        un(
            &[maison.clone(), web.clone()],
            &[maison, web],
            "le service `web` de `maison` existe déjà dans le cluster",
            "ruche delete service web -n maison",
        );
    }

    #[test]
    fn same_host_on_two_machines() {
        un(
            &[
                ns("maison", ""),
                service("maison", "web", ""),
                porte("maison", "web", "a.example.org"),
            ],
            &[
                ns("jardin", ""),
                service("jardin", "site", ""),
                porte("jardin", "site", "a.example.org"),
            ],
            "déjà servi par `web`, sur « dsm01 »",
            "prenez un autre nom",
        );
    }

    #[test]
    fn a_namespace_set_differently() {
        let web = service("maison", "web", "");
        un(
            &[ns("maison", ""), web],
            &[
                ns("maison", "ports_tcp = 3\n"),
                service("maison", "autre", ""),
            ],
            "`maison` n'est pas réglé de la même façon",
            "même fichier",
        );
    }

    /// Une sortie permise d'un côté vaudrait pour les services de l'autre.
    #[test]
    fn a_namespace_with_other_exits() {
        let maison = ns("maison", "");
        let (a, b) = (service("maison", "a", ""), service("maison", "b", ""));
        let sortie = envol("maison", "maj", "x.example");
        for (la, ici) in [
            (
                vec![maison.clone(), a.clone()],
                vec![maison.clone(), b.clone(), sortie.clone()],
            ),
            (
                vec![maison.clone(), a.clone(), sortie.clone()],
                vec![maison.clone(), b.clone()],
            ),
        ] {
            un(&la, &ici, "`envol maj` de `maison`", "aux deux machines");
        }
        assert_eq!(
            vus(&[maison.clone(), a, sortie.clone()], &[maison, b, sortie]),
            []
        );
    }

    #[test]
    fn a_door_the_cluster_rules_refuse() {
        let mut site = porte("jardin", "site", "b.example.org");
        let Object::Porte(p) = &mut site else {
            unreachable!()
        };
        let Listen::Https { http, .. } = &mut p.listen else {
            unreachable!()
        };
        // Permis chez elle par sa propre `policy`.
        *http = ruche_config::HttpMode::Clear;
        let c = vus(
            &[],
            &[ns("jardin", ""), service("jardin", "site", ""), site],
        );
        assert_eq!(c.len(), 1, "{c:#?}");
        assert!(
            c[0].quoi.starts_with("la porte `site` de `jardin` : "),
            "{c:#?}"
        );
    }

    /// Le port donné à chaque porte `tls` ne change pas.
    #[test]
    fn a_door_keeps_its_port_or_conflicts() {
        let porte = |ns: &str| {
            objet(&format!(
                "kind = \"porte\"\nname = \"bdd\"\nnamespace = \"{ns}\"\n[ecoute]\ntype = \"tls\"\nhote = \"{ns}.example.org\"\nsources = [\"10.0.0.0/8\"]\n[vers]\nservice = \"bdd\"\nport = 80\n"
            ))
        };
        let tout = |n: &str| [ns(n, "ports_tcp = 1\n"), service(n, "bdd", ""), porte(n)];
        let (mut etat, pc) = cluster(&tout("maison"));
        let mut ports = PortRange::default();
        ports.allocate(&porte("maison").key(), 1).unwrap();
        etat.essayer(Command::PutBlob {
            key: crate::routes::PORTS.into(),
            value: serde_json::to_vec(&ports).unwrap(),
        });
        let mut siens = PortRange::default();
        siens.allocate(&porte("jardin").key(), 1).unwrap();
        let mut inv = Inventaire {
            objets: tout("jardin").to_vec(),
            ports: siens,
            ..Inventaire::default()
        };
        let c = conflits(&etat, &pc, &inv);
        assert_eq!(c.len(), 1, "{c:#?}");
        assert!(c[0].quoi.contains("port 30010"), "{c:#?}");
        // Un port libre lui reste.
        inv.ports = PortRange::default();
        assert!(inv.ports.fixer(&porte("jardin").key(), 30020));
        assert_eq!(conflits(&etat, &pc, &inv), []);
    }

    /// Une machine louée obtiendrait sinon les secrets des autres.
    #[test]
    fn a_machine_only_uses_secrets_it_brings() {
        let env = "[env]\nMDP = { secret = \"mdp\" }\n";
        let maison = ns("maison", "");
        let voleur = service("maison", "voleur", env);
        un(
            &[maison.clone(), secret("maison", "mdp")],
            &[maison.clone(), voleur.clone()],
            "se sert du secret `mdp`, qui est celui du cluster",
            "retirez",
        );
        assert_eq!(vus(&[], &[maison, voleur, secret("maison", "mdp")]), []);
    }

    #[test]
    fn all_conflicts_are_listed_at_once() {
        let maison = ns("maison", "");
        let tous = [
            maison,
            secret("maison", "mdp"),
            service("maison", "web", ""),
            porte("maison", "web", "a.example.org"),
        ];
        let c = vus(&tous, &tous);
        let quoi: Vec<&str> = c.iter().map(|c| c.quoi.as_str()).collect();
        assert_eq!(quoi.len(), 3, "{quoi:#?}");
        assert!(quoi[0].contains("secret `mdp`"));
        assert!(quoi[1].contains("service `web`"));
        assert!(quoi[2].contains("porte `web`"));
    }

    #[test]
    fn same_namespace_different_services_is_fine() {
        let maison = ns("maison", "");
        assert_eq!(
            vus(
                &[
                    maison.clone(),
                    service("maison", "a", ""),
                    porte("maison", "a", "a.example.org")
                ],
                &[
                    maison,
                    service("maison", "b", ""),
                    porte("maison", "b", "b.example.org")
                ]
            ),
            []
        );
    }

    #[test]
    fn skipped_objects_are_listed() {
        let mut s = Store::new(Bus::new(16));
        for o in [
            ns("maison", ""),
            service("maison", "web", ""),
            objet(
                "kind = \"personne\"\nname = \"alice\"\nnamespace = \"plateforme\"\nuid = 1000\n",
            ),
            objet("kind = \"policy\"\nname = \"socle\"\nnamespace = \"plateforme\"\n"),
        ] {
            s.apply(Command::Put(Box::new(o)));
        }
        s.apply(Command::PutBlob {
            key: "mfa/alice".into(),
            value: vec![1],
        });
        let (repris, laisses) = trier(&s);
        assert_eq!(repris.len(), 2);
        assert_eq!(
            laisses,
            ["policy socle", "personne alice", "second facteur de alice"]
        );
    }
}
