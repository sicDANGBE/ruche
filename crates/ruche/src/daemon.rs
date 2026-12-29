//! `ruche init` et `ruche server`.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use ruche_api::{ApiContext, FileTrail, Mfa, NoDebugger, NoOperator, TraceKeys, Trail, serve};
use ruche_audit::{AuditEntry, Outcome};
use ruche_config::{DroitSpec, Object, PersonneSpec, RightName};
use ruche_core::{CleAdmin, Name, NamespacePath};
use ruche_secrets::MasterCheck;
use ruche_state::{Command, Local, Options, StateNode};
use rustix::process::{DumpableBehavior, Resource, getrlimit, set_dumpable_behavior, setrlimit};
use tokio::signal::unix::{SignalKind, signal};

use crate::cluster::Cluster;
use crate::coffre::banc::Bancs;
use crate::coffre::hote::Machine;
use crate::coffre::machine::{Ici, Reglages};
use crate::coffre::mesure::{Mesureur, sonde_processus};
use crate::coffre::reprise::Notes;
use crate::coffre::service::{Coffre, Delais, Lanceur};
use crate::images::NodeImages;
use crate::keyring::{Keyring, PLATFORM, Trouve, init_keys};

pub const CHECK_FILE: &str = "master.check";

/// Droits du dossier de données : traversable (0711) pour que les uid des
/// conteneurs atteignent leur racine et leurs volumes, mais rien de listable ;
/// état, journal d'audit et empreinte de la clé réservés à root.
fn harden(data: &Path) -> Result<(), String> {
    let set = |p: &Path, mode: u32| {
        std::fs::set_permissions(p, std::fs::Permissions::from_mode(mode))
            .map_err(|e| format!("{} : {e}", p.display()))
    };
    let state = data.join("state");
    std::fs::create_dir_all(&state).map_err(|e| format!("{} : {e}", state.display()))?;
    set(data, 0o711)?;
    set(&state, 0o700)?;
    for f in [CHECK_FILE, "audit.log"] {
        let p = data.join(f);
        if p.exists() {
            set(&p, 0o600)?;
        }
    }
    Ok(())
}

/// Vrai si `data` porte un cluster.
pub fn initialised(data: &Path) -> bool {
    data.join(CHECK_FILE).exists()
}

/// Oublie un cluster neuf dont personne n'a gardé les parts.
pub fn forget_new(data: &Path) -> std::io::Result<()> {
    std::fs::remove_file(data.join(CHECK_FILE))?;
    std::fs::remove_file(data.join("audit.log"))?;
    std::fs::remove_dir_all(data.join("state"))
}

/// Première personne d'une machine mise en route à distance.
pub struct Premier {
    /// Son nom.
    pub personne: Name,
    /// Sa clé.
    pub cle: CleAdmin,
}

/// Crée l'état, la clé maître et la clé du namespace plateforme ; rend les
/// 3 parts.
pub async fn create(data: &Path) -> Result<Vec<String>, String> {
    creer(data, None).await.map(|(parts, _)| parts)
}

/// Comme [`create`], avec un premier administrateur ; rend aussi l'invitation
/// à inscrire son téléphone.
pub async fn create_for(data: &Path, p: &Premier) -> Result<(Vec<String>, String), String> {
    creer(data, Some(p)).await
}

/// Déclare le premier administrateur, sans compte sur la machine.
async fn declarer(state: &StateNode, p: &Premier) -> Result<String, String> {
    let nom = p.personne.clone();
    let plateforme: NamespacePath = PLATFORM.parse().map_err(|e| format!("{e}"))?;
    let objets = [
        Object::Personne(PersonneSpec {
            name: nom.clone(),
            namespace: plateforme.clone(),
            uid: None,
            node: None,
            cles: vec![p.cle],
            robot: false,
        }),
        Object::Droit(DroitSpec {
            name: nom.clone(),
            namespace: plateforme.clone(),
            person: nom.clone(),
            rights: vec![RightName::Admin],
            granted_by: Some("ruche install".into()),
            granted_at: Some(SystemTime::now()),
        }),
    ];
    for o in objets {
        let r = state.write(Command::Put(Box::new(o))).await;
        r.map_err(|e| e.to_string())?;
    }
    ruche_api::inviter_premier(state, &nom).await
}

