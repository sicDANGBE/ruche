//! Un disque dans un stockage S3, de bout en bout : un faux serveur sévère, et le vrai
//! `restic` pour relire ce qui y est arrivé. Le vrai processus enfermé : `coffre_vm.rs`.

#[path = "../../../../ruche-coffre/tests/faux_s3/mod.rs"]
pub(super) mod faux_s3;

use faux_s3::{CLE, SECRET};
use ruche_config::{Object, SecretSource};
use ruche_state::StateNode;

use super::super::essai::Resultat;
use super::super::mesure::sonder_distant;
use super::super::s3::CleS3;
use super::super::serveur::choix::lire;
use super::super::serveur::lointain::{comprendre, rendre, trouver};
use super::super::serveur::{Contenu, Endroit};
use super::essai::reporte;
use super::horaire::NUIT;
use super::restaurer::{accepter, base_vers, suite};
use super::serveur::Neuf;
use super::*;
use crate::keyring::Keyring;

pub(super) const PREFIXE: &str = "ruche/copies";

/// La machine de test, et son seul disque `loin`, dans un faux stockage.
pub(super) struct Loin {
    pub(super) e: Essais,
    pub(super) faux: faux_s3::Faux,
}

fn disque(adresse: &str, plus: &str) -> String {
    format!(
        "api = \"ruche/v1\"\nkind = \"disque\"\nname = \"loin\"\nnamespace = \"plateforme\"\ntype = \"s3\"\nadresse = \"{adresse}\"\nregion = \"eu-west-3\"\nseau = \"seau\"\nprefixe = \"{PREFIXE}\"\nsecret = \"cle-s3\"\nusage = \"sauvegarde\"\n{plus}",
    )
}

/// Écrit la clé d'accès dans l'état de ce Ruche.
async fn secret_de(state: &StateNode, ring: &Keyring, valeur: &str) {
    ring.ensure_ns_key(&"plateforme".parse().unwrap())
        .await
        .unwrap();
    let toml = "api = \"ruche/v1\"\nkind = \"secret\"\nname = \"cle-s3\"\nnamespace = \"plateforme\"\nvaleur = \"x\"\n";
    let mut o = ruche_config::load(Path::new("x.toml"), toml)
        .unwrap()
        .object;
    let cle = o.key();
    let Object::Secret(s) = &mut o else { panic!() };
    s.source = ring.seal(&cle, valeur.as_bytes()).unwrap();
    assert!(matches!(s.source, SecretSource::Sealed { .. }));
    state.write(Command::Put(Box::new(o))).await.unwrap();
}

impl Loin {
    pub(super) async fn new() -> Loin {
        let l = Loin {
            e: Essais::new().await,
            faux: faux_s3::Faux::avec(false),
        };
        l.secret(&format!("{CLE}:{SECRET}")).await;
        let d = disque(&l.faux.seau().adresse, "reseau_local = true\n");
        l.e.poser(&d).await;
        l
    }

    async fn secret(&self, valeur: &str) {
        secret_de(&self.e.env.state, &self.e.env.ring, valeur).await;
    }

    async fn garni(&self, nom: &str, texte: &str) {
        let vers = "[sauvegarde]\nvers = [\"loin\"]\n";
        self.e.service(nom, "exemple.org/site", vers).await;
        let v = self.e.hote.volumes.join(format!("m_{nom}/v"));
        std::fs::create_dir_all(&v).unwrap();
        std::fs::write(v.join("page"), texte).unwrap();
        self.e.copier(nom).await.unwrap();
    }

    /// Relit le dépôt avec restic, et rend ses instantanés.
    pub(super) async fn relire(&self) -> Vec<Value> {
        let d = tempfile::tempdir().unwrap();
        self.faux
            .verser_de(&format!("{PREFIXE}/machine-1-1"), d.path());
        let mot = self.e.mot().await;
        self.e.restic(d.path(), &mot, &["check", "--read-data"]);
        let j = self.e.restic(d.path(), &mot, &["snapshots", "--json"]);
        serde_json::from_slice(&j).unwrap()
    }

