//! Ce qu'une équipe promet, et ce qu'un changement fait dépasser.
use std::path::Path;

use ruche_config::{Object, load};
use ruche_core::NamespacePath;
use ruche_state::quota::{Compte, Depassement, Ressource, compter, controler, sous_quota};
use ruche_state::{Bus, Command, Store};

const MI: u64 = 1 << 20;
const GI: u64 = 1 << 30;

fn objet(kind: &str, ns: &str, nom: &str, suite: &str) -> Object {
    let src = format!(
        "api = \"ruche/v1\"\nkind = \"{kind}\"\nname = \"{nom}\"\nnamespace = \"{ns}\"\n{suite}"
    );
    load(Path::new("t.toml"), &src)
        .unwrap_or_else(|e| panic!("{src}\n{e:?}"))
        .object
}

fn equipe(nom: &str, quota: &str) -> Object {
    objet("namespace", "plateforme", nom, quota)
}

fn projet(equipe: &str, nom: &str, quota: &str) -> Object {
    objet("namespace", equipe, nom, quota)
}

fn image(n: u8) -> String {
    format!("docker.io/x/y@sha256:{}", n.to_string().repeat(64))
}

fn service(ns: &str, nom: &str, memoire: &str, tete: &str, queue: &str) -> Object {
    let suite = format!(
        "{tete}image = {{ ref = \"{}\" }}\nresources = {{ cpu = \"1\", memory = \"{memoire}\" }}\nprobe = {{ tcp = true, port = 80 }}\n{queue}",
        image(0)
    );
    objet("service", ns, nom, &suite)
}

fn simple(ns: &str, nom: &str, memoire: &str) -> Object {
    service(ns, nom, memoire, "", "")
}

fn tache(ns: &str, nom: &str, memoire: &str) -> Object {
    let suite = format!(
        "horaire = {{ toutes_les = \"1h\" }}\nimage = {{ ref = \"{}\" }}\nresources = {{ cpu = \"1\", memory = \"{memoire}\" }}\n",
        image(0)
    );
    objet("tache", ns, nom, &suite)
}

fn ns(s: &str) -> NamespacePath {
    s.parse().unwrap()
}

fn poser(s: &Store, objets: &[Object]) -> Store {
    let mut s = s.copie();
    for o in objets {
        s.essayer(Command::Put(Box::new(o.clone())));
    }
    s
}

fn etat(objets: &[Object]) -> Store {
    poser(&Store::new(Bus::new(1)), objets)
}

/// Ce que l'envoi de `o` fait dépasser.
fn envoi(s: &Store, o: Object) -> Vec<Depassement> {
    controler(s, &poser(s, &[o]))
}

#[test]
fn copies_side_containers_and_tasks_count() {
    let ajoute = format!(
        "[containers.proxy]\nimage = \"{}\"\ncpu = \"1\"\nmemory = \"64Mi\"\n",
        image(1)
    );
    let s = etat(&[service("b/site", "web", "256Mi", "copies = 3\n", &ajoute)]);
    assert_eq!(compter(&s, &ns("b")).memoire, 960 * MI);
    let s = poser(&s, &[tache("b/site", "nuit", "40Mi")]);
    assert_eq!(compter(&s, &ns("b")).memoire, 1000 * MI);
}

#[test]
fn stopped_services_free_their_memory() {
    let mut s = etat(&[
        simple("b/site", "web", "1Gi"),
        simple("b/site", "api", "2Gi"),
    ]);
    let (site, web) = (ns("b/site"), "web".parse().unwrap());
    s.apply(Command::stop(&site, &web, "x"));
    assert_eq!(compter(&s, &ns("b")).memoire, 2 * GI);
    s.apply(Command::start(&site, &web));
    assert_eq!(compter(&s, &ns("b")).memoire, 3 * GI);
}

#[test]
fn only_what_is_inside_counts() {
    let s = etat(&[
        equipe("b", ""),
        projet("b", "un", ""),
        projet("b", "deux", ""),
        equipe("bb", ""),
        projet("bb", "un", ""),
        simple("b", "web", "1Gi"),
        simple("b/un", "web", "1Gi"),
        simple("bb/un", "web", "1Gi"),
    ]);
    let attendu = Compte {
        memoire: 2 * GI,
        projets: 2,
        ports: 0,
    };
    assert_eq!(compter(&s, &ns("b")), attendu);
    assert_eq!(compter(&s, &ns("b/un")).memoire, GI);
    assert_eq!(compter(&s, &ns("b/un")).projets, 0);
}

