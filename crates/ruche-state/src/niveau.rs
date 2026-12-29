//! Ce que l'état peut contenir, numéroté : dans un cluster, on n'écrit que ce
//! que la machine la plus ancienne sait lire.
//!
//! Changer ce que `Store::apply` fait d'une commande, ajouter une commande, ou
//! un champ à un objet (`ruche_config::niveau`) crée le niveau suivant.

use std::collections::BTreeMap;

use ruche_config::niveau::Nouveaute;
use serde::{Deserialize, Serialize};

use crate::registre::Registre;
use crate::store::{Command, Store};

/// Plus haut niveau que cette version sait lire.
pub const NIVEAU: u32 = 3;
/// Plus bas niveau que cette version sait lire.
pub const PLANCHER: u32 = 1;

/// Un registre sans ce choix expose toutes les machines : une version qui ne le
/// connaît pas ne doit pas le réécrire.
const ENTREES: Nouveaute = Nouveaute {
    champ: "node entree",
    niveau: 2,
};

/// Réécrit par une version qui ne le connaît pas, le registre l'oublierait.
const AUTO: Nouveaute = Nouveaute {
    champ: "node auto",
    niveau: 2,
};

const LOT: Nouveaute = Nouveaute {
    champ: "apply --ensemble",
    niveau: 2,
};

/// Blob du niveau en service.
pub(crate) const BLOB: &str = "cluster/niveau";
/// Ce que chaque machine a annoncé savoir lire.
const VERSIONS: &str = "cluster/versions/";

pub(crate) fn lire(blob: Option<&[u8]>) -> u32 {
    blob.and_then(|b| postcard::from_bytes(b).ok()).unwrap_or(1)
}

pub(crate) fn plus_haut(ancien: Option<&[u8]>, neuf: Vec<u8>) -> Vec<u8> {
    match lire(ancien) >= lire(Some(&neuf)) {
        true => ancien.map_or(neuf, <[u8]>::to_vec),
        false => neuf,
    }
}

/// Ce qu'une machine sait lire, retenu même quand elle est éteinte.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Annonce {
    /// Version de Ruche.
    pub version: String,
    /// Plus bas niveau lu.
    pub plancher: u32,
    /// Plus haut niveau lu.
    pub niveau: u32,
}

impl Annonce {
    /// Celle de ce programme.
    pub fn ici() -> Self {
        Annonce {
            version: env!("CARGO_PKG_VERSION").into(),
            plancher: PLANCHER,
            niveau: NIVEAU,
        }
    }

    /// Vrai si cette machine lit un état de ce niveau.
    pub fn lit(&self, niveau: u32) -> bool {
        (self.plancher..=self.niveau).contains(&niveau)
    }

    /// Écriture qui retient l'annonce de la machine `id`.
    pub fn ecriture(&self, id: u64) -> Command {
        Command::PutBlob {
            key: format!("{VERSIONS}{id}"),
            value: serde_json::to_vec(self).unwrap_or_default(),
        }
    }

    /// Dernière annonce de chaque machine du registre ; `None` : jamais reçue.
    pub fn toutes(s: &Store) -> BTreeMap<u64, Option<Annonce>> {
        let r = Registre::lire(s);
        let machines = r.iter().flat_map(|r| &r.machines);
        machines
            .map(|m| {
                let b = s.blob(&format!("{VERSIONS}{}", m.id));
                (m.id, b.and_then(|b| serde_json::from_slice(b).ok()))
            })
            .collect()
    }
}

/// Écrit un état que d'autres ne savent pas lire.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("`{champ}` demande un Ruche plus récent sur {}", machines.join(", "))]
pub struct TropTot {
    /// Ce qui est nouveau.
    pub champ: String,
    /// Machines à mettre à jour, avec leur version.
    pub machines: Vec<String>,
}

