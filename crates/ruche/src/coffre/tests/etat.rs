//! Copies de l'état de Ruche, rouvertes comme le ferait un serveur neuf.

use std::collections::BTreeSet;

use ruche_api::{FileTrail, Trail};
use ruche_audit::{AuditEntry, Outcome};
use ruche_config::{Object, SecretSource};
use ruche_lien::{ClePublique, Identite};
use ruche_reconcile::Secrets;
use ruche_secrets::MasterCheck;
use ruche_state::{Forme, Options, Registre, StateError, StateNode, VolumeKey};

use super::*;
use crate::alloc::Alloc;
use crate::coffre::machine::{CopieError, MACHINE, Relue, relire};
use crate::keyring::{Keyring, SecretReader};

fn projet() -> NamespacePath {
    "m".parse().unwrap()
}

impl Essais {
    async fn secret(&self, nom: &str, valeur: &str) {
        self.env.ring.ensure_ns_key(&projet()).await.unwrap();
        let mut o = ruche_config::load(
            Path::new("x.toml"),
            &format!("api = \"ruche/v1\"\nkind = \"secret\"\nname = \"{nom}\"\nnamespace = \"m\"\nvaleur = \"{valeur}\"\n"),
        )
        .unwrap()
        .object;
        let cle = o.key();
        let Object::Secret(s) = &mut o else { panic!() };
        s.source = self.env.ring.seal(&cle, valeur.as_bytes()).unwrap();
        assert!(matches!(s.source, SecretSource::Sealed { .. }));
        let put = Command::Put(Box::new(o));
        self.env.state.write(put).await.unwrap();
    }

    async fn etat(&self) -> Result<Instantane, Echec> {
        let faits = self.coffre.copier_etat().await?;
        assert_eq!(faits.len(), 1);
        faits.into_iter().next().unwrap().resultat
    }

    /// Ce que `dump` rend de cette copie, lue par notre propre lecteur.
    async fn flux(&self, id: &str) -> Vec<u8> {
        let s = Arc::new(ruche_coffre::Dossier::ouvrir(&self.depot()).unwrap());
        let d = ruche_coffre::Depot::ouvrir(s, &self.mot().await).unwrap();
        let mut v = Vec::new();
        d.flux(id, "export", &mut v).unwrap();
        v
    }

    fn cle_du_depot(&self) -> Vec<u8> {
        std::fs::read(self.depot().join(cle::FICHIER)).unwrap()
    }
}

fn lue(flux: &[u8]) -> Relue<std::io::BufReader<&[u8]>> {
    relire(flux).unwrap()
}

/// Un serveur neuf, remonté avec ces parts et le `ruche.cle` du dépôt.
struct Neuf {
    dir: tempfile::TempDir,
    state: Arc<StateNode>,
    ring: Arc<Keyring>,
}

async fn remonter(flux: &[u8], ruche_cle: &[u8], textes: &[String]) -> Neuf {
    let parts = crate::keyring::parse(textes).unwrap();
    let (maitre, _) = cle::depuis_parts(&parts, ruche_cle).unwrap();
    let (_, enveloppe) = cle::lire(ruche_cle).unwrap();
    let etat = lue(flux).rouvrir(&maitre, &enveloppe).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let dossier = dir.path().join("state");
    let state = StateNode::open(&dossier, 1, Options::default());
    let state = Arc::new(state.await.unwrap());
    let e = lue(flux).entete;
    let fait = state.installer(e.machine, e.forme, etat.clone()).await;
    fait.unwrap();
    assert_eq!(state.read().snapshot(), etat, "révisions comprises");
    let temoin = dir.path().join("master.check");
    MasterCheck::of(&maitre).save(&temoin).unwrap();
    let ring = Keyring::new(
        state.clone(),
        temoin,
        ruche_reprise::Reserve::aucune().into(),
    );
    ring.unlock(textes).unwrap();
    Neuf { dir, state, ring }
}

impl Neuf {
    fn secret(&self, nom: &str) -> String {
        let r = SecretReader(self.ring.clone());
        r.resolve(&projet(), &nom.parse().unwrap()).unwrap()
    }
}

fn contient(ou: &[u8], quoi: &[u8]) -> bool {
    ou.windows(quoi.len()).any(|w| w == quoi)
}

fn ordre(faits: &[Value]) -> Vec<&str> {
    let noms = faits.iter().map(|f| f["service"].as_str().unwrap());
    noms.collect()
}