#[test]
fn team_total_covers_its_projects() {
    let s = etat(&[
        equipe("b", "quota = { memory = \"3Gi\" }\n"),
        projet("b", "un", "quota = { memory = \"2Gi\" }\n"),
        projet("b", "deux", "quota = { memory = \"2Gi\" }\n"),
        simple("b/un", "web", "2Gi"),
    ]);
    let d = envoi(&s, simple("b/deux", "web", "2Gi"));
    let attendu = Depassement {
        ns: ns("b"),
        ressource: Ressource::Memoire,
        accorde: 3 * GI,
        avant: 2 * GI,
        apres: 4 * GI,
    };
    assert_eq!(d, [attendu]);
    assert!(envoi(&s, simple("b/deux", "web", "1Gi")).is_empty());
    let d = envoi(&s, simple("b/un", "api", "1Gi"));
    assert_eq!(d.len(), 1, "le projet seul dépasse : {d:?}");
    assert_eq!(d[0].ns, ns("b/un"));
}

#[test]
fn only_growth_is_refused() {
    let s = etat(&[
        equipe("b", "quota = { memory = \"8Gi\" }\n"),
        simple("b/site", "web", "10Gi"),
    ]);
    let mut autre_image = simple("b/site", "web", "10Gi");
    if let Object::Service(x) = &mut autre_image {
        x.image.reference = image(1);
    }
    assert!(envoi(&s, autre_image).is_empty());
    assert!(envoi(&s, simple("b/site", "web", "9Gi")).is_empty());
    assert_eq!(envoi(&s, simple("b/site", "web", "11Gi")).len(), 1);
}

#[test]
fn raising_the_quota_in_the_same_batch_counts() {
    let s = etat(&[equipe("b", "quota = { memory = \"1Gi\" }\n")]);
    let service = simple("b/site", "web", "2Gi");
    assert_eq!(envoi(&s, service.clone()).len(), 1);
    let apres = poser(
        &s,
        &[equipe("b", "quota = { memory = \"2Gi\" }\n"), service],
    );
    assert!(controler(&s, &apres).is_empty());
}

#[test]
fn lowering_the_quota_is_accepted() {
    let s = etat(&[equipe("b", ""), simple("b/site", "web", "2Gi")]);
    assert!(envoi(&s, equipe("b", "quota = { memory = \"1Gi\" }\n")).is_empty());
}

#[test]
fn another_team_is_never_blamed() {
    let s = etat(&[
        equipe("b", "quota = { memory = \"1Gi\" }\n"),
        simple("b/site", "web", "2Gi"),
        equipe("c", ""),
    ]);
    assert!(envoi(&s, simple("c/site", "web", "9Gi")).is_empty());
}

#[test]
fn projects_of_a_team_are_limited() {
    let s = etat(&[
        equipe("b", "quota = { projets = 1 }\n"),
        projet("b", "un", ""),
    ]);
    assert!(envoi(&s, projet("b", "un", "registres = [\"ghcr.io\"]\n")).is_empty());
    let d = envoi(&s, projet("b", "deux", ""));
    assert_eq!(d[0].ressource, Ressource::Projets);
    assert_eq!((d[0].accorde, d[0].avant, d[0].apres), (1, 1, 2));
}

#[test]
fn sums_do_not_overflow() {
    let enorme = |n: &str| service("b/site", n, "16384Ti", "copies = 20\n", "");
    let s = etat(&[enorme("un"), enorme("deux")]);
    assert!(compter(&s, &ns("b")).memoire >= 20 * (16384 << 40));
}

#[test]
fn quota_of_the_team_reaches_its_projects() {
    let s = etat(&[
        equipe("b", "quota = { memory = \"1Gi\" }\n"),
        projet("b", "site", ""),
        equipe("c", ""),
        projet("c", "site", "quota = { memory = \"1Gi\" }\n"),
    ]);
    for (n, attendu) in [
        ("b", true),
        ("b/site", true),
        ("c", false),
        ("c/site", true),
    ] {
        assert_eq!(sous_quota(&s, &ns(n)), attendu, "{n}");
    }
}

fn porte(ns: &str, nom: &str) -> Object {
    let suite = "[ecoute]\ntype = \"tls\"\nhote = \"pg.example.org\"\n[vers]\nservice = \"web\"\nport = 5432\n";
    objet("porte", ns, nom, suite)
}

/// `ns ressource accordé avant après` de chaque dépassement.
fn ports(d: &[Depassement]) -> Vec<String> {
    assert!(d.iter().all(|d| d.ressource == Ressource::Ports), "{d:?}");
    let un = |d: &Depassement| format!("{} {} {} {}", d.ns, d.accorde, d.avant, d.apres);
    d.iter().map(un).collect()
}

