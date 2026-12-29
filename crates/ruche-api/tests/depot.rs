//! Suivi d'un dépôt Git, avec un lecteur simulé.
mod common;

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use common::*;
use futures::future::BoxFuture;
use ruche_api::{ApiClient, LecteurGit, Suiveur};
use ruche_audit::Outcome;
use ruche_config::DepotSpec;
use ruche_git::{Contenu, Fichier, Lecture, Signature};
use serde_json::{Value, json};

const CLE: &str =
    "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIAEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEB";

/// Le dépôt distant : son dernier commit, ou une panne.
struct Distant {
    tete: Mutex<Result<Contenu, String>>,
    /// `connu` et `base` de chaque lecture.
    lectures: Mutex<Vec<(Option<String>, Option<String>)>>,
}

impl LecteurGit for Distant {
    fn lire(
        &self,
        _: DepotSpec,
        connu: Option<String>,
        base: Option<String>,
    ) -> BoxFuture<'_, Result<Lecture, String>> {
        let tete = self.tete.lock().unwrap().clone();
        self.lectures.lock().unwrap().push((connu.clone(), base));
        Box::pin(async move {
            let c = tete?;
            Ok(match connu == Some(c.commit.clone()) {
                true => Lecture::Inchange,
                false => Lecture::Neuf(Box::new(c)),
            })
        })
    }
}

fn valide() -> Signature {
    Signature::Valide("SHA256:alice".into())
}

fn commit(n: &str, signature: Signature, fichiers: &[String]) -> Contenu {
    let fichiers = fichiers.iter().enumerate().map(|(i, t)| Fichier {
        nom: format!("{i}.toml"),
        texte: t.clone(),
    });
    Contenu {
        commit: n.repeat(40),
        titre: format!("commit {n}"),
        auteur: "Alice".into(),
        date: 1,
        signature,
        suit: true,
        fichiers: Ok(fichiers.collect()),
    }
}

fn config(ns: &str, nom: &str, valeur: &str) -> String {
    format!(
        "api = \"ruche/v1\"\nkind = \"config\"\nname = \"{nom}\"\nnamespace = \"{ns}\"\n[valeurs]\nA = \"{valeur}\"\n"
    )
}

fn depot(reste: &str) -> String {
    format!(
        "api = \"ruche/v1\"\nkind = \"depot\"\nname = \"maison\"\nnamespace = \"plateforme\"\nurl = \"https://git.exemple.fr/a/b.git\"\nnamespaces = [\"a\"]\nsignatures = [\"{CLE}\"]\n{reste}"
    )
}

struct Essai {
    env: Env,
    c: ApiClient,
    distant: Arc<Distant>,
    s: Suiveur,
    maintenant: Instant,
}

impl Essai {
    async fn new(c: Contenu) -> Self {
        let env = start(admin(), false).await;
        let client = ApiClient::new(&env.socket);
        assert_eq!(apply(&client, "d.toml", &depot("")).await.0, 200);
        let distant = Arc::new(Distant {
            tete: Mutex::new(Ok(c)),
            lectures: Mutex::default(),
        });
        let s = Suiveur::new(env.context(admin(), false), distant.clone());
        Essai {
            env,
            c: client,
            distant,
            s,
            maintenant: Instant::now(),
        }
    }

    fn pousser(&self, c: Contenu) {
        *self.distant.tete.lock().unwrap() = Ok(c);
    }

    async fn apres(&mut self, secondes: u64) -> Value {
        self.maintenant += Duration::from_secs(secondes);
        self.s.tour(self.maintenant).await;
        self.vu().await
    }

    async fn vu(&self) -> Value {
        let (s, v) = call(&self.c, "GET", "/v1/depots", Value::Null).await;
        assert_eq!(s, 200, "{v}");
        v["depots"][0].clone()
    }

    async fn valeur(&self, nom: &str) -> Value {
        let chemin = format!("/v1/objects/config/a/x/{nom}");
        let (_, v) = call(&self.c, "GET", &chemin, Value::Null).await;
        v["objet"]["Config"]["values"]["A"].clone()
    }

    async fn accepter(&self, n: &str) -> (u16, Value) {
        let corps = json!({ "commit": n.repeat(40) });
        call(&self.c, "POST", "/v1/depots/maison/accepter", corps).await
    }