/// Commande à écrire avant `cmd` pour que l'état l'admette, s'il en faut une.
/// `moi` sait lire ce qu'elle écrit.
pub(crate) fn preparer(s: &Store, moi: u64, cmd: &Command) -> Result<Option<Command>, TropTot> {
    let blobs = match cmd {
        Command::Put(o) => return monter(s, moi, ruche_config::niveau::requis(o), true),
        Command::Lot { objets, .. } => {
            let objets = objets.iter().filter_map(ruche_config::niveau::requis);
            let haut = objets.max_by_key(|n| n.niveau);
            let n = haut.filter(|n| n.niveau > LOT.niveau).unwrap_or(LOT);
            return monter(s, moi, Some(n), true);
        }
        Command::PutBlob { key, value } => vec![(key, value)],
        Command::PutBlobs(b) => b.iter().map(|(k, v)| (k, v)).collect(),
        _ => return Ok(None),
    };
    let registre = blobs.into_iter().find_map(|(k, v)| Registre::du_blob(k, v));
    let entrees = registre.and_then(|r| match r.entrees {
        Some(_) => Some(ENTREES),
        None => (!r.sans_auto.is_empty()).then_some(AUTO),
    });
    // Le premier registre nomme des machines jamais vues. Trop vieilles, elles
    // ne recevront pas de copie de ce niveau.
    monter(s, moi, entrees, false)
}

