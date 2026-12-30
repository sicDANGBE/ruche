//! Essai d'un projet entier, sur des dossiers ordinaires. Les vraies instances et leur réseau :
//! `tests/coffre_vm.rs`.

use super::super::banc::Releve;
use super::horaire::NUIT;
use super::restaurer::base;
use super::*;

/// Ce que [`Faux`] fait des projets lancés à part.
#[derive(Debug, Default)]
pub(super) struct Ensembles {
    /// Chaque service et ce que son volume `v` contenait.
    vus: Vec<(String, Vec<String>)>,
    /// Services qui ne sont jamais prêts.
    rates: Vec<&'static str>,
    /// Il ne finit pas.
    sans_fin: bool,
}

pub(super) async fn ensemble(
    f: &Faux,
    projet: &NamespacePath,
    services: Vec<(ServiceSpec, Volumes)>,
) -> Result<Vec<Releve>, Echec> {
    let mut releves = vec![];
    let sans_fin = {
        let mut e = f.ensembles.lock().unwrap();
        for (s, v) in services {
            assert_eq!(s.namespace, *projet);
            let mut fichiers = vec![];
            for (_, d) in v.dossiers {
                assert!(d.starts_with(f.volumes.join("_neufs")), "{d:?}");
                for x in std::fs::read_dir(d).unwrap().flatten() {
                    let texte = std::fs::read(x.path()).unwrap();
                    let texte = String::from_utf8_lossy(&texte);
                    fichiers.push(texte.lines().last().unwrap_or_default().to_owned());
                }
            }
            e.vus.push((s.name.to_string(), fichiers));
            let pret = match e.rates.contains(&s.name.as_str()) {
                true => Err("pas prêt à temps (code 1)".into()),
                false => Ok(Duration::from_secs(3)),
            };
            releves.push(Releve {
                service: s.name,
                pret,
            });
        }
        e.sans_fin
    };
    if sans_fin {
        std::future::pending::<()>().await;
    }
    Ok(releves)
}

impl Essais {
    /// Une base, un site avec ses fichiers, et un service sans données.
    async fn projet() -> Essais {
        let e = Essais::new().await;
        base(&e, "cat > base").await;
        let v = e.volume_de("site");
        std::fs::create_dir_all(&v).unwrap();
        std::fs::write(v.join("page"), "bonjour").unwrap();
        let tot = "[sauvegarde]\nvers = [\"coffre\"]\ndemarrer_apres = \"v/page\"\n";
        e.service("site", "exemple.org/site", tot).await;
        e.copier("site").await.unwrap();
        std::fs::write(v.join("page"), "perdue").unwrap();
        let zeros = "0".repeat(64);
        e.poser(&format!("api = \"ruche/v1\"\nkind = \"service\"\nname = \"web\"\nnamespace = \"m\"\n[image]\nref = \"exemple.org/web@sha256:{zeros}\"\n[resources]\ncpu = \"1\"\nmemory = \"1Gi\"\n[probe]\ntcp = true\nport = 80\n")).await;
        e
    }

    async fn relancer(&self) -> Value {
        let ns = "m".parse().unwrap();
        self.coffre.essayer_projet(&ns, NUIT).await.unwrap()
    }

    fn vus(&self) -> Vec<(String, Vec<String>)> {
        std::mem::take(&mut self.hote.ensembles.lock().unwrap().vus)
    }

