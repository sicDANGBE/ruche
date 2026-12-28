//! Première mise en route à distance : une machine installée avec
//! `ruche install --admin <clé>` n'a pas encore de clé maître. Elle n'accepte
//! que cette clé, pour une seule action, `ruche --sur <machine> init`.

use std::collections::HashMap;
use std::io;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use futures::future::BoxFuture;
use ruche_api::{Neuve, servir_neuve};
use ruche_cli::EcouteAdmin;
use ruche_core::{CleAdmin, Name};
use ruche_lien::{Identite, tls};
use ruche_proxy::accueil::{Attentes, accepter};
use serde_json::{Value, json};
use tokio::io::AsyncWriteExt;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Mutex, watch};
use tokio::task::JoinSet;
use tokio_rustls::TlsAcceptor;

use crate::acces::{self, BIENVENUE, POIGNEE, RELECTURE};
use crate::daemon::{self, CHECK_FILE, Premier};

/// Clé publique de la seule personne admise.
const FICHIER: &str = "premier-admin";
/// Où se prépare la machine tant que les parts ne sont pas rangées.
const ATELIER: &str = "neuf";
/// Dans l'atelier : les parts sont rangées, il ne reste qu'à déplacer.
const CONFIRME: &str = "confirme";

/// Clé attendue sur cette machine, si elle est neuve.
pub fn attendue(data: &Path) -> Option<CleAdmin> {
    std::fs::read_to_string(data.join(FICHIER))
        .ok()?
        .parse()
        .ok()
}

/// N'attend plus personne.
pub fn renoncer(data: &Path) -> Result<(), String> {
    if data.join(ATELIER).join(CONFIRME).exists() && !daemon::initialised(data) {
        return Err(
            "sa clé maître vient d'être créée depuis un poste : `sudo systemctl restart ruche` finit de la mettre en place"
                .into(),
        );
    }
    for r in [
        std::fs::remove_dir_all(data.join(ATELIER)),
        std::fs::remove_file(data.join(FICHIER)),
    ] {
        match r {
            Err(e) if e.kind() != io::ErrorKind::NotFound => {
                return Err(format!("{} : {e}", data.display()));
            }
            _ => {}
        }
    }
    Ok(())
}

/// Attend `cle` au prochain démarrage de Ruche.
pub fn attendre_cle(data: &Path, cle: &CleAdmin) -> Result<(), String> {
    renoncer(data)?;
    crate::install::put(&data.join(FICHIER), format!("{cle}\n").as_bytes(), 0o600)
}

#[derive(Debug)]
struct Seule(CleAdmin);

impl tls::Personnes for Seule {
    fn admise(&self, cle: &CleAdmin) -> bool {
        *cle == self.0
    }
}

struct Atelier {
    data: PathBuf,
    cle: CleAdmin,
    /// Création en cours, nommée par son jeton.
    jeton: Mutex<Option<String>>,
    fini: watch::Sender<bool>,
}

fn texte(e: impl std::fmt::Display) -> String {
    e.to_string()
}

fn synchroniser(p: &Path) -> io::Result<()> {
    std::fs::File::open(p)?.sync_all()
}

/// Déplace l'atelier à sa place. Reprend là où une coupure l'a laissé ;
/// l'empreinte de la clé maître passe en dernier, car elle dit que tout y est.
fn finir(data: &Path) -> io::Result<()> {
    let atelier = data.join(ATELIER);
    let mut noms: Vec<_> = std::fs::read_dir(&atelier)?
        .map(|e| Ok(e?.file_name()))
        .collect::<io::Result<_>>()?;
    noms.retain(|n| n != CONFIRME);
    noms.sort_by_key(|n| n == CHECK_FILE);
    // Rien ne s'écrase, et rien ne bouge si tout ne peut pas suivre.
    if let Some(n) = noms.iter().find(|n| data.join(n).exists()) {
        return Err(io::Error::other(format!(
            "{} existe déjà",
            data.join(n).display()
        )));
    }
    for n in noms {
        std::fs::rename(atelier.join(&n), data.join(&n))?;
        synchroniser(data)?;
    }
    std::fs::remove_file(data.join(FICHIER)).or_else(|e| match e.kind() {
        io::ErrorKind::NotFound => Ok(()),
        _ => Err(e),
    })?;
    std::fs::remove_dir_all(&atelier)
}

impl Atelier {
    /// Initialisée entre-temps sur place : son état passe avant.
    fn libre(&self) -> Result<(), String> {
        if daemon::initialised(&self.data) || self.data.join("state").exists() {
            return Err("cette machine vient d'être mise en route sur place : relancez-y `sudo systemctl restart ruche`".into());
        }
        Ok(())
    }
}