    fn audit(&self, action: &str) -> Vec<(String, Outcome, Value)> {
        let mut out = vec![];
        let mut voir = |e: ruche_audit::LoggedEntry| {
            if e.action == action {
                let details = e.details.unwrap_or_default();
                out.push((e.actor, e.outcome, details));
            }
        };
        self.env.trail.visit(&mut voir).unwrap();
        out
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_signed_commit_is_applied_as_a_whole_and_once() {
    let un = [config("a/x", "un", "1"), config("a/x", "deux", "1")];
    let mut e = Essai::new(commit("a", valide(), &un)).await;
    let v = e.apres(0).await;
    assert_eq!(v["suivi"]["etat"], "a-jour", "{v}");
    assert_eq!(v["applique"]["commit"], "a".repeat(40));
    assert_eq!(v["applique"]["par"], "clé SHA256:alice");
    assert_eq!(e.valeur("deux").await, "1");
    let traces = e.audit("commit");
    assert_eq!(traces.len(), 1);
    assert_eq!(traces[0].0, "depot/maison@aaaaaaaaaaaa");
    assert_eq!(traces[0].2["commit"], "a".repeat(40));

    // Rien de neuf : l'état ne bouge plus, même après un redémarrage.
    let r = e.env.state.read().revision();
    e.apres(5).await;
    e.apres(60).await;
    e.s = Suiveur::new(e.env.context(admin(), false), e.distant.clone());
    e.apres(60).await;
    assert_eq!(e.env.state.read().revision(), r);
    let lectures = e.distant.lectures.lock().unwrap().clone();
    let a = Some("a".repeat(40));
    assert_eq!(
        lectures,
        [(None, None), (None, a.clone()), (None, a)],
        "relu en entier après un envoi ou un redémarrage : les écarts se voient"
    );

    // Une erreur dans un fichier : rien ne change, et le commit reste le même.
    let faux = [config("a/x", "un", "2"), config("b/x", "ailleurs", "2")];
    e.pousser(commit("b", valide(), &faux));
    let v = e.apres(60).await;
    assert_eq!(v["suivi"]["etat"], "echec", "hors de ses namespaces : {v}");
    assert_eq!(v["suivi"]["vu"]["commit"], "b".repeat(40));
    assert_eq!(v["applique"]["commit"], "a".repeat(40));
    assert_eq!(e.valeur("un").await, "1");
    // Le suivant répare, et `deux` n'est pas supprimé sans `retirer`.
    e.pousser(commit("c", valide(), &faux[..1]));
    let v = e.apres(60).await;
    assert_eq!(v["suivi"]["etat"], "a-jour", "{v}");
    assert_eq!(
        (e.valeur("un").await, e.valeur("deux").await),
        (json!("2"), json!("1"))
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn anything_doubtful_waits_for_one_precise_commit() {
    let f = [config("a/x", "un", "1")];
    let mut e = Essai::new(commit("a", Signature::Absente, &f)).await;
    let v = e.apres(0).await;
    assert_eq!(v["suivi"]["etat"], "attente", "{v}");
    assert_eq!(v["suivi"]["objets"], json!(["+ config/a/x/un"]));
    assert_eq!(e.valeur("un").await, Value::Null, "rien n'est écrit");

    let (s, v) = e.accepter("b").await;
    assert_eq!((s, &v["code"]), (409, &json!("R1902")), "{v}");
    let membre = e.env.as_identity(member("a")).await;
    let (s, _) = call(
        &ApiClient::new(&membre),
        "POST",
        "/v1/depots/maison/accepter",
        json!({ "commit": "a".repeat(40) }),
    )
    .await;
    assert_eq!(s, 403);
    let (s, _) = call(&ApiClient::new(&membre), "GET", "/v1/depots", Value::Null).await;
    assert_eq!(s, 403);

    // Un autre est arrivé entre l'accord et l'application : il attend, lui aussi.
    assert_eq!(e.accepter("a").await.0, 200);
    e.pousser(commit("b", Signature::Inconnue("SHA256:m".into()), &f));
    let v = e.apres(60).await;
    assert_eq!(v["suivi"]["etat"], "attente", "{v}");
    assert_eq!(v["applique"], Value::Null);
    assert_eq!(e.accepter("b").await.0, 200);
    let v = e.apres(5).await;
    assert_eq!(v["suivi"]["etat"], "a-jour", "{v}");
    assert_eq!(v["applique"]["par"], "uid:0");
    assert_eq!(e.audit("accepter").len(), 3, "deux accords et un refus");

    // L'accord a servi : revenir à ce commit plus tard en demande un autre.
    e.pousser(commit("c", valide(), &f));
    assert_eq!(e.apres(60).await["applique"]["commit"], "c".repeat(40));
    e.pousser(commit("b", Signature::Absente, &f));
    let v = e.apres(60).await;
    assert_eq!(v["suivi"]["etat"], "attente", "{v}");
    assert_eq!(v["applique"]["commit"], "c".repeat(40));

    // Bien signé, mais ramené en arrière.
    let mut vieux = commit("d", valide(), &f);
    vieux.suit = false;
    e.pousser(vieux);
    let v = e.apres(60).await;
    let raison = v["suivi"]["raison"].as_str().unwrap();
    assert!(raison.contains("ne suit pas"), "{v}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failure_is_tried_again_less_and_less_often() {
    let mut e = Essai::new(commit("a", valide(), &[service_toml("a/x", "web")])).await;
    *e.env.images.refusal.lock().unwrap() = Some(ruche_config::Diagnostic::error("R0811", "non"));
    let essais = |e: &Essai| e.env.images.submitted.lock().unwrap().len();
    let v = e.apres(0).await;
    assert_eq!(v["suivi"]["etat"], "echec");
    assert!(
        v["suivi"]["raison"].as_str().unwrap().contains("R0811"),
        "{v}"
    );
    e.apres(30).await;
    assert_eq!(essais(&e), 1);
    e.apres(30).await;
    assert_eq!(essais(&e), 2);
    e.apres(60).await;
    assert_eq!(essais(&e), 2, "deux minutes, cette fois");
    *e.env.images.refusal.lock().unwrap() = None;
    let v = e.apres(60).await;
    assert_eq!(v["suivi"]["etat"], "a-jour", "{v}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_outage_changes_nothing_and_is_shown() {
    let mut e = Essai::new(commit("a", valide(), &[config("a/x", "un", "1")])).await;
    e.apres(0).await;
    *e.distant.tete.lock().unwrap() = Err("le serveur ne répond pas".into());
    let v = e.apres(60).await;
    assert_eq!(v["suivi"]["etat"], "injoignable");
    assert_eq!(v["suivi"]["vu"]["commit"], "a".repeat(40));
    assert_eq!(e.valeur("un").await, "1");
    e.pousser(commit("a", valide(), &[config("a/x", "un", "1")]));
    assert_eq!(e.apres(60).await["suivi"]["etat"], "a-jour");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_password_in_the_repository_is_refused() {
    let s = "api = \"ruche/v1\"\nkind = \"secret\"\nname = \"mdp\"\nnamespace = \"a/x\"\n";
    let clair = format!("{s}valeur = \"motdepasse\"\n");
    let mut e = Essai::new(commit("a", valide(), &[clair])).await;
    let v = e.apres(0).await;
    let raison = v["suivi"]["raison"].as_str().unwrap();
    assert!(
        raison.contains("R1903") && !raison.contains("motdepasse"),
        "{raison}"
    );
    e.pousser(commit("b", valide(), &[format!("{s}generer = 32\n")]));
    let v = e.apres(60).await;
    assert_eq!(v["suivi"]["etat"], "a-jour", "{v}");
}

/// Un changement fait à la main est remis comme dans le dépôt, sans nouveau
/// commit, et se voit.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_change_made_by_hand_is_undone() {
    let secret = "api = \"ruche/v1\"\nkind = \"secret\"\nname = \"mdp\"\nnamespace = \"a/x\"\n";
    let f = [
        config("a/x", "un", "1"),
        config("a/x", "deux", "1"),
        format!("{secret}generer = 32\n"),
    ];
    let mut e = Essai::new(commit("a", valide(), &f)).await;
    assert_eq!(e.apres(0).await["suivi"]["etat"], "a-jour");
    let calme = e.apres(5).await;
    for _ in 0..30 {
        assert_eq!(e.apres(5).await, calme);
    }
    // Une valeur de secret donnée sur la machine n'est pas un écart.
    let valeur = json!({ "valeur": "autre" });
    let r = call(&e.c, "POST", "/v1/secrets/a/x/mdp/valeur", valeur).await;
    assert_eq!(r.0, 200, "{}", r.1);
    assert_eq!(e.apres(5).await, calme);
    let revision = e.env.state.read().revision();
    let ici = format!("{secret}valeur = \"autre\"\n");
    let un = config("a/x", "un", "2");
    for (nom, t) in [("mdp", &ici), ("un", &un)] {
        let (s, v) = apply(&e.c, "main.toml", t).await;
        assert_eq!((s, &v["code"]), (409, &json!("R0826")), "{nom}");
        assert!(
            v["aide"]
                .as_str()
                .unwrap()
                .contains("ruche depot pause maison")
        );
    }
    assert_eq!(e.env.state.read().revision(), revision);

    let (s, v) = call_prendre(&e.c, &un).await;
    assert_eq!(s, 200, "{v}");
    let (s, _) = call(&e.c, "DELETE", "/v1/objects/config/a/x/deux", Value::Null).await;
    assert_eq!(s, 200);
    let v = e.apres(5).await;
    assert_eq!(
        (e.valeur("un").await, e.valeur("deux").await),
        (json!("1"), json!("1"))
    );
    assert_eq!(v["suivi"]["etat"], "a-jour", "{v}");
    let objets = &v["suivi"]["objets"];
    assert_eq!(*objets, json!(["~ config/a/x/un", "+ config/a/x/deux"]));
    assert!(v["suivi"]["corrige"].is_u64());
    // Montré jusqu'au commit suivant, corrigé une seule fois.
    assert_eq!(e.apres(5).await, v);
    assert_eq!(e.apres(120).await["suivi"], v["suivi"]);
    assert_eq!(e.audit("ecart").len(), 1);
    // Repris au même endroit, il est de nouveau à ce dépôt : un commit le change.
    e.pousser(commit(
        "b",
        valide(),
        &[config("a/x", "un", "3"), f[1].clone(), f[2].clone()],
    ));
    let v = e.apres(60).await;
    assert_eq!(e.valeur("un").await, "3", "{v}");
    assert_eq!(v["suivi"]["corrige"], Value::Null);
}

/// Un accord ou une signature ne passe pas outre une pause.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pause_applies_nothing_and_corrects_nothing() {
    let mut e = Essai::new(commit("a", valide(), &[config("a/x", "un", "1")])).await;
    e.apres(0).await;
    let pause = "/v1/depots/maison/pause";
    let membre = ApiClient::new(&e.env.as_identity(member("a/x")).await);
    assert_eq!(call(&membre, "POST", pause, Value::Null).await.0, 403);
    assert_eq!(
        call(&e.c, "POST", "/v1/depots/autre/pause", Value::Null)
            .await
            .0,
        404
    );
    for _ in 0..2 {
        assert_eq!(call(&e.c, "POST", pause, Value::Null).await.0, 200);
    }
    assert_eq!(e.audit("pause").len(), 2, "refus et accord");
    assert_eq!(
        call_prendre(&e.c, &config("a/x", "un", "main")).await.0,
        200
    );
    let v = e.apres(5).await;
    assert_eq!(
        (v["suivi"]["etat"].clone(), e.valeur("un").await),
        (json!("a-jour"), json!("main"))
    );
    assert!(v["pause"]["par"].is_string(), "{v}");

    e.pousser(commit("b", valide(), &[config("a/x", "un", "2")]));
    let v = e.apres(60).await;
    assert_eq!(
        (v["suivi"]["etat"].clone(), e.valeur("un").await),
        (json!("attente"), json!("main"))
    );
    assert!(v["suivi"]["raison"].as_str().unwrap().contains("pause"));

    let reprendre = "/v1/depots/maison/reprendre";
    assert_eq!(call(&e.c, "POST", reprendre, Value::Null).await.0, 200);
    let v = e.apres(5).await;
    // Changé à la main pendant la pause, il est resté au dépôt.
    assert_eq!(v["pause"], Value::Null);
    assert_eq!(
        (v["suivi"]["etat"].clone(), e.valeur("un").await),
        (json!("a-jour"), json!("2")),
        "{v}"
    );
}

/// Un commit, même signé, n'ajoute, ne change et ne retire aucune
/// `[sauvegarde]` : seul un administrateur le fait.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_commit_changes_no_backup_section() {
    let sans = service_toml("a/x", "web");
    let avec = |dossiers: &str| format!("{sans}[sauvegarde]\nvers = [\"coffre\"]\n{dossiers}");
    let export = avec("export = [\"/bin/export\"]\n");
    let mut e = Essai::new(commit("a", valide(), std::slice::from_ref(&export))).await;
    let refuse = |v: &Value| {
        let raison = v["suivi"]["raison"].as_str().unwrap_or_default();
        assert!(raison.contains("ni retirer `[sauvegarde]`"), "{v}");
    };
    refuse(&e.apres(0).await);

    let disque = "api = \"ruche/v1\"\nkind = \"disque\"\nname = \"coffre\"\nnamespace = \"plateforme\"\ntype = \"vm\"\nmachine = \"a\"\ndossier = \"/mnt/d\"\nusage = \"sauvegarde\"\n";
    assert_eq!(apply(&e.c, "disque.toml", disque).await.0, 200);
    let (s, v) = apply(&e.c, "web.toml", &export).await;
    assert_eq!(s, 200, "{v}");
    e.pousser(commit("b", valide(), std::slice::from_ref(&sans)));
    refuse(&e.apres(3600).await);
    e.pousser(commit(
        "c",
        valide(),
        &[avec("export = [\"/bin/autre\"]\n")],
    ));
    refuse(&e.apres(3600).await);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_new_declaration_reads_the_commit_again() {
    let f = [config("a/x", "un", "1")];
    let mut e = Essai::new(commit("a", valide(), &f)).await;
    e.apres(0).await;
    assert_eq!(
        apply(&e.c, "d.toml", &depot("dossier = \"prod\"\n"))
            .await
            .0,
        200
    );
    e.pousser(commit("a", valide(), &[config("a/x", "un", "2")]));
    let v = e.apres(5).await;
    assert_eq!(v["suivi"]["etat"], "a-jour", "{v}");
    assert_eq!(e.valeur("un").await, "2");

    // Supprimé, il n'est plus lu ; ses objets restent.
    let chemin = "/v1/objects/depot/plateforme/maison";
    assert_eq!(call(&e.c, "DELETE", chemin, Value::Null).await.0, 200);
    let n = e.distant.lectures.lock().unwrap().len();
    e.s.tour(e.maintenant + Duration::from_secs(600)).await;
    assert_eq!(e.distant.lectures.lock().unwrap().len(), n);
    assert_eq!(e.valeur("un").await, "2");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_locked_machine_does_not_read() {
    let mut e = Essai::new(commit("a", valide(), &[])).await;
    e.s = Suiveur::new(e.env.context(admin(), true), e.distant.clone());
    let v = e.apres(0).await;
    assert_eq!(v["suivi"], Value::Null);
    assert!(e.distant.lectures.lock().unwrap().is_empty());
}

/// `ruche apply --prendre`.
async fn call_prendre(c: &ApiClient, texte: &str) -> (u16, Value) {
    let corps = Some(texte.as_bytes().to_vec());
    let r = c.request(
        "POST",
        "/v1/apply?prendre=1",
        corps,
        &[("x-ruche-file", "main.toml")],
    );
    let (s, b) = r.await.unwrap();
    (s, serde_json::from_slice(&b).unwrap_or_default())
}

/// Deux dépôts ne se reprennent pas un objet sans fin, et ce qui n'est plus dans
/// le dépôt est libre.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_object_of_another_repository_is_left_alone() {
    let f = [config("a/x", "un", "1"), config("a/x", "deux", "1")];
    let mut e = Essai::new(commit("a", valide(), &f)).await;
    e.apres(0).await;
    e.pousser(commit("b", valide(), &f[..1]));
    let v = e.apres(60).await;
    assert_eq!(v["suivi"]["en_trop"], json!(["config/a/x/deux"]), "{v}");
    let main = config("a/x", "deux", "2");
    assert_eq!(call_prendre(&e.c, &main).await.0, 200);
    let main = config("a/x", "deux", "3");
    assert_eq!(apply(&e.c, "main.toml", &main).await.0, 200, "libre");
    let v = e.apres(5).await;
    assert_eq!(v["suivi"]["en_trop"], json!([]), "{v}");
    assert_eq!(e.valeur("deux").await, "3");

    // `autre` est un dépôt déclaré, qui a pris `un`.
    let pris = json!({
        "nom": "autre", "prendre": true,
        "fichiers": [{ "nom": "un.toml", "texte": config("a/x", "un", "2") }],
    });
    let r = call(&e.c, "POST", "/v1/ensemble", pris).await;
    assert_eq!(r.0, 200, "{}", r.1);
    let autre = depot("").replace("\"maison\"", "\"autre\"");
    assert_eq!(apply(&e.c, "autre.toml", &autre).await.0, 200);
    let lu = ruche_config::load(std::path::Path::new("d"), &depot("")).unwrap();
    let suivi = |e: &Essai| {
        let s = e.env.state.read();
        ruche_state::depot::suivi(&s, &lu.object.key().name).unwrap()
    };
    e.apres(5).await;
    let s = suivi(&e);
    assert_eq!(s.etat, ruche_state::depot::Etat::Echec);
    assert!(s.raison.unwrap().contains("« autre »"));
}