    fn generation(&self) -> String {
        let etat = self.faux.etat();
        let v = etat
            .actuel(&format!("{PREFIXE}/machine-1-1/{GENERATION}"))
            .unwrap();
        String::from_utf8(v.octets.clone().unwrap().to_vec()).unwrap()
    }

    fn mesureur(&self) -> Mesureur {
        let coffre = Arc::downgrade(&self.e.coffre);
        let sonde: Sonde = Box::new(move |c, tuer| {
            let coffre = coffre.clone();
            match c.distant.clone() {
                Some(nom) => Box::pin(sonder_distant(coffre, nom, tuer)),
                None => Box::pin(async move { mesurer(&c.dossier, None) }),
            }
        });
        let donnees = self.e.env.dir.path().into();
        Mesureur::new(self.e.env.state.clone(), donnees, sonde)
    }

    async fn mesure(&self) -> Value {
        let m = self.mesureur();
        let mut v = m.mesurer(&"loin".parse().unwrap()).await.unwrap();
        v["disques"][0].take()
    }

    /// La commande, avec la clé tapée.
    async fn contenu(&self) -> Contenu {
        let adresse = self.faux.seau().adresse;
        let ou = comprendre(
            &format!("{adresse}/seau/{PREFIXE}"),
            Some("eu-west-3"),
            true,
        );
        let cle = CleS3::comprendre(format!("{CLE}:{SECRET}\n").as_bytes()).unwrap();
        let depots = trouver(&Lanceur::Fil, &ou.unwrap().unwrap(), Some(&cle)).await;
        let parts = crate::keyring::parse(&self.e.env.shares[..2]).unwrap();
        lire(&Lanceur::Fil, &depots.unwrap(), &parts, None)
            .await
            .unwrap()
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn service_is_copied_and_restored() {
    let l = Loin::new().await;
    l.garni("site", "bonjour").await;
    assert_eq!(l.relire().await.len(), 1);
    // Une copie sans changement : chaque requête est facturée. La première relit encore
    // un paquet, gardé ici ensuite.
    l.e.copier("site").await.unwrap();
    l.faux.recues();
    l.e.copier("site").await.unwrap();
    let vues = l.faux.recues();
    let vues: Vec<_> = vues.iter().map(ToString::to_string).collect();
    assert!(vues.len() <= 20, "{} requêtes : {vues:#?}", vues.len());
    assert_eq!(l.relire().await.len(), 3);
    // Ce que les copies relisent est gardé ici, chiffré ; pas la clé d'accès.
    let cache = l.e.env.dir.path().join("cache-copies/loin/machine-1-1");
    assert!(!vide(&cache.join("index")));
    assert!(!l.e.env.on_disk(SECRET.as_bytes()));

    let v = l.e.hote.volumes.join("m_site/v/page");
    std::fs::write(&v, "perdu").unwrap();
    let r = ruche_api::Restauration {
        service: cle_de("site"),
        copie: None,
        depuis: Some("loin".parse().unwrap()),
        annuler: false,
        renoncer: false,
        avant: None,
    };
    let mut s = l.e.coffre.clone().restaurer(r);
    let (dit, fin) = suite(&mut s).await;
    assert_eq!(fin, None, "{dit}");
    let (dit, fin) = accepter(&mut s).await;
    assert_eq!(fin, 0, "{dit}");
    assert_eq!(std::fs::read_to_string(v).unwrap(), "bonjour");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn private_address_needs_an_explicit_yes() {
    let l = Loin::new().await;
    let adresse = l.faux.seau().adresse.replace("http://", "https://");
    l.e.poser(&disque(&adresse, "")).await;
    l.e.service(
        "site",
        "exemple.org/site",
        "[sauvegarde]\nvers = [\"loin\"]\n",
    )
    .await;
    let e = l.e.copier("site").await.unwrap_err();
    assert_eq!(e.code, "R1720", "{e}");
    assert!(e.texte.contains("interdites"), "{e}");
    assert_eq!(l.faux.etat().connexions, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bad_key_is_named_and_never_repeated() {
    let l = Loin::new().await;
    let vers = "[sauvegarde]\nvers = [\"loin\"]\n";
    l.e.service("site", "exemple.org/site", vers).await;
    l.secret("tres-secret").await;
    let e = l.e.copier("site").await.unwrap_err();
    assert_eq!(e.code, "R1743", "{e}");
    assert!(e.texte.contains("`cle-s3`") && !e.complet().contains("tres"));
    l.secret("AUTRE:tres-secret").await;
    let e = l.e.copier("site").await.unwrap_err();
    assert_eq!(e.code, "R1720", "{e}");
    assert!(!e.complet().contains("tres"), "{}", e.complet());
    // Le faux serveur note la mauvaise signature : c'est ce qui est voulu.
    l.faux.etat().fautes.clear();
}

/// `ruche disque` : la latence, et ce que le seau ne garantit pas.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bucket_without_versioning_is_flagged() {
    let l = Loin::new().await;
    assert_eq!(l.mesure().await["etat"], "attente");
    l.garni("site", "bonjour").await;
    l.faux.recues();
    let v = l.mesure().await;
    let n = l.faux.recues().len();
    assert!(n <= 16, "{n} requêtes par heure");
    assert_eq!(
        (&v["type"], &v["signe"]),
        (&json!("s3"), &json!("✓")),
        "{v}"
    );
    assert_eq!((&v["machine"], &v["libre"]), (&json!(""), &Value::Null));
    assert_eq!(v["remarques"], json!([]));
    assert!(v["ecriture_ms"].is_number() && v["lecture_ms"].is_number());
    // Rien ne reste de la mesure.
    let reste = |e: &faux_s3::Etat| {
        e.objets
            .keys()
            .any(|k| k.ends_with("ruche.mesure") && e.actuel(k).is_some())
    };
    assert!(!reste(&l.faux.etat()));

    l.faux.etat().efface_versions = true;
    let v = l.mesure().await;
    assert_eq!(v["signe"], "⚠");
    assert!(
        v["remarques"][0]
            .as_str()
            .unwrap()
            .contains("DeleteObjectVersion"),
        "{v}"
    );
    l.faux.etat().versions = None;
    let v = l.mesure().await;
    assert!(
        v["remarques"][0]
            .as_str()
            .unwrap()
            .contains("versionnage absent"),
        "{v}"
    );
}

/// Un contrôle de droits qui échoue n'est pas un bon résultat : c'est dit, avec la raison.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_rights_check_is_said() {
    let l = Loin::new().await;
    l.garni("site", "bonjour").await;
    l.faux
        .panne("DELETE", "tmp/droits-", faux_s3::Panne::Statut(501), 100);
    let v = l.mesure().await;
    let r = v["remarques"].to_string();
    assert!(r.contains("pas vérifié") && r.contains("501"), "{v}");
    assert!(v["ecriture_ms"].is_number(), "{v}");
}

/// Deux Ruche, le même seau et le même préfixe : le second n'écrit rien, même avec une clé
/// de copie renouvelée, et le conseil donné marche.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn second_ruche_is_told_to_take_its_own_prefix() {
    let l = Loin::new().await;
    l.garni("site", "bonjour").await;
    let e = Essais::new().await;
    let adresse = l.faux.seau().adresse;
    secret_de(&e.env.state, &e.env.ring, &format!("{CLE}:{SECRET}")).await;
    e.poser(&disque(&adresse, "reseau_local = true\n")).await;
    let vers = "[sauvegarde]\nvers = [\"loin\"]\n";
    e.service("site", "exemple.org/site", vers).await;
    let objets = || l.faux.etat().objets.len();
    let avant = objets();
    let r = e.copier("site").await.unwrap_err();
    assert!(r.code == "R1744" && r.aide().contains("`prefixe`"), "{r}");
    e.coffre.renouveler().await.unwrap();
    let r = e.copier("site").await.unwrap_err();
    assert_eq!(r.code, "R1744", "{r}");
    assert_eq!(objets(), avant);
    l.e.copier("site").await.unwrap();

    let sien = disque(&adresse, "reseau_local = true\n").replace(PREFIXE, "second");
    e.poser(&sien).await;
    let v = e.hote.volumes.join("m_site/v");
    std::fs::create_dir_all(&v).unwrap();
    std::fs::write(v.join("page"), "autre").unwrap();
    e.copier("site").await.unwrap();
}

/// Après un piratage, la clé du stockage a changé : celle que donne la commande remplace
/// celle de l'état remonté, même au second passage.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_key_given_wins_over_the_restored_one() {
    let l = Loin::new().await;
    ruche_lien::Identite::ouvrir(l.e.env.dir.path()).unwrap();
    l.garni("site", "bonjour").await;
    l.e.etat_copie().await;
    let neuf = Neuf::new().await;
    let c = l.contenu().await;
    neuf.poser(&l.e, &c, false).await.unwrap();
    let m = neuf.demarrer().await;
    m.ring.unlock(&l.e.env.shares[1..]).unwrap();
    secret_de(&m.state, &m.ring, "ANCIENNE:revoquee").await;
    let (v, code) = m.suite(Value::Null).await;
    assert_ne!(code, 0, "{v}");
    assert_eq!(m.lu("site"), None);
    l.faux.etat().fautes.clear();

    let cle = json!({ "cle_s3": { "id": CLE, "secret": SECRET } });
    let (v, code) = m.suite(cle).await;
    assert_eq!((code, &v["rendus"]), (0, &json!(1)), "{v}");
    assert_eq!(m.lu("site").as_deref(), Some("bonjour"));
    assert_eq!(l.generation(), "1\n");
    // Les copies suivantes s'en servent aussi.
    let faits = m.coffre.copier(&cle_de("site")).await.unwrap();
    faits.into_iter().next().unwrap().resultat.unwrap();
}

/// La place du cache est rendue quand elle manque, et quand le disque n'est plus déclaré.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cache_leaves_with_its_disk() {
    let l = Loin::new().await;
    l.garni("site", "bonjour").await;
    let cache = l.e.env.dir.path().join("cache-copies");
    l.e.coffre.balayer_caches();
    assert!(!vide(&cache.join("loin/machine-1-1/index")));
    let k = ObjectKey {
        kind: Kind::Disque,
        namespace: "plateforme".parse().unwrap(),
        name: "loin".parse().unwrap(),
    };
    l.e.env.state.write(Command::Delete(k)).await.unwrap();
    l.e.coffre.balayer_caches();
    assert!(vide(&cache));
}

