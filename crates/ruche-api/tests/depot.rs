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
        [(None, None), (a.clone(), a.clone()), (a.clone(), a)]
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
    e.pousser(commit("a", valide(), &[]));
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