async fn creer(data: &Path, premier: Option<&Premier>) -> Result<(Vec<String>, String), String> {
    if initialised(data) {
        return Err(format!(
            "{} est déjà initialisé : rien n'a été modifié",
            data.display()
        ));
    }
    harden(data)?;
    let state = StateNode::open(&data.join("state"), 1, Options::default())
        .await
        .map_err(|e| e.to_string())?;
    let (shares, check) = init_keys(&state).await?;
    let invitation = match premier {
        Some(p) => declarer(&state, p).await?,
        None => String::new(),
    };
    check
        .save(&data.join(CHECK_FILE))
        .map_err(|e| e.to_string())?;
    let state = Arc::new(state);
    let local = Local::ouvrir(data, &state.read()).map_err(|e| e.to_string())?;
    let trail = FileTrail::open(&data.join("audit.log"), state.clone(), Arc::new(local)).await?;
    trail
        .commit(AuditEntry {
            at: SystemTime::now(),
            actor: match premier {
                Some(p) => p.personne.to_string(),
                None => format!("uid:{}", nix::unistd::geteuid()),
            },
            action: "init".into(),
            target: PLATFORM.into(),
            outcome: Outcome::Ok,
            details: premier.map(|p| serde_json::json!({ "cle": p.cle.empreinte() })),
        })
        .await
        .map_err(|e| e.to_string())?;
    drop(trail);
    if let Ok(s) = Arc::try_unwrap(state) {
        s.shutdown().await;
    }
    harden(data)?;
    Ok((shares.iter().map(|s| s.to_text()).collect(), invitation))
}

/// `ruche init`
pub async fn init(data: &Path) -> Result<(), String> {
    let shares = create(data).await?;
    println!("✓ Ruche initialisé dans {}", data.display());
    println!();
    println!("Voici les 3 parts de la clé maître. 2 suffisent pour déverrouiller Ruche.");
    println!("Recopiez-les maintenant et rangez-les à 3 endroits différents : elles ne");
    println!("seront plus jamais affichées, et Ruche ne les écrit nulle part.");
    println!();
    for (i, s) in shares.iter().enumerate() {
        println!("  part {} : {}", i + 1, s);
    }
    println!();
    println!("Ensuite : `ruche server`, puis `ruche unlock` avec 2 parts.");
    Ok(())
}

/// Options de `ruche server`.
#[derive(Debug)]
pub struct ServerOptions {
    /// Dossier de données.
    pub data: PathBuf,
    /// Socket de l'API.
    pub socket: PathBuf,
    /// Lance conteneurs, réseau, DNS et proxy.
    pub containers: bool,
    /// Miroirs de registre `registre=url`.
    pub mirrors: Vec<String>,
    /// cgroup parent des conteneurs.
    pub cgroup: PathBuf,
    /// Port d'administration à distance.
    pub admin: ruche_cli::EcouteAdmin,
    /// Proxy et ACME.
    pub edge: crate::edge::EdgeOptions,
    /// Ce que systemd a gardé du Ruche précédent.
    pub reserve: Arc<ruche_reprise::Reserve>,
}

/// Groupe Unix dont les membres peuvent joindre l'API.
const API_GROUP: &str = "ruche";

/// Socket en 0600, ou en 0660 pour le groupe `gid` : l'API vérifie ensuite
/// l'uid de chaque appelant.
fn bind_socket(
    path: &Path,
    gid: Option<nix::unistd::Gid>,
) -> Result<tokio::net::UnixListener, String> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("{} : {e}", dir.display()))?;
    }
    if path.exists() {
        if std::os::unix::net::UnixStream::connect(path).is_ok() {
            return Err(format!("un démon Ruche répond déjà sur {}", path.display()));
        }
        std::fs::remove_file(path).map_err(|e| format!("{} : {e}", path.display()))?;
    }
    let l =
        tokio::net::UnixListener::bind(path).map_err(|e| format!("{} : {e}", path.display()))?;
    let mode = match gid {
        Some(g) => {
            std::os::unix::fs::chown(path, None, Some(g.as_raw())).map_err(|e| e.to_string())?;
            0o660
        }
        None => 0o600,
    };
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
        .map_err(|e| e.to_string())?;
    Ok(l)
}