/// Services des instantanés, du plus ancien au plus récent.
fn copies(instantanes: &[Value]) -> Vec<String> {
    let mut v: Vec<_> = instantanes.iter().collect();
    v.sort_by_key(|i| i["time"].as_str().unwrap().to_owned());
    let noms = v.into_iter().map(|i| {
        let tags = i["tags"].as_array().unwrap();
        let nom = tags.iter().find_map(|t| {
            let t = t.as_str().unwrap();
            [MACHINE, "m/base", "m/appli"]
                .into_iter()
                .find(|n| t.contains(n))
        });
        nom.unwrap().to_owned()
    });
    noms.collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn state_is_taken_before_services() {
    let e = Essais::new().await;
    e.secret("mdp", "ancien").await;
    let (la, va) = (e.env.dir.path().join("la"), e.env.dir.path().join("va"));
    let script = format!(
        "touch {}; while ! test -e {}; do sleep 0.05; done; echo donnees",
        la.display(),
        va.display()
    );
    e.export("base", &script).await;
    e.fichiers("appli", "").await;
    let coffre = e.coffre.clone();
    let tout = tokio::spawn(async move { coffre.tout(&coffre.a_copier(None)).await });
    attendre(|| la.exists()).await;
    e.secret("mdp", "nouveau").await;
    std::fs::write(&va, "").unwrap();
    let faits = tout.await.unwrap();
    assert_eq!(ordre(&faits), [MACHINE, "m/base", "m/appli"]);
    assert!(faits.iter().all(|f| f["complet"] == true), "{faits:?}");
    let instantanes = e.relire().await;
    assert_eq!(
        copies(&instantanes),
        [MACHINE, "m/base", "m/appli", MACHINE]
    );

    // La seconde connaît le secret changé pendant la copie, la première l'ancien.
    let cle = e.cle_du_depot();
    let mut etats: Vec<_> = instantanes.iter().collect();
    etats.sort_by_key(|i| i["time"].as_str().unwrap().to_owned());
    for (i, attendu) in [(0, "ancien"), (3, "nouveau")] {
        let flux = e.flux(etats[i]["id"].as_str().unwrap()).await;
        let neuf = remonter(&flux, &cle, &e.env.shares[..2]).await;
        assert_eq!(neuf.secret("mdp"), attendu);
    }
    assert_eq!(
        faits[0]["instantane"], etats[3]["id"],
        "la seconde est montrée"
    );

    // Rien n'a changé pendant celle-ci : une seule copie de l'état.
    e.coffre.tout(&e.coffre.a_copier(None)).await;
    assert_eq!(e.relire().await.len(), 7);
    // Un service copié seul ne la refait pas.
    e.copier("appli").await.unwrap();
    assert_eq!(e.relire().await.len(), 8);
    assert!(e.coffre.suivis().lire()[MACHINE]["coffre"].bonne.is_some());
}

/// Un certificat renouvelé pendant la copie compte autant qu'un objet ; ce que la
/// copie écrit elle-même ne compte pas.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn changed_certificate_is_copied_again() {
    let e = Essais::new().await;
    e.fichiers("appli", "").await;
    // La toute première crée la clé de copie et la fiche du disque.
    e.coffre.tout(&e.coffre.a_copier(None)).await;
    // Notée après la copie de l'état : il se copie encore, avec elle.
    let noms = copies(&e.relire().await);
    assert_eq!(noms, [MACHINE, "m/appli", MACHINE]);

    let (la, va) = (e.env.dir.path().join("la"), e.env.dir.path().join("va"));
    let script = format!(
        "touch {}; while ! test -e {}; do sleep 0.05; done; echo donnees",
        la.display(),
        va.display()
    );
    e.export("base", &script).await;
    let coffre = e.coffre.clone();
    let tout = tokio::spawn(async move { coffre.tout(&[cle_de("base")]).await });
    attendre(|| la.exists()).await;
    let certificat = Command::PutBlob {
        key: "proxy/acme/exemple.org".into(),
        value: b"neuf".to_vec(),
    };
    e.env.state.write(certificat).await.unwrap();
    std::fs::write(&va, "").unwrap();
    let faits = tout.await.unwrap();
    let instantanes = e.relire().await;
    assert_eq!(copies(&instantanes)[3..], [MACHINE, "m/base", MACHINE]);
    let flux = e.flux(faits[0]["instantane"].as_str().unwrap()).await;
    let relue = lue(&flux);
    let certificat = relue.etat().blob("proxy/acme/exemple.org");
    assert_eq!(certificat, Some(&b"neuf"[..]));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn project_keys_open_after_a_rekey() {
    let e = Essais::new().await;
    e.secret("mdp", "tres-secret").await;
    let avant = e.etat().await.unwrap().id.to_string();
    let vieux_cle = e.cle_du_depot();
    let parts = e.env.ring.rekey_begin(&e.env.shares[..2]).unwrap();
    assert_eq!(e.env.ring.rekey_confirm(&parts[..2]).await, Ok(true));
    e.etat().await.unwrap();
    assert_eq!(e.relire().await.len(), 2);

    // La copie d'avant, avec les parts en vigueur et le `ruche.cle` réécrit.
    let flux = e.flux(&avant).await;
    let neuf = remonter(&flux, &e.cle_du_depot(), &parts[1..]).await;
    assert_eq!(neuf.secret("mdp"), "tres-secret");
    let mot = cle::tests::mot_de_passe(&neuf.ring, 1).await.unwrap();
    assert_eq!(
        *mot,
        *e.mot().await,
        "le serveur neuf continue le même dépôt"
    );
    // Un disque resté débranché : les parts d'avant, avec son `ruche.cle`.
    let neuf = remonter(&flux, &vieux_cle, &e.env.shares[..2]).await;
    assert_eq!(neuf.secret("mdp"), "tres-secret");

    // Ni secret, ni clé maître, ni clé de copie, même enveloppée.
    let anciennes = crate::keyring::parse(&e.env.shares[..2]).unwrap();
    let (maitre, mot) = cle::depuis_parts(&anciennes, &vieux_cle).unwrap();
    let relue = lue(&flux);
    let etat = relue.etat();
    assert!(etat.cles("coffre/cle/").is_empty());
    let k = etat.blob("nskey/m").unwrap();
    let k = ruche_secrets::WrappedKey::from_bytes(k).unwrap();
    assert!(
        !ruche_secrets::opens(&maitre, &k),
        "plus sous la clé maître"
    );
    let (_, enveloppe) = cle::lire(&vieux_cle).unwrap();
    let hexa = |b: &[u8]| b.iter().map(|o| format!("{o:02x}")).collect::<String>();
    assert!(!contient(&flux, hexa(&enveloppe.to_bytes()).as_bytes()));
    for s in ["tres-secret", &mot] {
        assert!(!contient(&flux, s.as_bytes()) && !contient(&flux, hexa(s.as_bytes()).as_bytes()));
    }
    // Avec les mauvaises parts, rien.
    let autre = Env::new().await;
    let autres = crate::keyring::parse(&autre.shares[..2]).unwrap();
    assert!(cle::depuis_parts(&autres, &vieux_cle).is_err());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn machine_comes_back_whole() {
    let e = Essais::new().await;
    let d = e.env.dir.path();
    let cle_publique = Identite::ouvrir(d).unwrap().cle();
    let mut alloc = Alloc::default();
    let plage = alloc.uid_range(&projet());
    alloc.save(&e.local).unwrap();
    let volume = VolumeKey {
        namespace: projet(),
        service: "base".parse().unwrap(),
        volume: "v".parse().unwrap(),
    };
    e.local.epoque_suivante(&volume).unwrap();
    e.local.epoque_suivante(&volume).unwrap();
    let certificat = Command::PutBlob {
        key: "proxy/acme/exemple.org".into(),
        value: b"scelle".to_vec(),
    };
    e.env.state.write(certificat).await.unwrap();
    for n in 0..3 {
        e.audit.commit(entree(n)).await.unwrap();
    }
    let i = e.etat().await.unwrap();
    assert!(i.complet && i.alertes.is_empty(), "{i:?}");
    assert_eq!(i.chemins, ["/export"]);

    // Lisible avec restic seul, comme le dit le guide.
    let flux = e.restic(&e.depot(), &e.mot().await, &["dump", "latest", "/export"]);
    e.relire().await;
    let relue = lue(&flux);
    assert_eq!(relue.alloc.as_ref(), Some(&alloc));
    assert_eq!(relue.alloc.clone().unwrap().uid_range(&projet()), plage);
    let identite = Identite::exportee(relue.identite.as_ref().unwrap());
    assert_eq!(identite, Some(cle_publique));
    assert_eq!(relue.entete.epoques["m/base/v"], 2);
    let r = &relue.entete.reglages;
    assert_eq!(
        (r.https.as_str(), r.acme_racine.as_deref()),
        ("0.0.0.0:443", Some("PEM"))
    );
    assert_eq!(r.cgroup, "/sys/fs/cgroup/ruche");
    assert_eq!(r.admin, "30005");
    assert_eq!(relue.entete.forme, Forme::Seule);
    assert_eq!(
        relue.etat().blob("proxy/acme/exemple.org"),
        Some(&b"scelle"[..])
    );
    let fin = relue.entete.audit.clone().unwrap();
    assert_eq!((fin.numero, fin.lignes.len()), (3, 3));

    // Le nouveau journal dit la coupure, et n'accuse personne d'altération.
    let suite = relue.suite_audit();
    let neuf = remonter(&flux, &e.cle_du_depot(), &e.env.shares[..2]).await;
    let local = Arc::new(Local::ouvrir(neuf.dir.path(), &neuf.state.read()).unwrap());
    let journal = neuf.dir.path().join("audit.log");
    let trail = FileTrail::open(&journal, neuf.state.clone(), local);
    trail.await.unwrap().commit(suite).await.unwrap();
    let texte = std::fs::read_to_string(&journal).unwrap();
    assert_eq!(texte.lines().count(), 1, "{texte}");
    assert!(
        texte.contains("audit-coupe") && texte.contains(&fin.hachage),
        "{texte}"
    );
}

fn entree(n: u32) -> AuditEntry {
    AuditEntry {
        at: std::time::SystemTime::now(),
        actor: "root".into(),
        action: format!("action-{n}"),
        target: "plateforme".into(),
        outcome: Outcome::Ok,
        details: None,
    }
}

/// Une image faite ici, sans couche : la référence du service, `local/…`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn local_image_travels_with_the_state() {
    let e = Essais::new().await;
    let images = crate::driver::Paths::under(e.env.dir.path()).images;
    let poser = |octets: &[u8]| {
        use sha2::Digest;
        let h = hex::encode(sha2::Sha256::digest(octets));
        std::fs::write(images.join("blobs/sha256").join(&h), octets).unwrap();
        h
    };
    let image = |commande: &str| {
        let config = json!({ "config": { "Cmd": [commande] } }).to_string();
        let config = poser(config.as_bytes());
        let m = json!({ "config": { "digest": format!("sha256:{config}") }, "layers": [] });
        let h = poser(m.to_string().as_bytes());
        let fiche = json!({
            "manifest": format!("sha256:{h}"),
            "config": format!("sha256:{config}"),
            "layers": [],
            "local": ["m"],
        });
        let nom = images.join("images/sha256").join(format!("{h}.json"));
        std::fs::write(nom, fiche.to_string()).unwrap();
        (h, config)
    };
    let ((h, config), (ajoutee, _)) = (image("srv"), image("cache"));
    e.poser(&format!(
        "api = \"ruche/v1\"\nkind = \"service\"\nname = \"web\"\nnamespace = \"m\"\n[image]\nref = \"local/m@sha256:{h}\"\n[resources]\ncpu = \"1\"\nmemory = \"64Mi\"\n[probe]\ntcp = true\nport = 80\n[containers.cache]\nimage = \"local/m@sha256:{ajoutee}\"\ncpu = \"1\"\nmemory = \"64Mi\"\n",
    ))
    .await;
    let i = e.etat().await.unwrap();
    assert!(i.alertes.is_empty(), "{i:?}");
    let flux = e.flux(&i.id.to_string()).await;
    let relue = lue(&flux);
    let attendue = BTreeSet::from([&h, &ajoutee].map(|h| format!("sha256:{h}")));
    assert_eq!(relue.entete.images, attendue);
    let d = tempfile::tempdir().unwrap();
    relue
        .images(&ruche_image::ImageStore::open(d.path()).unwrap())
        .unwrap();
    assert!(d.path().join("blobs/sha256").join(&config).is_file());

    // Abîmée ici : elle seule est écartée, et la copie le dit.
    std::fs::write(images.join("blobs/sha256").join(&config), "{}").unwrap();
    let i = e.etat().await.unwrap();
    assert_eq!(i.alertes.len(), 1, "{i:?}");
    assert!(
        i.alertes[0].contains("abîmée") && i.alertes[0].contains(&h[..12]),
        "{i:?}"
    );
    assert_eq!(e.coffre.suivis().lire()[MACHINE]["coffre"].essai, {
        let s = e.coffre.suivis().lire()[MACHINE]["coffre"].clone();
        assert_ne!(Some(i.id.to_string()), s.bonne.map(|b| b.instantane));
        s.essai
    });
    let relue_abimee = e.flux(&i.id.to_string()).await;
    let r = lue(&relue_abimee)
        .images(&ruche_image::ImageStore::open(d.path().join("b")).unwrap())
        .unwrap();
    assert!(r.refusees.keys().eq([&format!("sha256:{h}")]), "{r:?}");
    assert_eq!(e.relire().await.len(), 2);

    // Déclarée mais perdue : la copie s'écrit, sans passer pour bonne.
    std::fs::remove_file(images.join("images/sha256").join(format!("{h}.json"))).unwrap();
    let i = e.etat().await.unwrap();
    assert!(i.alertes[0].contains("absente d'ici"), "{i:?}");
}

/// Copier depuis une machine qui ne porte pas les services, ou qui ne joint plus
/// les autres : la copie s'écrit, et dit ce qu'elle vaut.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn secondary_or_isolated_machine_says_so() {
    let e = Essais::new().await;
    for (n, projet) in [(1, "m"), (2, "autre")] {
        let zeros = n.to_string().repeat(64);
        e.poser(&format!(
            "api = \"ruche/v1\"\nkind = \"service\"\nname = \"web\"\nnamespace = \"{projet}\"\n[image]\nref = \"local/{projet}@sha256:{zeros}\"\n[resources]\ncpu = \"1\"\nmemory = \"64Mi\"\n[probe]\ntcp = true\nport = 80\n",
        ))
        .await;
    }
    // Celle-ci n'est pas la fondatrice.
    let k = |b| ClePublique::depuis([b; 32]);
    let mut r = Registre::nouveau("ici".parse().unwrap(), k(1), vec![]);
    let mut dsm = r.machines[0].clone();
    (dsm.id, dsm.nom) = (2, "dsm01".parse().unwrap());
    r.machines.push(dsm);
    r.fondateur = 2;
    e.env.state.write(r.ecriture()).await.unwrap();
    let forme = Forme::Cluster { temoin: false };
    e.env.state.changer_forme(forme).await.unwrap();
    let i = e.etat().await.unwrap();
    assert_eq!(
        i.alertes,
        Vec::<String>::new(),
        "rien ne manque à cette copie"
    );
    let faits = e.coffre.copier_etat().await.unwrap();
    let a = &faits[0].json()["infos"];
    assert_eq!(a.as_array().unwrap().len(), 1, "{a}");
    let a = a[0].as_str().unwrap();
    assert!(a.contains("« dsm01 »"), "{a}");
    assert!(a.contains("local/m@") && a.contains("local/autre@"), "{a}");
    let flux = e.flux(&i.id.to_string()).await;
    assert_eq!(lue(&flux).entete.forme, forme);

    // Plus aucun ordre ne passe : l'état d'ici est peut-être en retard.
    let signe = Command::PutBlob {
        key: "cluster/signe".into(),
        value: vec![1],
    };
    e.env.state.write(signe).await.unwrap();
    let i = e.etat().await.unwrap();
    assert!(i.alertes[0].contains("état peut-être ancien"), "{i:?}");
    assert_eq!(i.alertes.len(), 1, "{i:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn damaged_or_future_machine_copy_is_refused() {
    let e = Essais::new().await;
    Identite::ouvrir(e.env.dir.path()).unwrap();
    e.audit.commit(entree(0)).await.unwrap();
    let mut alloc = Alloc::default();
    alloc.ipam.project(&projet()).unwrap();
    alloc.save(&e.local).unwrap();
    let id = e.etat().await.unwrap().id.to_string();
    e.relire().await;
    let flux = e.flux(&id).await;
    let refus = |f: &[u8]| match relire(f) {
        Err(e) => e,
        Ok(r) => panic!("{r:?}"),
    };
    let texte = String::from_utf8_lossy(&flux).into_owned();
    let futur = texte.replacen("\"version\":1", "\"version\":2,\"neuf\":0", 1);
    let r = refus(futur.as_bytes());
    assert!(matches!(r, CopieError::Version(2)), "{r}");
    assert!(r.to_string().contains("plus récent que ce Ruche"), "{r}");
    for (avant, apres) in [
        ("\"version\":1", "\"version\":0"),
        ("\"version\":1", "\"version\":1,\"inconnu\":0"),
        ("\"machine\":1", "\"machine\":0"),
        ("\"identite\":\"M", "\"identite\":\"N"),
        ("action-0", "action-1"),
        ("\"empreinte\":\"", "\"empreinte\":\"0"),
        ("\"octet\":1", "\"octet\":1,\"inconnu\":0"),
        ("\"octet\":1", "\"octet\":0"),
    ] {
        assert!(texte.contains(avant), "{avant}");
        let r = refus(texte.replacen(avant, apres, 1).as_bytes());
        assert!(matches!(r, CopieError::Illisible(_)), "{apres} : {r}");
    }
    let lignes: Vec<usize> = flux
        .iter()
        .enumerate()
        .filter(|(_, b)| **b == b'\n')
        .map(|(i, _)| i)
        .collect();
    for n in [0, 10, lignes[0], lignes[0] + 1, lignes[1]] {
        refus(&flux[..n]);
    }
    // Un état seul, d'une version plus récente.
    let r = ruche_state::Snapshot::importer(br#"{"format":9}"#).unwrap_err();
    assert!(matches!(r, StateError::FormatRecent(9)));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn locked_ruche_does_not_copy_its_state() {
    let e = Essais::new().await;
    let ferme = e.avec(ici(&e.env, &e.local, &e.audit), e.env.restarted());
    let faits = ferme.copier_etat().await.unwrap();
    assert_eq!(code(faits[0].resultat.clone()), "R1400");
    assert!(vide(e.disque.path()));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn state_goes_nowhere_without_a_disk_here() {
    let e = Essais::new().await;
    assert!(e.coffre.etat_a_copier());
    // Dans un cluster, seule la machine qui porte le disque y copie.
    let k = |b| ClePublique::depuis([b; 32]);
    let mut r = Registre::nouveau("autre".parse().unwrap(), k(1), vec![]);
    e.env.state.write(r.ecriture()).await.unwrap();
    e.env
        .state
        .changer_forme(Forme::Cluster { temoin: false })
        .await
        .unwrap();
    assert!(!e.coffre.etat_a_copier());
    assert_eq!(code(e.etat().await), "R1724");
    r = Registre::nouveau("ici".parse().unwrap(), k(1), vec![]);
    e.env.state.write(r.ecriture()).await.unwrap();
    assert!(e.coffre.etat_a_copier());
    e.etat().await.unwrap();
    assert_eq!(e.relire().await.len(), 1);
    // Un témoin n'a pas la clé maître.
    e.env
        .state
        .changer_forme(Forme::Cluster { temoin: true })
        .await
        .unwrap();
    assert!(!e.coffre.etat_a_copier());
    let r = e.etat().await.unwrap_err();
    assert!(r.code == "R1724" && r.texte.contains("témoin"), "{r}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn service_named_like_the_state_is_refused() {
    let e = Essais::new().await;
    e.etat().await.unwrap();
    let cle = ObjectKey {
        kind: Kind::Service,
        namespace: "ruche".parse().unwrap(),
        name: "machine".parse().unwrap(),
    };
    let r = e.coffre.copier(&cle).await.unwrap_err();
    assert!(r.code == "R1724" && r.texte.contains("renommez"), "{r}");
    // Le suivi de l'état reste quand un service est copié.
    e.fichiers("site", "").await;
    e.copier("site").await.unwrap();
    assert_eq!(e.relire().await.len(), 2);
    assert!(e.coffre.suivis().lire().contains_key(MACHINE));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tampered_audit_or_missing_file_is_told() {
    let e = Essais::new().await;
    e.audit.commit(entree(0)).await.unwrap();
    std::fs::remove_file(e.env.dir.path().join("racine.pem")).unwrap();
    let journal = e.env.dir.path().join("audit.log");
    let texte = std::fs::read_to_string(&journal).unwrap();
    std::fs::write(&journal, texte.replace("action-0", "action-9")).unwrap();
    let i = e.etat().await.unwrap();
    e.relire().await;
    assert!(i.alertes[0].contains("audit"), "{i:?}");
    assert!(i.alertes[1].contains("racine.pem"), "{i:?}");
    assert_eq!(e.coffre.suivis().lire()[MACHINE]["coffre"].bonne, None);
}