/// Un serveur neuf, sans aucun disque déclaré : l'adresse et la clé suffisent. L'ancien
/// n'écrit plus dans le stockage ensuite.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn new_server_gets_everything_back() {
    let l = Loin::new().await;
    ruche_lien::Identite::ouvrir(l.e.env.dir.path()).unwrap();
    // Le disque local ne sert pas ici.
    let k = ObjectKey {
        kind: Kind::Disque,
        namespace: "plateforme".parse().unwrap(),
        name: "coffre".parse().unwrap(),
    };
    l.e.env.state.write(Command::Delete(k)).await.unwrap();
    l.garni("site", "bonjour").await;
    l.e.etat_copie().await;
    assert_eq!(l.generation(), "0\n");

    let neuf = Neuf::new().await;
    let c = l.contenu().await;
    assert!(matches!(&c.source.dossier, Endroit::S3(_)));
    assert_eq!(c.copies.len(), 1);
    assert_eq!(
        neuf.poser(&l.e, &c, false).await.unwrap(),
        Vec::<String>::new()
    );
    // C'est le démon qui le marque : il a la clé.
    assert_eq!(l.generation(), "0\n");
    let m = neuf.demarrer().await;
    m.ring.unlock(&l.e.env.shares[1..]).unwrap();
    let (v, code) = m.suite(Value::Null).await;
    assert_eq!((code, &v["rendus"]), (0, &json!(1)), "{v}");
    assert_eq!(m.lu("site").as_deref(), Some("bonjour"));
    assert_eq!(l.generation(), "1\n");
    let e = l.e.copier("site").await.unwrap_err();
    assert_eq!(e.code, "R1713", "{e}");

    // Abandonnée, l'ancien retrouve ses copies.
    let ou = &c.source.dossier;
    let cle = CleS3::comprendre(format!("{CLE}:{SECRET}").as_bytes()).unwrap();
    rendre(&Lanceur::Fil, ou, Some(&cle), 1, 1).await.unwrap();
    l.e.copier("site").await.unwrap();
}