/// `ruche server` : démarre dans l'ordre état → audit → secrets → (réseau,
/// DNS, proxy, réconciliateur) → API. Sur SIGTERM, s'arrête proprement en
/// laissant les conteneurs tourner.
pub async fn server(o: ServerOptions) -> Result<(), String> {
    // Un vidage mémoire écrirait la clé maître sur le disque.
    if let Err(e) = set_dumpable_behavior(DumpableBehavior::NotDumpable) {
        ruche_journal::warn!("vidages mémoire non interdits : {e}");
    }
    let r = match crate::premier::attendre(&o.data, o.admin).await {
        Ok(()) => run(o).await,
        Err(e) => Err(e),
    };
    if let Err(e) = &r {
        // Déjà rendu à l'appelant, qui l'affiche.
        ruche_journal::keep(ruche_journal::Level::Error, e);
    }
    r
}

/// Déverrouille avec la clé gardée par systemd, une fois l'audit écrit.
async fn reprendre(keyring: &Keyring, trail: &FileTrail) {
    let trouve = keyring.trouver();
    let (outcome, suite) = match &trouve {
        Trouve::Rien => return,
        Trouve::Refusee => (Outcome::Refus, "clé d'un autre état"),
        Trouve::Cle(r) if r.plantage().is_some() => (Outcome::Ok, "plantage"),
        Trouve::Cle(_) => (Outcome::Ok, "arrêt normal"),
    };
    let ecrit = trail
        .commit(AuditEntry {
            at: SystemTime::now(),
            actor: "ruche".into(),
            action: "reprise".into(),
            target: PLATFORM.into(),
            outcome,
            details: Some(serde_json::json!({
                "apres": suite,
                "version": env!("CARGO_PKG_VERSION"),
            })),
        })
        .await;
    match (trouve, ecrit) {
        (Trouve::Cle(_), Err(e)) => {
            ruche_journal::error!(
                "Ruche reste verrouillé, sa reprise n'a pas pu être tracée : {e}"
            );
        }
        (Trouve::Cle(r), Ok(_)) => {
            match r.plantage() {
                Some(n) => ruche_journal::warn!(
                    "Ruche a planté et revient déverrouillé (plantage n° {n} depuis `ruche unlock`)"
                ),
                None => ruche_journal::info!("Ruche revient déverrouillé"),
            }
            keyring.reprendre(r);
        }
        _ => ruche_journal::warn!("la clé gardée en réserve n'ouvre pas ces données : jetée"),
    }
}