#[test]
fn team_ports_are_shared_by_its_projects() {
    let deux = "ports_tcp = 2\n";
    let s = etat(&[
        equipe("b", deux),
        projet("b", "un", deux),
        projet("b", "trois", "ports_tcp = 1\n"),
        porte("b/un", "pg"),
        porte("b/trois", "pg"),
    ]);
    assert_eq!(ports(&envoi(&s, porte("b/un", "mq"))), ["b 2 2 3"]);
    let d = envoi(&s, porte("b/trois", "mq"));
    assert_eq!(ports(&d), ["b 2 2 3", "b/trois 1 1 2"]);
    // Rendu par un projet, le port sert à l'autre.
    let mut libre = s.copie();
    libre.essayer(Command::Delete(porte("b/trois", "pg").key()));
    assert!(envoi(&libre, porte("b/un", "mq")).is_empty());
}

#[test]
fn an_existing_porte_can_be_sent_again_over_quota() {
    let s = etat(&[
        equipe("b", "ports_tcp = 0\n"),
        projet("b", "un", ""),
        porte("b/un", "pg"),
    ]);
    assert!(envoi(&s, porte("b/un", "pg")).is_empty());
    assert_eq!(ports(&envoi(&s, porte("b/un", "mq"))).len(), 2);
}

#[test]
fn a_project_that_is_not_declared_has_no_port() {
    let s = etat(&[equipe("b", "ports_tcp = 2\n")]);
    assert_eq!(ports(&envoi(&s, porte("b/un", "pg"))), ["b/un 0 0 1"]);
    // Et une porte `https` n'en prend pas.
    let https = "[ecoute]\ntype = \"https\"\nhote = \"a.example.org\"\nchemin = \"/\"\n[vers]\nservice = \"web\"\nport = 80\n";
    assert!(envoi(&s, objet("porte", "b/un", "www", https)).is_empty());
}

#[test]
fn a_project_counts_even_when_not_declared() {
    let s = etat(&[
        equipe("b", "[quota]\nprojets = 2\n"),
        projet("b", "un", ""),
        simple("b/un", "web", "64Mi"),
        simple("b", "socle", "64Mi"),
        simple("b/deux", "web", "64Mi"),
    ]);
    assert_eq!(compter(&s, &ns("b")).projets, 2);
    let trop = envoi(&s, simple("b/trois", "web", "64Mi"));
    assert_eq!(trop.len(), 1, "{trop:?}");
    assert_eq!((trop[0].ressource, trop[0].apres), (Ressource::Projets, 3));
    // Le déclarer après coup, ou y ajouter un service, n'en crée pas un autre.
    assert!(envoi(&s, projet("b", "deux", "")).is_empty());
    assert!(envoi(&s, simple("b/deux", "api", "64Mi")).is_empty());
}

/// Sans maître, une machine arrête et relance ses services sans le dire aux
/// autres : `ruche start` compte alors ces ordres-là.
#[test]
fn orders_kept_on_this_machine_count_for_a_start() {
    let nom = |n: &str| n.parse().unwrap();
    let mut s = etat(&[
        equipe("b", "[quota]\nmemory = \"2Gi\"\n"),
        simple("b", "web", "2Gi"),
        simple("b", "api", "2Gi"),
    ]);
    s.essayer(Command::stop(&ns("b"), &nom("web"), "x"));
    s.essayer(Command::stop(&ns("b"), &nom("api"), "x"));
    let relance = |s: &Store, n: &str| {
        let avant = s.avec_arrets_ici();
        let mut apres = avant.copie();
        apres.essayer(Command::start(&ns("b"), &nom(n)));
        controler(&avant, &apres).len()
    };
    let ici = |s: &mut Store, ordres: &[Command]| {
        let ordres = ordres.iter().map(|c| match c {
            Command::PutBlob { key, value } => {
                (key.clone(), String::from_utf8(value.clone()).unwrap())
            }
            _ => unreachable!(),
        });
        s.arrets_ici(ordres.collect());
    };
    assert_eq!(relance(&s, "web"), 0);
    let web = Command::start(&ns("b"), &nom("web"));
    ici(&mut s, std::slice::from_ref(&web));
    assert_eq!(relance(&s, "api"), 1);
    // Relancé puis arrêté ici : la place est de nouveau libre.
    s.essayer(web);
    ici(&mut s, &[Command::stop(&ns("b"), &nom("web"), "x")]);
    assert_eq!(relance(&s, "api"), 0);
}