/// Un vrai serveur en `http://`, à la main : `S3_ADRESSE`, `S3_CLE`, `S3_SECRET`, et un
/// seau nommé `seau`. Un service entier, copié puis restauré.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "demande un vrai serveur S3"]
async fn real_server() {
    let lire = |n: &str| std::env::var(n).expect(n);
    let l = Loin::new().await;
    l.secret(&format!("{}:{}", lire("S3_CLE"), lire("S3_SECRET")))
        .await;
    let d = disque(&lire("S3_ADRESSE"), "reseau_local = true\n");
    l.e.poser(&d).await;
    l.garni("site", "bonjour").await;
    l.e.copier("site").await.unwrap();
    let page = l.e.hote.volumes.join("m_site/v/page");
    std::fs::write(&page, "bonsoir").unwrap();
    l.e.copier("site").await.unwrap();
    std::fs::write(&page, "perdu").unwrap();
    let r = ruche_api::Restauration {
        service: cle_de("site"),
        copie: None,
        depuis: Some("loin".parse().unwrap()),
        annuler: false,
        renoncer: false,
        avant: None,
    };
    let mut s = l.e.coffre.clone().restaurer(r);
    let (dit, fin) = suite(&mut s).await;
    assert_eq!(fin, None, "{dit}");
    let (dit, fin) = accepter(&mut s).await;
    assert_eq!(fin, 0, "{dit}");
    assert_eq!(std::fs::read_to_string(page).unwrap(), "bonsoir");
    assert_eq!(l.faux.etat().connexions, 0, "rien n'est allé au faux");
}