    /// Les vrais volumes n'ont pas bougé, les services non plus, et rien ne traîne.
    async fn rien_touche(&self) {
        let lu = |s: &str, f: &str| std::fs::read_to_string(self.volume_de(s).join(f)).unwrap();
        assert_eq!(
            (&*lu("base", "base"), &*lu("site", "page")),
            ("perdue\n", "perdue")
        );
        assert!(self.hote.arrets.lock().unwrap().is_empty());
        let neufs = self.hote.volumes.join("_neufs");
        for s in ["m_base", "m_site", "m_web"] {
            attendre(|| !neufs.join(s).exists()).await;
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn whole_project_starts_apart() {
    let e = Essais::projet().await;
    let v = e.relancer().await;
    assert_eq!(
        (&v["resultat"], &v["mauvais"]),
        (&json!("pret"), &json!(false)),
        "{v}"
    );
    let l = v["services"].as_array().unwrap();
    let noms: Vec<_> = l.iter().map(|s| s["service"].as_str().unwrap()).collect();
    assert_eq!(noms, ["base", "site", "web"]);
    assert!(l.iter().all(|s| s["pret"] == true && s["secondes"] == 3.0));
    assert!(
        l[1]["disque"] == "coffre" && l[2]["disque"].is_null(),
        "{v}"
    );
    // Chacun avec les données de sa copie, toutes là dès le départ.
    let dedans = |s: &str, f: &[&str]| (s.to_owned(), f.iter().map(|f| (*f).to_owned()).collect());
    let voulu: Vec<(String, Vec<String>)> = vec![
        dedans("base", &["\\unrestrict a"]),
        dedans("site", &["bonjour"]),
        dedans("web", &[]),
    ];
    assert_eq!(e.vus(), voulu);
    e.rien_touche().await;
    // Gardé pour `ruche sauvegarde`, tant que le projet existe.
    assert_eq!(e.coffre.projets_essayes(), [v]);
    for s in ["base", "site", "web"] {
        e.supprimer(s, false).await;
    }
    assert!(e.coffre.projets_essayes().is_empty());
}

/// Un service pas prêt, une copie qui ne se rend pas : l'essai échoue et nomme le bon.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn project_trial_names_what_fails() {
    let e = Essais::projet().await;
    e.hote.ensembles.lock().unwrap().rates.push("web");
    let v = e.relancer().await;
    assert_eq!(
        (&v["resultat"], &v["mauvais"]),
        (&json!("echec"), &json!(true))
    );
    let l = &v["services"];
    assert!(l[0]["pret"] == true && l[2]["pret"] == false, "{v}");
    assert_eq!(l[2]["raison"], "pas prêt à temps (code 1)");
    e.rien_touche().await;

    e.vus();
    base(&e, "echo mot-prive >&2; exit 3").await;
    let v = e.relancer().await;
    assert_eq!(v["resultat"], "echec");
    let raison = v["services"][0]["raison"].as_str().unwrap();
    assert!(
        raison.starts_with("R1729") && raison.contains("code 3"),
        "{v}"
    );
    assert!(
        v["services"][1]["raison"]
            .as_str()
            .unwrap()
            .contains("pas lancé")
    );
    assert!(!v.to_string().contains("mot-prive"), "{v}");
    assert!(e.vus().is_empty(), "rien n'est lancé");
    e.rien_touche().await;
}

/// La place et la mémoire de tous sont comptées avant de commencer.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn project_trial_needs_room_first() {
    let e = Essais::projet().await;
    let reporte = |v: &Value, quoi: &str| {
        assert_eq!(v["resultat"], "reporte", "{v}");
        assert!(v["raison"].as_str().unwrap().contains(quoi), "{v}");
    };
    // 101 Gio libres sur 1000, dont 100 à laisser : 1 Gio et deux fois 64 Mio n'y tiennent pas.
    e.hote.memoire.store(101, SeqCst);
    reporte(&e.relancer().await, "1,1 Gio de mémoire");
    e.hote.memoire.store(102, SeqCst);
    // Assez pour chacun, pas pour les deux.
    e.hote.libre.store(100 << 20, SeqCst);
    reporte(&e.relancer().await, "pas assez de place");
    // Tout tiendrait, sans rien laisser aux services qui tournent.
    e.hote.taille.store(100 << 30, SeqCst);
    e.hote.libre.store((10 << 30) + (100 << 20), SeqCst);
    reporte(&e.relancer().await, "pas assez de place");
    assert_eq!(e.hote.a_part.load(SeqCst), 0);
    assert!(e.coffre.projets_essayes().is_empty() && e.vus().is_empty());
    e.hote.libre.store(1 << 40, SeqCst);
    assert_eq!(e.relancer().await["resultat"], "pret");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn project_trial_gives_way_to_a_copy() {
    let e = Essais::projet().await;
    e.hote.ensembles.lock().unwrap().sans_fin = true;
    let lance = || !e.hote.ensembles.lock().unwrap().vus.is_empty();
    let (v, ()) = tokio::join!(e.relancer(), async {
        attendre(lance).await;
        // Un seul essai à la fois.
        let ns = "m".parse().unwrap();
        let autre = e.coffre.essayer_projet(&ns, NUIT).await.unwrap_err();
        assert_eq!(autre.code, "R1731");
        e.copier("site").await.unwrap();
    });
    assert_eq!(v["resultat"], "reporte", "{v}");
    assert!(v["raison"].as_str().unwrap().contains("passe avant"), "{v}");
    e.rien_touche().await;
}

/// Un service arrêté le reste ; un projet vide n'a rien à essayer.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stopped_services_are_left_out() {
    let e = Essais::projet().await;
    let ns: NamespacePath = "m".parse().unwrap();
    let web = "web".parse().unwrap();
    let arret = ruche_state::Command::stop(&ns, &web, "zoe");
    e.env.state.write(arret).await.unwrap();
    let v = e.relancer().await;
    assert_eq!(v["services"].as_array().unwrap().len(), 2, "{v}");
    assert_eq!(
        v["absents"][0],
        json!({ "service": "web", "raison": "arrêté par zoe" })
    );
    let vide = "ailleurs".parse().unwrap();
    let r = e.coffre.essayer_projet(&vide, NUIT).await.unwrap_err();
    assert_eq!(r.code, "R1726");
}

/// Ce que l'essai ne lance pas est dit : une tâche, et les copies d'un service.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn answer_tells_what_was_not_started() {
    let e = Essais::projet().await;
    let zeros = "0".repeat(64);
    let commun = format!(
        "namespace = \"m\"\n[image]\nref = \"exemple.org/web@sha256:{zeros}\"\n[resources]\ncpu = \"1\"\nmemory = \"64Mi\"\n"
    );
    e.poser(&format!(
        "api = \"ruche/v1\"\nkind = \"tache\"\nname = \"nuit\"\n{commun}[horaire]\nheure = \"03:00\"\nfuseau = \"Europe/Paris\"\n"
    ))
    .await;
    e.poser(&format!(
        "api = \"ruche/v1\"\nkind = \"service\"\nname = \"web\"\ncopies = 3\n{commun}[probe]\ntcp = true\nport = 80\n"
    ))
    .await;
    let v = e.relancer().await;
    assert_eq!(v["resultat"], "pret", "{v}");
    assert_eq!(
        v["absents"],
        json!([{ "service": "nuit", "raison": "une tâche : elle n'est pas lancée" }])
    );
    assert_eq!(v["services"][2]["notes"], json!(["une seule copie sur 3"]));
}