async fn run(o: ServerOptions) -> Result<(), String> {
    let check = o.data.join(CHECK_FILE);
    MasterCheck::load(&check).map_err(|_| {
        format!(
            "{} n'est pas initialisé : lancez d'abord `ruche init --data {}`",
            o.data.display(),
            o.data.display()
        )
    })?;
    harden(&o.data)?;
    // Avant tout le reste : la raison d'un démarrage manqué doit y être.
    if let Err(e) = ruche_journal::open(&o.data) {
        ruche_journal::warn!("journal non gardé dans {} : {e}", o.data.display());
    }
    // La limite douce de systemd (1024) serait vite atteinte par des
    // connexions muettes sur le 443. Les conteneurs reçoivent la leur.
    let mut fichiers = getrlimit(Resource::Nofile);
    fichiers.current = fichiers.maximum;
    if let Err(e) = setrlimit(Resource::Nofile, fichiers) {
        ruche_journal::warn!("limite de fichiers ouverts inchangée : {e}");
    }
    ruche_journal::info!("démarrage de la version {}", env!("CARGO_PKG_VERSION"));
    if o.containers {
        // Les conteneurs dont le processus de garde meurt restent rattachés à Ruche.
        nix::sys::prctl::set_child_subreaper(true)
            .map_err(|e| format!("PR_SET_CHILD_SUBREAPER : {e}"))?;
    }
    let state = Arc::new(
        StateNode::open(&o.data.join("state"), 1, crate::cluster::options())
            .await
            .map_err(|e| e.to_string())?,
    );
    state
        .wait_applied(Duration::from_secs(30))
        .await
        .map_err(|e| e.to_string())?;
    let local = Arc::new(Local::ouvrir(&o.data, &state.read()).map_err(|e| e.to_string())?);
    crate::coffre::serveur::demarrage(&state, &local)?;
    let trail = FileTrail::open(&o.data.join("audit.log"), state.clone(), local.clone()).await?;
    let rattrapage = trail.clone();
    let rattrapage = tokio::spawn(async move { rattrapage.rattraper().await });
    let keyring = Keyring::new(state.clone(), check, o.reserve.clone());
    reprendre(&keyring, &trail).await;

    let images = NodeImages::open(
        &crate::driver::Paths::under(&o.data).images,
        &o.mirrors,
        state.clone(),
    )?;

    let audit: Arc<dyn Trail> = Arc::new(crate::trail::CopiedTrail::new(
        trail.clone(),
        state.clone(),
        crate::keyring::SecretReader(keyring.clone()),
    ));
    let cluster = Cluster::ouvrir(
        o.data.clone(),
        o.edge.https,
        state.clone(),
        local.clone(),
        audit.clone(),
    )
    .await?;

    // Avant de lancer un service : chacun doit trouver un volume entier.
    let bloques = {
        let volumes = crate::driver::Paths::under(&o.data).volumes;
        let avec_volumes = || crate::coffre::service::avec_volumes(&state.read());
        crate::coffre::reprise::reprendre(&Notes::new(local.clone()), &volumes, avec_volumes)
            .bloques
    };

    let port_admin = tokio::sync::watch::Sender::new(None);
    let admin_dehors = tokio::sync::watch::Sender::new(None);
    let noeuds = crate::acces::reunir(
        cluster.entree(),
        admin_dehors.subscribe(),
        o.edge.https.port(),
    );
    let mut subsystems = None;
    let mut machines = None;
    if o.containers {
        subsystems = Some(
            crate::node::start(
                &o,
                state.clone(),
                local.clone(),
                keyring.clone(),
                images.clone(),
                (
                    &cluster,
                    crate::node::Administration {
                        port: port_admin.subscribe(),
                        noeuds,
                    },
                ),
                bloques,
            )
            .await?,
        );
    } else if let Ok(amonts) = std::env::var(crate::node::AMONTS) {
        let essai =
            crate::node::entree_seule(&o, &amonts, &state, &keyring, &cluster, noeuds, &local)?;
        machines = Some(tokio::spawn(essai));
    } else {
        machines = Some(tokio::spawn(crate::cluster::ecouter_seul(
            o.edge.https,
            noeuds,
            cluster.port(),
        )));
    }

    let bancs = Bancs {
        dossier: o.data.join("reprises"),
        cgroup: o.cgroup.clone(),
        secrets: crate::keyring::SecretReader(keyring.clone()),
    };
    if let Some(n) = &subsystems {
        bancs.balayer(&n.driver).await;
    }
    let coffre = Coffre::new(
        state.clone(),
        keyring.clone(),
        Ici {
            data: o.data.clone(),
            local: local.clone(),
            images: images.store.clone(),
            audit: trail.clone(),
            reglages: Reglages {
                https: o.edge.https.to_string(),
                http: o.edge.http.to_string(),
                miroirs: o.mirrors.clone(),
                acme_annuaire: o.edge.acme_directory.clone(),
                acme_contact: o.edge.acme_contact.clone(),
                acme_racine: None,
                cgroup: o.cgroup.display().to_string(),
                admin: o.admin.to_string(),
            },
            acme_racine: o.edge.acme_roots.clone(),
        },
        Box::new(Machine {
            volumes: crate::driver::Paths::under(&o.data).volumes,
            keyring: keyring.clone(),
            local: local.clone(),
            conteneurs: (subsystems.as_ref()).map(|n| (n.driver.clone(), n.operator.clone())),
            bancs,
        }),
        Lanceur::Processus {
            programme: std::env::current_exe().map_err(|e| e.to_string())?,
            cgroup: o.containers.then(|| o.cgroup.clone()),
        },
        Delais::default(),
    );
    if o.containers {
        ruche_runtime::coffre::Enclos::balayer(&o.cgroup).await;
    }
    // Les faibles : chacun tient l'autre.
    let route: std::sync::Weak<crate::cluster::Cluster> = Arc::downgrade(&cluster);
    coffre.relier(route);
    let receveur: std::sync::Weak<Coffre> = Arc::downgrade(&coffre);
    let suivi = receveur.clone();
    crate::sante::ronde::suivre_les_copies(Box::new(move || {
        suivi.upgrade().map_or(vec![], |c| c.soucis())
    }));
    cluster.confier_copies(receveur);

    let disques = Arc::new(Mesureur::new(
        state.clone(),
        o.data.clone(),
        sonde_processus(
            std::env::current_exe().map_err(|e| e.to_string())?,
            Arc::downgrade(&coffre),
        ),
    ));
    let mesures = tokio::spawn({
        let disques = disques.clone();
        async move { disques.tourner().await }
    });
    let gardes = tokio::spawn({
        let coffre = Arc::downgrade(&coffre);
        async move {
            // Compté ici, et non d'après l'heure : elle peut sauter.
            let mut vu = Instant::now();
            while let Some(c) = coffre.upgrade() {
                let maintenant = Instant::now();
                c.balayer_gardes(maintenant - vu).await;
                let caches = c.clone();
                let _ = tokio::task::spawn_blocking(move || caches.balayer_caches()).await;
                vu = maintenant;
                drop(c);
                tokio::time::sleep(Duration::from_secs(3600)).await;
            }
        }
    });
    let horaire = tokio::spawn({
        let (coffre, audit) = (coffre.clone(), audit.clone());
        async move {
            let horloge = crate::coffre::horaire::Systeme::new();
            coffre.suivre_l_horaire(&horloge, &*audit).await;
        }
    });
    let essais = tokio::spawn({
        let (coffre, audit) = (coffre.clone(), audit.clone());
        async move {
            let horloge = crate::coffre::horaire::Systeme::new();
            coffre.suivre_les_essais(&horloge, &*audit).await;
        }
    });
    let relecture = tokio::spawn({
        let coffre = coffre.clone();
        async move {
            let horloge = crate::coffre::horaire::Systeme::new();
            coffre.relire_la_nuit(&horloge).await;
        }
    });
    let operator: Arc<dyn ruche_api::Operator> = match &subsystems {
        Some(n) => n.operator.clone(),
        None => match std::env::var(crate::node::AMONTS) {
            Ok(amonts) => Arc::new(crate::node::OperateurEssai(
                o.data.clone(),
                amonts,
                state.clone(),
            )),
            Err(_) => Arc::new(NoOperator),
        },
    };
    cluster.exploiter(operator.clone(), keyring.clone(), o.socket.clone());

    let listener = bind_socket(
        &o.socket,
        nix::unistd::Group::from_name(API_GROUP)
            .ok()
            .flatten()
            .map(|g| g.gid),
    )?;
    let ctx = ApiContext {
        state: state.clone(),
        audit,
        acces: ruche_api::Acces::avec_exterieur(
            o.data.join("admin-exterieur"),
            o.admin != ruche_cli::EcouteAdmin::Non,
        ),
        noeuds: cluster.clone(),
        mfa: Mfa::new(state.clone(), keyring.clone()),
        keys: TraceKeys::new(state.clone(), keyring.clone()),
        debugger: match &subsystems {
            Some(n) => n.debugger.clone(),
            None => Arc::new(NoDebugger),
        },
        sauvegardes: coffre.clone(),
        copies: Arc::default(),
        disques,
        images: Arc::new(images),
        journal: o.data.clone(),
        operator,
        sessions: Arc::default(),
        refusals: Arc::default(),
        sealer: keyring.clone(),
        resolve: {
            let own = nix::unistd::geteuid().as_raw();
            let state = state.clone();
            Arc::new(move |uid, _gid| {
                let etat = state.read();
                crate::people::identity(&etat, uid, own, &state.placement(&etat))
            })
        },
        validate: Arc::new(crate::routes::check),
    };
    let distant = tokio::spawn(crate::acces::ecouter(
        o.admin,
        o.data.clone(),
        ctx.clone(),
        Arc::downgrade(&cluster),
        crate::acces::Ouvert {
            port: port_admin,
            dehors: admin_dehors,
        },
    ));
    let depots = crate::depot::lancer(&o.data, keyring.clone(), ctx.clone());
    let mut api = tokio::spawn(serve(listener, ctx));
    ruche_journal::info!("prêt (API sur {})", o.socket.display());
    if ruche_api::Sealer::is_locked(&*keyring) {
        ruche_journal::warn!(
            "Ruche est verrouillé : les services en marche continuent, les autres attendent `ruche unlock`"
        );
    }

    if o.containers || std::env::var_os(crate::sante::ronde::ESSAI).is_some() {
        crate::sante::alerte::Alerte::ouvrir(&o.data);
        crate::sante::ronde::lancer(&o.data, &o.socket);
    }

    let mut term = signal(SignalKind::terminate()).map_err(|e| e.to_string())?;
    let mut int = signal(SignalKind::interrupt()).map_err(|e| e.to_string())?;
    tokio::select! {
        _ = term.recv() => {},
        _ = int.recv() => {},
        r = &mut api => return Err(format!("l'API s'est arrêtée : {r:?}")),
    }
    ruche_journal::info!("arrêt (les conteneurs continuent de tourner)");
    keyring.cloturer();
    cluster.passer_la_main().await;
    distant.abort();
    depots.abort();
    if let Some(m) = machines {
        m.abort();
    }
    // Avant la boucle : elle relance les services arrêtés pour leur copie.
    coffre.arreter().await;
    mesures.abort();
    gardes.abort();
    horaire.abort();
    essais.abort();
    relecture.abort();
    if let Some(s) = subsystems {
        s.stop().await;
    }
    // Après l'entrée : des visiteurs y passent d'une machine à l'autre.
    cluster.arreter();
    api.abort();
    rattrapage.abort();
    let _ = std::fs::remove_file(&o.socket);
    // Dans un cluster qui ne répond plus, la copie locale suffit.
    let _ = tokio::time::timeout(Duration::from_secs(1), trail.checkpoint()).await;
    drop((keyring, trail, cluster, coffre));
    // Laisse les tâches relâcher l'état, puis le ferme proprement. Une commande
    // encore ouverte peut le retenir : les visiteurs, eux, attendent déjà.
    let mut state = state;
    for _ in 0..30 {
        match Arc::try_unwrap(state) {
            Ok(s) => {
                s.shutdown().await;
                return Ok(());
            }
            Err(s) => state = s,
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::MetadataExt;

    #[tokio::test]
    async fn socket_opens_to_the_group_only_if_it_exists() {
        let d = tempfile::tempdir().unwrap();
        for (gid, mode) in [(None, 0o600), (Some(nix::unistd::getegid()), 0o660)] {
            let p = d.path().join("s.sock");
            let l = bind_socket(&p, gid).unwrap();
            let m = std::fs::metadata(&p).unwrap();
            assert_eq!(m.mode() & 0o777, mode);
            if let Some(g) = gid {
                assert_eq!(m.gid(), g.as_raw());
            }
            drop(l);
        }
    }
}