/// `inconnues` : une machine jamais vue compte comme trop vieille.
fn monter(
    s: &Store,
    moi: u64,
    n: Option<Nouveaute>,
    inconnues: bool,
) -> Result<Option<Command>, TropTot> {
    let Some(n) = n.filter(|n| n.niveau > s.niveau()) else {
        return Ok(None);
    };
    let r = Registre::lire(s);
    let retard: Vec<String> = Annonce::toutes(s)
        .into_iter()
        .filter(|(id, a)| *id != moi && !a.as_ref().map_or(!inconnues, |a| a.lit(n.niveau)))
        .filter_map(|(id, a)| {
            let nom = &r.as_ref()?.numero(id)?.nom;
            let version = a.map_or("version inconnue".into(), |a| a.version);
            Some(format!("{nom} ({version})"))
        })
        .collect();
    if !retard.is_empty() {
        return Err(TropTot {
            champ: n.champ.into(),
            machines: retard,
        });
    }
    let value = postcard::to_stdvec(&n.niveau).unwrap_or_default();
    Ok(Some(Command::PutBlob {
        key: BLOB.into(),
        value,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Bus;
    use ruche_lien::{ClePublique, Role};

    /// Écrit le journal de référence du niveau en cours : une commande de
    /// chaque sorte. À lancer une fois, quand un niveau est créé.
    #[test]
    #[ignore = "écrit tests/niveaux/<n>.journal"]
    fn write_the_reference_journal() {
        use std::fmt::Write;
        let objet = |t: &str| {
            let t = format!("api = \"ruche/v1\"\nname = \"web\"\n{t}");
            let o = ruche_config::load(std::path::Path::new("t.toml"), &t).unwrap();
            Command::Put(Box::new(o.object))
        };
        let (ns, web) = ("a/x".parse().unwrap(), "web".parse().unwrap());
        let d = tempfile::tempdir().unwrap();
        let moi = ruche_lien::Identite::ouvrir(d.path()).unwrap();
        let mut r = Registre::nouveau("a".parse().unwrap(), moi.cle(), vec!["a.test:443".into()]);
        r.ajouter(
            "b".parse().unwrap(),
            ClePublique::depuis([2; 32]),
            Role::Temoin,
            vec![],
        );
        let envol = "kind = \"envol\"\nnamespace = \"a/x\"\n[vers]\ndomaines = [\"b.example\"]\nports = [443]\n";
        let nues = [
            objet("kind = \"namespace\"\nnamespace = \"plateforme\"\n"),
            objet(
                "kind = \"porte\"\nnamespace = \"a/x\"\n[ecoute]\ntype = \"https\"\nhote = \"un.test\"\n[vers]\nservice = \"web\"\nport = 80\n",
            ),
            Command::stop(&ns, &web, "alice"),
            Command::BumpFence {
                volume: crate::VolumeKey {
                    namespace: ns.clone(),
                    service: web.clone(),
                    volume: web.clone(),
                },
            },
            Command::AuditHead {
                seq: 4,
                hash: [7; 32],
            },
            objet(envol),
            Command::PutBlob {
                key: BLOB.into(),
                value: postcard::to_stdvec(&NIVEAU).unwrap(),
            },
            objet(
                "kind = \"disque\"\nnamespace = \"plateforme\"\ntype = \"s3\"\nadresse = \"https://s3.example\"\nregion = \"r\"\nseau = \"copies\"\nprefixe = \"p\"\nsecret = \"web\"\nreseau_local = true\nusage = \"sauvegarde\"\n",
            ),
            objet(
                "kind = \"disque\"\nnamespace = \"plateforme\"\ntype = \"nfs\"\nserveur = \"nas.example\"\nexport = \"/copies\"\nusage = \"sauvegarde\"\n",
            ),
            objet(
                "kind = \"disque\"\nnamespace = \"plateforme\"\ntype = \"vm\"\nmachine = \"a\"\ndossier = \"/mnt/d\"\nusage = \"sauvegarde\"\ndefaut = true\ntoutes_les = \"6h\"\ndebit_max = \"5Mi\"\npart_max = 20\n",
            ),
            objet(&format!(
                "kind = \"service\"\nnamespace = \"a/x\"\ntype = \"stateful\"\nenv_de = [\"web\"]\nconfigs = {{ web = \"/etc/a\" }}\n[image]\nref = \"a.example/b@sha256:{}\"\n[resources]\ncpu = \"1\"\nmemory = \"64Mi\"\n[probe]\ntcp = true\nport = 80\n[volumes.data]\npath = \"/data\"\n[volumes.cache]\npath = \"/cache\"\nephemere = true\n[sauvegarde]\nvers = [\"web\"]\ndossiers = [\"data\"]\ndemarrer_apres = \"data/a\"\nheure = \"03:00\"\nfuseau = \"UTC\"\n",
                "0".repeat(64)
            )),
            objet("kind = \"personne\"\nnamespace = \"plateforme\"\nnode = \"b\"\nuid = 1001\n"),
            objet(&format!(
                "kind = \"personne\"\nnamespace = \"plateforme\"\ncles = [\"{}\"]\n",
                ruche_core::CleAdmin::depuis([1; 32])
            )),
            objet(
                "kind = \"config\"\nnamespace = \"a/x\"\n[fichiers]\n\"a.conf\" = \"x\"\n[valeurs]\nA = \"1\"\n",
            ),
            objet(&format!(
                "kind = \"tache\"\nnamespace = \"a/y\"\n[horaire]\nheure = \"03:00\"\nfuseau = \"UTC\"\n[image]\nref = \"a.example/b@sha256:{}\"\n[resources]\ncpu = \"1\"\nmemory = \"64Mi\"\n",
                "0".repeat(64)
            )),
            objet(
                "kind = \"depot\"\nnamespace = \"plateforme\"\nurl = \"https://h.test/a.git\"\nnamespaces = [\"a/x\"]\n",
            ),
            objet(
                "kind = \"namespace\"\nnamespace = \"plateforme\"\n[quota]\nmemory = \"1Gi\"\nprojets = 2\n",
            ),
            // En dernier : ensuite, un ordre sans signature est écarté.
            r.fondation(),
        ];
        let porte = ruche_config::ObjectKey {
            kind: ruche_config::Kind::Porte,
            namespace: ns.clone(),
            name: web.clone(),
        };
        let Command::Put(o) = objet(envol) else {
            unreachable!()
        };
        let depot = ruche_config::ObjectKey {
            kind: ruche_config::Kind::Depot,
            namespace: "plateforme".parse().unwrap(),
            name: web.clone(),
        };
        // Le premier est périmé : il ne change rien.
        let lot = |attendu| Command::Lot {
            attendu,
            objets: vec![*o.clone()],
            retires: vec![porte.clone()],
            blobs: vec![crate::ensemble::donner(&o.key(), &web)],
        };
        let signees = [
            Command::start(&ns, &web),
            Command::Delete(o.key()),
            Command::Delete(o.key()),
            annonce(1).ecriture(2),
            lot(11),
            lot(12),
            Command::PutBlob {
                key: "depot/web/suivi".into(),
                value: b"{}".to_vec(),
            },
            Command::Delete(depot),
            Command::Controle { numero: 1 },
        ];
        let mut s = Store::new(Bus::new(16));
        let mut texte = String::new();
        let mut noter = |s: &mut Store, c: Command| {
            for b in postcard::to_stdvec(&c).unwrap() {
                write!(texte, "{b:02x}").unwrap();
            }
            texte.push('\n');
            s.apply(c)
        };
        for c in nues {
            noter(&mut s, c);
        }
        for (i, c) in signees.iter().enumerate() {
            let c = crate::signe::signer(&s, &moi, 1, i as u64 + 1, c).unwrap();
            let r = noter(&mut s, c);
            assert!(!matches!(r, crate::Applied::Refusee(_)), "{r:?}");
        }
        // Un ordre sans signature est écarté.
        noter(&mut s, Command::stop(&ns, &web, "bob"));
        for b in s.empreinte() {
            write!(texte, "{b:02x}").unwrap();
        }
        let f = format!(
            "{}/tests/niveaux/{NIVEAU}.journal",
            env!("CARGO_MANIFEST_DIR")
        );
        std::fs::write(f, texte + "\n").unwrap();
    }

    fn annonce(niveau: u32) -> Annonce {
        Annonce {
            version: format!("0.{niveau}.0"),
            plancher: 1,
            niveau,
        }
    }

    /// Un disque entier est refusé, pas seulement un champ de plus.
    #[test]
    fn a_whole_new_object_waits_for_every_machine() {
        let toml = "api = \"ruche/v1\"\nkind = \"disque\"\nname = \"coffre\"\nnamespace = \"plateforme\"\ntype = \"vm\"\nmachine = \"dsm01\"\ndossier = \"/mnt/d\"\nusage = \"sauvegarde\"\n";
        let o = ruche_config::load(std::path::Path::new("t.toml"), toml).unwrap();
        let put = Command::Put(Box::new(o.object));
        let mut s = Store::new(Bus::new(16));
        let k = |b| ClePublique::depuis([b; 32]);
        let mut r = Registre::nouveau("dsm01".parse().unwrap(), k(1), vec![]);
        r.ajouter("pc".parse().unwrap(), k(2), Role::Confiance, vec![]);
        s.apply(r.ecriture());
        s.apply(annonce(1).ecriture(2));
        let e = preparer(&s, 1, &put).unwrap_err();
        assert_eq!(
            e.to_string(),
            "`disque` demande un Ruche plus récent sur pc (0.1.0)"
        );
        s.apply(annonce(2).ecriture(2));
        s.apply(preparer(&s, 1, &put).unwrap().unwrap());
        assert_eq!(s.niveau(), 2);
        assert_eq!(preparer(&s, 1, &put), Ok(None));
        // Un champ de plus dans un objet déjà connu : le niveau d'après.
        for neuf in [
            "toutes_les = \"6h\"\n",
            "debit_max = \"5Mi\"\n",
            "part_max = 20\n",
        ] {
            let o = ruche_config::load(std::path::Path::new("t.toml"), &format!("{toml}{neuf}"));
            let put = Command::Put(Box::new(o.unwrap().object));
            let e = preparer(&s, 1, &put).unwrap_err();
            assert_eq!(e.machines, ["pc (0.2.0)"], "{neuf}");
        }
        // Une sorte de disque de plus.
        let vm = "type = \"vm\"\nmachine = \"dsm01\"\ndossier = \"/mnt/d\"\n";
        for sorte in [
            "type = \"s3\"\nadresse = \"https://h\"\nregion = \"r\"\nseau = \"s\"\nsecret = \"cle\"\n",
            "type = \"nfs\"\nserveur = \"nas\"\nexport = \"/a\"\n",
        ] {
            let ecrit = toml.replace(vm, sorte);
            let o = ruche_config::load(std::path::Path::new("t.toml"), &ecrit);
            let put = Command::Put(Box::new(o.unwrap().object));
            let e = preparer(&s, 1, &put).unwrap_err();
            assert_eq!(e.machines, ["pc (0.2.0)"], "{sorte}");
        }
    }

    /// Une nouveauté attend que toutes les machines sachent la lire, éteintes
    /// comprises, puis monte le niveau une fois.
    #[test]
    fn level_rises_at_first_use_when_everyone_can_read() {
        let mut s = Store::new(Bus::new(16));
        let neuf = Nouveaute {
            champ: "redemarrage",
            niveau: 2,
        };
        // Seule : rien ne s'y oppose.
        assert!(monter(&s, 1, Some(neuf), true).unwrap().is_some());
        let k = |b| ClePublique::depuis([b; 32]);
        let mut r = Registre::nouveau("dsm01".parse().unwrap(), k(1), vec![]);
        r.ajouter("pc".parse().unwrap(), k(2), Role::Confiance, vec![]);
        r.ajouter("ionos".parse().unwrap(), k(3), Role::Temoin, vec![]);
        s.apply(r.ecriture());
        s.apply(annonce(1).ecriture(2));
        let e = monter(&s, 1, Some(neuf), true).unwrap_err();
        assert_eq!(
            e.to_string(),
            "`redemarrage` demande un Ruche plus récent sur pc (0.1.0), ionos (version inconnue)"
        );
        s.apply(annonce(3).ecriture(2));
        s.apply(annonce(2).ecriture(3));
        s.apply(monter(&s, 1, Some(neuf), true).unwrap().unwrap());
        assert_eq!(s.niveau(), 2);
        assert_eq!(monter(&s, 1, Some(neuf), true), Ok(None), "déjà en service");
        assert!(!annonce(1).lit(s.niveau()));
        // Il ne redescend pas.
        let bas = Command::PutBlob {
            key: BLOB.into(),
            value: postcard::to_stdvec(&1u32).unwrap(),
        };
        s.apply(bas);
        assert_eq!(s.niveau(), 2);
    }

    /// Même sans objet neuf, une version plus ancienne ne lirait pas un lot.
    #[test]
    fn a_batch_needs_everyone_to_know() {
        let mut s = Store::new(Bus::new(16));
        let k = |b| ClePublique::depuis([b; 32]);
        let mut r = Registre::nouveau("dsm01".parse().unwrap(), k(1), vec![]);
        let pc = r.ajouter("pc".parse().unwrap(), k(2), Role::Confiance, vec![]);
        s.apply(r.ecriture());
        s.apply(annonce(1).ecriture(pc));
        let lot = Command::Lot {
            attendu: 0,
            objets: vec![],
            retires: vec![],
            blobs: vec![],
        };
        let e = preparer(&s, 1, &lot).unwrap_err();
        assert_eq!(
            e.to_string(),
            "`apply --ensemble` demande un Ruche plus récent sur pc (0.1.0)"
        );
        s.apply(annonce(2).ecriture(pc));
        assert!(preparer(&s, 1, &lot).unwrap().is_some());
    }

    /// Une machine plus ancienne réécrirait le registre sans les entrées
    /// choisies : une machine cachée redeviendrait exposée.
    #[test]
    fn a_hidden_machine_needs_everyone_to_know() {
        let mut s = Store::new(Bus::new(16));
        let k = |b| ClePublique::depuis([b; 32]);
        let mut r = Registre::nouveau("dsm01".parse().unwrap(), k(1), vec![]);
        let pc = r.ajouter("pc".parse().unwrap(), k(2), Role::Confiance, vec![]);
        s.apply(r.ecriture());
        s.apply(annonce(1).ecriture(pc));
        assert_eq!(preparer(&s, 1, &r.ecriture()), Ok(None));
        r.exposer(pc, None);
        let Command::PutBlob { key, value } = r.ecriture() else {
            unreachable!()
        };
        let avec_un_arret = Command::PutBlobs(vec![(key, value)]);
        for ordre in [r.ecriture(), avec_un_arret, r.fondation()] {
            let e = preparer(&s, 1, &ordre).unwrap_err();
            assert_eq!(e.machines, ["pc (0.1.0)"]);
        }
        s.apply(annonce(2).ecriture(pc));
        assert!(preparer(&s, 1, &r.ecriture()).unwrap().is_some());
    }
}
