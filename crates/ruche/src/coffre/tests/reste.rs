//! `demarrer_apres` vu du démon : le service repart, ses fichiers arrivent ensuite, et
//! rien de ce qui les coupe n'en perd. Le détail d'une coupure au milieu d'un fichier est
//! dans `ruche-coffre`.

use ruche_api::Restauration;

use super::super::reprise::{GARDE, Notes};
use super::menage::DIX;
use super::restaurer::{accepter, demande, suite};
use super::serveur::Neuf;
use super::*;

const VIDEOS: usize = 12;

fn annuler() -> Restauration {
    Restauration {
        annuler: true,
        ..demande("site")
    }
}

fn renoncer() -> Restauration {
    Restauration {
        renoncer: true,
        ..demande("site")
    }
}

fn video(i: usize) -> String {
    format!("video {i} ").repeat(50)
}

impl Essais {
    fn dans(&self, nom: &str) -> PathBuf {
        self.hote.volumes.join("m_site/v").join(nom)
    }

    fn mettre(&self, nom: &str, texte: &str) {
        let f = self.dans(nom);
        std::fs::create_dir_all(f.parent().unwrap()).unwrap();
        std::fs::write(f, texte).unwrap();
    }

    fn texte(&self, nom: &str) -> Option<String> {
        std::fs::read_to_string(self.dans(nom)).ok()
    }

    /// Une configuration, des vidéos, une copie ; puis tout est abîmé.
    async fn peertube(&self) {
        self.fichiers("site", "demarrer_apres = \"v/config\"\n")
            .await;
        self.mettre("config/production", "bonne");
        for i in 0..VIDEOS {
            self.mettre(&format!("videos/{i}"), &video(i));
        }
        self.copier("site").await.unwrap();
        self.mettre("config/production", "abimee");
        std::fs::remove_dir_all(self.dans("videos")).unwrap();
        self.mettre("avant", "la restauration");
    }

    async fn dire_oui(&self, r: Restauration) -> (Value, i32) {
        let mut l = self.coffre.clone().restaurer(r);
        let (v, fin) = suite(&mut l).await;
        match fin {
            Some(code) => (v, code),
            None => accepter(&mut l).await,
        }
    }

    /// Restaure, et retient le reste.
    async fn repartir(&self) {
        self.hote.retenue.store(false, SeqCst);
        self.peertube().await;
        let mut l = self.coffre.clone().restaurer(demande("site"));
        let (p, _) = suite(&mut l).await;
        assert_eq!(p["reste"]["fichiers"], VIDEOS, "{p}");
        assert_eq!(p["reste"]["tot"], "v/config", "{p}");
        self.hote.retenue.store(true, SeqCst);
        let (v, code) = accepter(&mut l).await;
        assert_eq!(code, 0, "{v}");
        assert_eq!(v["reste"]["fichiers"], VIDEOS, "{v}");
        assert_eq!(self.texte("config/production").as_deref(), Some("bonne"));
        assert_eq!(self.videos(), 0);
    }

    fn videos(&self) -> usize {
        let la = (0..VIDEOS).filter_map(|i| Some((i, self.texte(&format!("videos/{i}"))?)));
        la.inspect(|(i, t)| assert_eq!(*t, video(*i), "à moitié"))
            .count()
    }

    /// Copies de ce service dans le dépôt.
    async fn relire_les(&self, service: &str) -> usize {
        let l = self.relire().await.into_iter();
        l.filter(|i| i["tags"].to_string().contains(service))
            .count()
    }

    fn reste(&self) -> Value {
        ligne(&self.coffre)["reste"].clone()
    }