/// Une clé refusée ou illisible : l'essai attend, sans accuser la copie ni recommencer.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn refused_key_postpones_the_trial() {
    for (secret, dit) in [("AUTRE:faux", "loin"), ("illisible", "`cle-s3`")] {
        let l = Loin::new().await;
        base_vers(&l.e, "cat > base", "loin").await;
        l.secret(secret).await;
        let v = l.e.une_fois("m/base", l.e.audit.clone()).await;
        assert!(v["reporte"].as_str().unwrap().contains(dit), "{v}");
        assert!(l.e.mauvais().is_empty() && l.e.lances() == 0);
        l.faux.etat().fautes.clear();
    }
}

/// De même quand un autre disque a la copie : il sert à la place.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn trial_moves_on_when_the_key_is_unreadable() {
    let l = Loin::new().await;
    base_vers(&l.e, "cat > base", "loin\", \"coffre").await;
    l.secret("illisible").await;
    for n in 0..2 {
        let r = l.e.mise(NUIT + n).await;
        assert_eq!(
            (&r.resultat, &*r.disque),
            (&Resultat::Identique, "coffre"),
            "{r:?}"
        );
    }
    std::fs::rename(l.e.depot(), l.e.disque.path().join("parti")).unwrap();
    reporte(&l.e.mise(NUIT + 2).await);
    assert!(l.e.mauvais().is_empty());
}

/// Le stockage refuse tout à partir du milieu d'un essai : la copie n'y est pour rien. S'il ne
/// refuse que les paquets, si.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn storage_lost_midway_is_not_a_bad_copy() {
    use faux_s3::Panne;
    let l = Loin::new().await;
    l.garni("site", &"bonjour".repeat(20_000)).await;
    let site = cle_de("site");
    let essayer = async |a| l.e.coffre.essayer_service(&site, None, a).await.unwrap();
    l.faux.recues();
    l.faux.panne("GET", "/data/", Panne::Statut(403), 1000);
    let (v, ()) = tokio::join!(essayer(NUIT), async {
        let vu = || {
            let e = l.faux.etat();
            e.recues.iter().any(|r| r.to_string().contains("/data/"))
        };
        while !vu() {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        l.faux.panne("GET", "", Panne::Statut(403), 1000);
    });
    assert_eq!(v["resultat"], "reporte", "{v}");
    assert!(super::relecture::codes(&l.e.coffre, "W1690").is_empty());
    l.faux.etat().pannes.truncate(1);
    // Une lecture coupée d'un S3 ne reprend que le lendemain.
    let v = essayer(NUIT + super::horaire::JOUR).await;
    assert_eq!(v["mauvais"], true, "{v}");
}