impl Neuve for Atelier {
    fn creer(&self, personne: Name) -> BoxFuture<'_, Result<Value, String>> {
        Box::pin(async move {
            let mut jeton = self.jeton.lock().await;
            if *self.fini.borrow() {
                return Err("cette machine a déjà sa clé maître".into());
            }
            self.libre()?;
            *jeton = None;
            let d = self.data.join(ATELIER);
            if d.exists() {
                std::fs::remove_dir_all(&d).map_err(texte)?;
            }
            std::fs::create_dir(&d).map_err(texte)?;
            let premier = Premier {
                personne,
                cle: self.cle,
            };
            let (parts, invitation) = daemon::create_for(&d, &premier).await?;
            let mut b = [0u8; 16];
            ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut b)
                .map_err(|_| "tirage impossible")?;
            let j = data_encoding::HEXLOWER.encode(&b);
            *jeton = Some(j.clone());
            Ok(json!({ "jeton": j, "parts": parts, "invitation": invitation }))
        })
    }

    fn confirmer(&self, recu: String) -> BoxFuture<'_, Result<bool, String>> {
        Box::pin(async move {
            let jeton = self.jeton.lock().await;
            if jeton.as_deref() != Some(recu.as_str()) {
                return Ok(false);
            }
            // Relancée après une réponse perdue : déjà fait.
            if !*self.fini.borrow() {
                self.libre()?;
                let d = self.data.join(ATELIER);
                let marque = || {
                    std::fs::write(d.join(CONFIRME), "")?;
                    synchroniser(&d.join(CONFIRME))?;
                    synchroniser(&d)
                };
                marque().map_err(texte)?;
                self.fini.send_replace(true);
            }
            Ok(true)
        })
    }
}

async fn recevoir(tcp: TcpStream, tls: TlsAcceptor, n: Arc<Atelier>) {
    let debut = tokio::time::Instant::now() + POIGNEE;
    let entree = async {
        let tcp = acces::trier(tcp).await?;
        let mut s = tls.accept(tcp).await.ok()?;
        s.write_all(BIENVENUE).await.ok()?;
        s.flush().await.ok()?;
        Some(s)
    };
    if let Ok(Some(s)) = tokio::time::timeout_at(debut, entree).await {
        servir_neuve(n, s).await;
    }
}

/// Sur une machine neuve, attend que sa clé maître soit créée à distance ; rend
/// la main aussitôt sur les autres.
pub async fn attendre(data: &Path, reglage: EcouteAdmin) -> Result<(), String> {
    let echec = |e: io::Error| format!("première mise en route : {e}");
    if data.join(ATELIER).join(CONFIRME).exists() && !daemon::initialised(data) {
        finir(data).map_err(echec)?;
    }
    if daemon::initialised(data) {
        return renoncer(data);
    }
    let Some(cle) = attendue(data) else {
        return Ok(());
    };
    if data.join("state").exists() {
        return Err(format!(
            "{} porte un état sans son fichier {CHECK_FILE} : ce n'est pas une machine neuve",
            data.display()
        ));
    }
    let moi = Identite::ouvrir(data).map_err(texte)?;
    let tls = tls::serveur_admin(&moi, Arc::new(Seule(cle))).map_err(texte)?;
    let tls = TlsAcceptor::from(tls);
    let atelier = Arc::new(Atelier {
        data: data.to_owned(),
        cle,
        jeton: Mutex::default(),
        fini: watch::Sender::new(false),
    });
    let attentes: Arc<Attentes> = Arc::default();
    let mut fini = atelier.fini.subscribe();
    let mut ecoutes: HashMap<SocketAddr, tokio::task::AbortHandle> = HashMap::new();
    let mut taches = JoinSet::new();
    eprintln!(
        "machine neuve : en attente de `ruche --sur <machine> init`, avec la clé {}",
        cle.empreinte()
    );
    while !*fini.borrow_and_update() {
        let cartes = acces::vues(reglage, acces::cartes().unwrap_or_default());
        let voulues = acces::voulues(reglage, &cartes);
        ecoutes.retain(|a, t| {
            voulues.contains(a) || {
                t.abort();
                false
            }
        });
        for a in voulues {
            if ecoutes.contains_key(&a) {
                continue;
            }
            let Ok(l) = TcpListener::bind(a).await else {
                continue;
            };
            let (tls, atelier, attentes) = (tls.clone(), atelier.clone(), attentes.clone());
            let t = taches.spawn(async move {
                let mut ouvertes = JoinSet::new();
                loop {
                    let (tcp, de) = accepter(&l).await;
                    while ouvertes.try_join_next().is_some() {}
                    let ip = de.ip().to_canonical();
                    let cartes = acces::vues(reglage, acces::cartes().unwrap_or_default());
                    if !acces::admise(ip, a.ip(), &cartes) {
                        continue;
                    }
                    if let Some(place) = attentes.entrer(ip, false) {
                        let _ = acces::garder_en_vie(&tcp);
                        let (tls, n) = (tls.clone(), atelier.clone());
                        ouvertes.spawn(async move {
                            let _place = place;
                            recevoir(tcp, tls, n).await;
                        });
                    }
                }
            });
            ecoutes.insert(a, t);
        }
        let _ = tokio::time::timeout(RELECTURE, fini.changed()).await;
    }
    // Le temps que la réponse parte.
    tokio::time::sleep(Duration::from_millis(300)).await;
    taches.shutdown().await;
    finir(data).map_err(echec)
}