    async fn arrivee(&self) {
        for _ in 0..200 {
            if self.reste().is_null() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("rien n'arrive : {}", self.reste());
    }

    /// Tout est là, et rien ne traîne.
    async fn tout(&self) {
        self.arrivee().await;
        assert_eq!(self.videos(), VIDEOS);
        assert!(!self.hote.volumes.join("m_site/.suite").exists());
        let note = Notes::new(self.local.clone()).lire("m/site").unwrap();
        assert!(note.restes.is_empty(), "{note:?}");
    }

    /// Ruche s'arrête, puis redémarre.
    async fn relancer_ruche(&mut self) {
        self.coffre.arreter().await;
        let ici = ici(&self.env, &self.local, &self.audit);
        self.coffre = self.avec(ici, self.env.ring.clone());
        self.coffre.balayer_gardes(Duration::ZERO).await;
    }
}

fn ligne(c: &Coffre) -> Value {
    let l = c.tableau().into_iter();
    l.into_iter()
        .find(|l| l["service"] == "m/site")
        .expect("m/site est au tableau")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn service_restarts_first_and_its_videos_follow() {
    let e = Essais::new().await;
    e.repartir().await;
    assert_eq!(*e.hote.arrets.lock().unwrap(), ["arrêté", "relancé"]);

    // Une copie prise maintenant se dirait complète : refusée, et pourquoi.
    let r = e.coffre.copier(&cle_de("site")).await;
    let dit = match r {
        Err(e) => e,
        Ok(mut faits) => faits.remove(0).resultat.unwrap_err(),
    };
    assert_eq!(dit.code, "R1750", "{dit}");
    assert!(dit.texte.contains("12 fichier(s)"), "{dit}");
    assert_eq!(e.relire().await.len(), 1);
    // `ruche status` et `ruche sauvegarde` le disent.
    let alertes = e.coffre.alertes();
    let dit = alertes["m/site"].join(" | ");
    assert!(
        dit.contains("il manque encore") && dit.contains("12 fichier(s)"),
        "{dit}"
    );
    assert_eq!(e.reste()["fichiers"], VIDEOS);

    // Ce que le service fait d'ici là l'emporte.
    e.mettre("videos/3", "la mienne");
    e.hote.retenue.store(false, SeqCst);
    e.arrivee().await;
    assert_eq!(e.texte("videos/3").as_deref(), Some("la mienne"));
    std::fs::write(e.dans("videos/3"), video(3)).unwrap();
    e.tout().await;
    assert_eq!(*e.hote.arrets.lock().unwrap(), ["arrêté", "relancé"]);
    assert!(e.coffre.alertes().is_empty(), "{:?}", e.coffre.alertes());
    e.copier("site").await.unwrap();
    assert_eq!(e.relire().await.len(), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn undo_works_during_and_after() {
    let e = Essais::new().await;
    e.repartir().await;
    let (v, code) = e.dire_oui(annuler()).await;
    assert_eq!(code, 0, "{v}");
    assert_eq!(e.texte("config/production").as_deref(), Some("abimee"));
    assert_eq!(e.texte("avant").as_deref(), Some("la restauration"));
    // Le reste dort avec ses volumes, et les copies reprennent.
    e.hote.retenue.store(false, SeqCst);
    assert!(e.reste().is_null());
    e.coffre.balayer_gardes(Duration::ZERO).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(e.videos(), 0, "rien n'arrive dans l'ancien volume");
    e.copier("site").await.unwrap();
    // Un second `--annuler` y revient : il continue où il en était.
    let (v, code) = e.dire_oui(annuler()).await;
    assert_eq!(code, 0, "{v}");
    e.tout().await;
    // Et une fois tout arrivé, on peut encore revenir.
    let (v, code) = e.dire_oui(annuler()).await;
    assert_eq!(code, 0, "{v}");
    assert_eq!(e.texte("config/production").as_deref(), Some("abimee"));
    assert_eq!(e.videos(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ruche_restarts_in_the_middle() {
    let mut e = Essais::new().await;
    e.repartir().await;
    // Le début d'une suite, coupé : l'atelier est encore dans la garde, ou déjà rangé.
    for _ in 0..2 {
        e.relancer_ruche().await;
        assert_eq!(e.reste()["fichiers"], VIDEOS);
    }
    e.hote.retenue.store(false, SeqCst);
    e.relancer_ruche().await;
    e.tout().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unplugged_disk_is_waited_for() {
    let e = Essais::new().await;
    e.repartir().await;
    let ailleurs = e.disque.path().join("ailleurs");
    std::fs::rename(e.depot(), &ailleurs).unwrap();
    e.hote.retenue.store(false, SeqCst);
    for _ in 0..100 {
        if e.reste()["attend"].is_string() && !e.reste()["attend"].to_string().contains("retenue") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let r = e.reste();
    assert!(!r["attend"].to_string().contains("retenue"), "{r}");
    assert_eq!(r["fichiers"], VIDEOS);
    let dit = e.coffre.alertes()["m/site"].join(" | ");
    assert!(dit.contains("elle attend, et réessaie seule"), "{dit}");
    std::fs::rename(&ailleurs, e.depot()).unwrap();
    e.tout().await;
}

/// Il ne reviendra pas : on garde le service sans ces fichiers.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn giving_up_brings_copies_back() {
    let e = Essais::new().await;
    e.repartir().await;
    let mut l = e.coffre.clone().restaurer(renoncer());
    let (p, _) = suite(&mut l).await;
    assert_eq!(p["proposition"], "renoncer", "{p}");
    assert_eq!(p["fichiers"], VIDEOS, "{p}");
    let (v, code) = accepter(&mut l).await;
    assert_eq!(code, 0, "{v}");
    e.hote.retenue.store(false, SeqCst);
    assert!(e.reste().is_null());
    assert!(!e.hote.volumes.join("m_site/.suite").exists());
    assert_eq!(e.videos(), 0);
    assert_eq!(e.hote.arrets.lock().unwrap().len(), 2, "jamais arrêté");
    e.copier("site").await.unwrap();
    let (v, _) = e.dire_oui(renoncer()).await;
    assert_eq!(v["code"], "R1731", "{v}");
    // `--annuler` reste possible.
    assert_eq!(e.dire_oui(annuler()).await.1, 0);
    assert_eq!(e.texte("avant").as_deref(), Some("la restauration"));
}

/// Effacé puis déclaré à nouveau : la suite attend le service.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn deleted_service_keeps_its_place() {
    let e = Essais::new().await;
    e.repartir().await;
    e.supprimer("site", false).await;
    e.hote.retenue.store(false, SeqCst);
    tokio::time::sleep(Duration::from_millis(500)).await;
    e.coffre.balayer_gardes(Duration::ZERO).await;
    assert_eq!(e.videos(), 0);
    // Revenu, même avec d'autres réglages : ce qui était promis arrive.
    e.fichiers("site", "").await;
    e.coffre.balayer_gardes(Duration::ZERO).await;
    e.tout().await;
}

/// Le service n'accepte pas ses volumes restaurés : les anciens reviennent, et rien ne
/// s'y ajoute.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failed_start_leaves_the_old_volume_alone() {
    let e = Essais::new().await;
    e.peertube().await;
    *e.hote.exige.lock().unwrap() = Some("avant");
    let (v, code) = e.dire_oui(demande("site")).await;
    assert_eq!(code, 1, "{v}");
    assert_eq!(e.texte("config/production").as_deref(), Some("abimee"));
    assert!(e.reste().is_null());
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(e.videos(), 0);
    e.copier("site").await.unwrap();
}

/// Ce qu'une restauration pas finie a remplacé ne vieillit pas ; ce qui dort s'en va
/// avec ses volumes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn kept_volume_waits_for_the_end() {
    let e = Essais::new().await;
    e.repartir().await;
    let gardes = || {
        let d = std::fs::read_dir(e.hote.volumes.join("_gardes/m_site"));
        d.into_iter().flatten().flatten().count()
    };
    for _ in 0..3 {
        e.coffre.balayer_gardes(GARDE).await;
        assert_eq!(gardes(), 1);
    }
    e.hote.retenue.store(false, SeqCst);
    e.tout().await;
    for _ in 0..2 {
        e.coffre.balayer_gardes(GARDE).await;
    }
    assert_eq!(gardes(), 0);

    e.repartir().await;
    assert_eq!(e.dire_oui(annuler()).await.1, 0);
    for _ in 0..2 {
        e.coffre.balayer_gardes(GARDE).await;
    }
    assert_eq!(gardes(), 0);
    let note = Notes::new(e.local.clone()).lire("m/site").unwrap();
    assert!(note.restes.is_empty(), "{note:?}");
    assert!(!e.hote.volumes.join("m_site/.suite").exists());
}

/// Une autre restauration remplace celle qui n'est pas finie.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn another_restore_takes_over() {
    let e = Essais::new().await;
    e.repartir().await;
    e.hote.retenue.store(false, SeqCst);
    let (v, code) = e.dire_oui(demande("site")).await;
    assert_eq!(code, 0, "{v}");
    e.arrivee().await;
    assert_eq!(e.videos(), VIDEOS);
}

/// Abîme les vidéos dans le dépôt (`type` « data », passé la configuration), ou les listes
/// de ses dossiers (« tree »).
async fn gater(e: &Essais, quoi: &str) {
    let mot = e.mot().await;
    let index = e.restic(&e.depot(), &mot, &["list", "index"]);
    let mut faits = 0;
    for id in String::from_utf8(index).unwrap().lines() {
        let lu = e.restic(&e.depot(), &mot, &["cat", "index", id]);
        let lu: Value = serde_json::from_slice(&lu).unwrap();
        for p in lu["packs"].as_array().unwrap() {
            let nom = p["id"].as_str().unwrap();
            let f = e.depot().join("data").join(&nom[..2]).join(nom);
            let mut octets = std::fs::read(&f).unwrap();
            for b in p["blobs"].as_array().unwrap() {
                let n = |c: &str| usize::try_from(b[c].as_u64().unwrap()).unwrap();
                // La configuration est le plus petit morceau.
                if b["type"] == quoi && (quoi == "tree" || n("length") > 45) {
                    octets[n("offset") + 20] ^= 0xff;
                    faits += 1;
                }
            }
            std::fs::remove_file(&f).unwrap();
            std::fs::write(&f, octets).unwrap();
        }
    }
    assert!(faits > 0);
}

/// Ce qui ne peut pas revenir est nommé, et n'est pas attendu pour toujours.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unreadable_files_are_named_at_the_end() {
    let e = Essais::new().await;
    e.repartir().await;
    gater(&e, "data").await;
    e.hote.retenue.store(false, SeqCst);
    e.arrivee().await;
    let l = ligne(&e.coffre);
    assert_eq!(l["manques"]["total"], VIDEOS, "{l}");
    let dit = e.coffre.alertes()["m/site"].join(" | ");
    assert!(dit.contains("n'ont pas pu revenir"), "{dit}");
    assert_eq!(e.videos(), 0);
    // Revenu en arrière, cela ne concerne plus le volume en place.
    assert_eq!(e.dire_oui(annuler()).await.1, 0);
    assert!(ligne(&e.coffre)["manques"].is_null());
}

/// La liste des dossiers est illisible : personne ne sait ce qui manque. On attend, ou
/// on renonce.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unreadable_list_waits_until_someone_gives_up() {
    let e = Essais::new().await;
    e.repartir().await;
    gater(&e, "tree").await;
    e.hote.retenue.store(false, SeqCst);
    let attend = || e.reste()["attend"].as_str().map(ToOwned::to_owned);
    for _ in 0..200 {
        if attend().is_some_and(|a| !a.contains("retenue")) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let dit = attend().expect("elle attend");
    assert!(!dit.contains("retenue"), "{dit}");
    assert_eq!(e.dire_oui(renoncer()).await.1, 0);
    assert!(e.reste().is_null());
}

/// Le ménage pourrait retirer la copie dont la suite a besoin : il passe après elle.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cleanup_waits_for_the_end() {
    let e = Essais::avec_menage().await;
    e.repartir().await;
    e.vieilles("site", &DIX).await;
    e.fichiers("autre", "").await;
    e.copier("autre").await.unwrap();
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(e.combien().await, 12);
    e.hote.retenue.store(false, SeqCst);
    e.tout().await;
    e.local.ecrire("coffre/menage", b"{}").unwrap();
    e.copier("autre").await.unwrap();
    // Une de « site », la dernière d'il y a trois jours, une de « autre ».
    e.attendre_combien(3).await;
}

/// Un serveur neuf : chaque service repart avec ce qu'il lui faut, le reste suit.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn new_server_starts_before_the_end_too() {
    let e = Essais::new().await;
    e.peertube().await;
    e.etat_copie().await;
    let neuf = Neuf::new().await;
    let c = e.contenu(None).await;
    neuf.poser(&e, &c, false).await.unwrap();
    let m = neuf.demarrer().await;
    m.ring.unlock(&e.env.shares[1..]).unwrap();
    let (v, code) = m.suite(Value::Null).await;
    assert_eq!((code, &v["rendus"]), (0, &json!(1)), "{v}");
    assert_eq!(m.arrete("site"), None);
    let v = m.hote.volumes.join("m_site/v");
    let lu = std::fs::read_to_string(v.join("config/production"));
    assert_eq!(lu.unwrap(), "bonne");
    for _ in 0..200 {
        if ligne(&m.coffre)["reste"].is_null() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    for i in 0..VIDEOS {
        let lu = std::fs::read_to_string(v.join(format!("videos/{i}")));
        assert_eq!(lu.unwrap(), video(i));
    }
}

/// Une copie prévue pendant que des fichiers arrivent encore attend, elle n'est pas
/// manquée : la ligne du service le dit. Elle part dès la fin, ou dès qu'on renonce.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn due_copy_waits_for_the_end_of_the_restore() {
    use super::horaire::{Fausse, HEURE, JOUR, NUIT, prevue, suivre};
    for renonce in [false, true] {
        let e = Essais::new().await;
        e.repartir().await;
        e.disque_a(HEURE).await;
        let h = Fausse::new(NUIT - 3600);
        let boucle = suivre(&e.coffre, &h, &e.audit);
        prevue(&e, &e.coffre, "m/site", NUIT).await;
        for nuit in 0..3 {
            h.passe(NUIT + nuit * JOUR);
            prevue(&e, &e.coffre, "m/site", NUIT + (nuit + 1) * JOUR).await;
        }
        let s = e.essai("site");
        assert_eq!((s.echec.unwrap().code.as_str(), s.manques), ("R1750", 0));
        let dits = e.coffre.problemes();
        assert!(dits.iter().all(|p| p["code"] != "R1670"), "{dits:?}");
        assert!(e.coffre.alertes().contains_key("m/site"));
        if renonce {
            assert_eq!(e.dire_oui(renoncer()).await.1, 0);
        } else {
            e.hote.retenue.store(false, SeqCst);
        }
        // Sans que l'horloge avance.
        attendre(|| e.coffre.suivis().faite("m/site", "coffre")).await;
        prevue(&e, &e.coffre, "m/site", NUIT + 3 * JOUR).await;
        assert_eq!(
            e.relire_les("m/site").await,
            2,
            "avant, puis une seule fois"
        );
        boucle.abort();
    }
}
