//! `ruche restaurer --machine` : montre la copie, demande l'accord, arrête Ruche, pose
//! l'état, relance Ruche, et suit le retour des services.
//!
//! Les parts ne sortent de ce processus que vers `/v1/unlock`.

use std::collections::BTreeMap;
use std::io::IsTerminal;
use std::path::Path;
use std::process::ExitCode;
use std::time::Duration;

use futures::StreamExt;
use ruche_api::ApiClient;
use ruche_cli::printable;
use ruche_config::{ImageRef, ServiceSpec};
use ruche_image::{ImageError, LOCAL};
use ruche_lien::Identite;
use ruche_secrets::Share;
use serde_json::{Value, json};

use super::super::Echec;
use super::super::etat::secondes;
use super::super::s3::{CheminS3, CleS3};
use super::super::service::Lanceur;
use super::choix::lire;
use super::suite::a_garder;
use super::{
    Avancement, Contenu, Demande, Depot, Endroit, Etape, Place, Reglages, Volumes, abandonnee,
    ailleurs, cluster_refuse, court, d_un_cluster, deja_servi, encore_la, lointain, nom, registre,
    services, trouver, vivantes,
};
use crate::install;
use crate::keyring;

/// Images demandées à la fois à leur registre, et patience pour chacune.
const DEMANDES: usize = 8;
const REGISTRE: Duration = Duration::from_secs(20);

/// Options de la commande.
#[derive(Debug)]
pub struct Options<'a> {
    /// Dossier du disque, ou du dépôt ; ou l'adresse d'un export NFS ou d'un stockage S3.
    pub depuis: Option<&'a str>,
    /// Région de ce stockage.
    pub region: Option<&'a str>,
    /// Il est sur le réseau local.
    pub reseau_local: bool,
    /// Fichier où est sa clé d'accès ; sinon, elle est demandée.
    pub cle_s3: Option<&'a Path>,
    /// Copie de l'état ; la dernière sinon.
    pub copie: Option<&'a str>,
    /// Aucune autre machine du cluster ne reviendra.
    pub cluster_perdu: bool,
    /// Laisser une restauration commencée, et rendre l'ancien serveur à lui-même.
    pub abandonner: bool,
    /// Données de ce serveur.
    pub data: &'a Path,
    /// Son démon.
    pub socket: &'a Path,
}

/// Pourquoi la commande s'arrête.
enum Arret {
    Echec(Echec),
    Texte(String),
    /// La personne a renoncé.
    Renonce,
    /// De même, au milieu d'une restauration commencée.
    Suspendu,
}

impl From<Echec> for Arret {
    fn from(e: Echec) -> Self {
        Arret::Echec(e)
    }
}

impl From<String> for Arret {
    fn from(e: String) -> Self {
        Arret::Texte(e)
    }
}

/// Comme [`printable`], ligne par ligne : qui a écrit la copie ne commande pas ce terminal.
fn lignes(t: &str) -> String {
    let t: Vec<String> = t.lines().map(printable).collect();
    t.join("\n")
}

fn dire(e: &Echec) -> ExitCode {
    let v = json!({ "code": e.code, "erreur": e.complet(), "aide": e.aide() });
    ruche_cli::refused(&v)
}

/// `ruche restaurer --machine`
pub async fn commande(o: Options<'_>) -> ExitCode {
    match mener(&o).await {
        Ok(code) => code,
        Err(Arret::Echec(e)) => dire(&e),
        Err(Arret::Texte(t)) => {
            eprintln!("erreur : {}", lignes(&t));
            ExitCode::FAILURE
        }
        Err(a @ (Arret::Renonce | Arret::Suspendu)) => {
            eprintln!(
                "\n{}",
                match a {
                    Arret::Suspendu =>
                        "La restauration reste où elle en était : relancez la même commande pour la finir.",
                    _ => "Rien n'a changé.",
                }
            );
            // Sans attendre le fil qui lit encore l'entrée.
            std::process::exit(130);
        }
    }
}

/// Ce que le démon dit de ce serveur ; `None` s'il ne tourne pas.
async fn voir(api: &ApiClient) -> Result<Option<Value>, Arret> {
    let r = api.request("GET", "/v1/restaurer-machine", None, &[]);
    let r = tokio::time::timeout(Duration::from_secs(10), r).await;
    let r = r.map_err(|_| Arret::Texte("Ruche ne répond pas".into()))?;
    let Ok((status, b)) = r else {
        return Ok(None);
    };
    let v: Value = serde_json::from_slice(&b).unwrap_or_default();
    match status {
        200 => Ok(Some(v)),
        404 => Err(Arret::Texte(
            "le Ruche qui tourne est plus vieux que cette commande : `sudo ruche install` d'abord"
                .into(),
        )),
        _ => Err(Arret::Texte(
            v["erreur"].as_str().unwrap_or("refusé").to_owned(),
        )),
    }
}

/// 2 parts, telles que tapées et vérifiées.
struct Parts {
    textes: Vec<String>,
    lues: Vec<Share>,
}

async fn demander_parts(de_qui: &str) -> Result<Parts, Arret> {
    let quoi = format!("Collez 2 parts de la clé maître de {de_qui}, une par ligne");
    let textes = ruche_cli::read_shares(&quoi, false).await;
    let textes = textes.ok_or(Arret::Renonce)?;
    let lues = keyring::parse(&textes).map_err(|e| Echec::new("R1401", e))?;
    Ok(Parts { textes, lues })
}

fn lanceur() -> Result<Lanceur, Arret> {
    let programme = std::env::current_exe().map_err(|e| e.to_string())?;
    Ok(Lanceur::Processus {
        programme,
        cgroup: None,
    })
}

/// Demande les parts jusqu'à ce qu'elles ouvrent la copie.
async fn ouvrir(
    lanceur: &Lanceur,
    depots: &[Depot],
    copie: Option<&str>,
    de_qui: &str,
) -> Result<(Contenu, Parts), Arret> {
    loop {
        let lu = async {
            let parts = demander_parts(de_qui).await?;
            eprintln!("Lecture de la copie…");
            let c = lire(lanceur, depots, &parts.lues, copie).await?;
            Ok((c, parts))
        };
        match lu.await {
            Err(Arret::Echec(e)) if e.code == "R1401" && std::io::stdin().is_terminal() => {
                dire(&e);
            }
            r => return r,
        }
    }
}

/// Les données de ce serveur, Ruche arrêté. Un démon que systemd relance sans cesse les
/// tient par moments.
async fn place(o: &Options<'_>, systemd: bool) -> Result<Place, Arret> {
    match Place::ouvrir(o.data).await {
        Err(_) if systemd => {
            install::arreter()?;
            Ok(Place::ouvrir(o.data).await?)
        }
        r => Ok(r?),
    }
}

/// Ce qui suit l'arrêt de Ruche : un échec le laisse arrêté, il faut le dire.
fn reste_arrete(systemd: bool) {
    let comment = match systemd {
        true => "`sudo systemctl start ruche`",
        false => "`ruche server`",
    };
    eprintln!("⚠ Ruche est arrêté : une fois la cause corrigée, {comment} le relance.");
}

/// Redémarre le Ruche d'avant. L'arrêt lui a fait oublier sa clé.
async fn relancer(api: &ApiClient, systemd: bool) -> Result<(), Arret> {
    let fait = install::demarrer(api).await;
    fait.inspect_err(|_| reste_arrete(systemd))?;
    if install::locked(api).await == Some(true) {
        eprintln!("⚠ Ruche est reparti verrouillé : lancez `ruche unlock`.");
    }
    Ok(())
}

async fn mener(o: &Options<'_>) -> Result<ExitCode, Arret> {
    install::need_root("restaurer --machine")?;
    if !crate::daemon::initialised(o.data) {
        // `ruche install` seul continuerait d'attendre le poste.
        if crate::premier::attendue(o.data).is_some() {
            return Err(Arret::Texte(
                "cette machine attend sa clé maître : créez-la depuis votre poste, avec `ruche --sur <machine> init`, puis relancez ici"
                    .into(),
            ));
        }
        return Err(Arret::Texte(
            "Ruche n'est pas installé ici : `sudo ruche install` d'abord, puis relancez".into(),
        ));
    }
    let api = ApiClient::new(o.socket);
    let systemd = install::par_systemd(o.data)?;
    let vu = voir(&api).await?;
    // Démon arrêté : ce serveur se lit sur le disque.
    let vu_arrete = match &vu {
        Some(_) => None,
        None => {
            let p = place(o, systemd).await?;
            let v = p.vue();
            p.fermer().await;
            Some(v?)
        }
    };
    let marche = vu.is_some();
    let vu = vu.or(vu_arrete).unwrap_or_default();
    let avancement: Option<Avancement> =
        serde_json::from_value(vu["avancement"].clone()).map_err(|e| e.to_string())?;
    if o.abandonner {
        return abandonner(o, &api, avancement.as_ref(), &vu, marche, systemd).await;
    }
    if avancement.is_some() && vu["engagee"] != true {
        eprintln!("La restauration commencée ici n'avait rien changé : elle repart du début.");
    }

    match avancement.filter(|_| vu["engagee"] == true) {
        Some(a) if a.etape == Etape::Abandonnee => Err(abandonnee(&a).into()),
        Some(a) => {
            if let Some(c) = o.copie.filter(|c| !a.copie.starts_with(c)) {
                return Err(Arret::Texte(format!(
                    "une restauration de « {} » est commencée, depuis la copie {} et pas {c} : finissez-la d'abord, sans `--copie`, ou laissez-la avec `--abandonner`",
                    a.nom,
                    court(&a.copie)
                )));
            }
            eprintln!("Reprise de la restauration de « {} ».", printable(&a.nom));
            let suite = reprendre(o, &api, &a, &vu, marche, systemd).await;
            suite.map_err(|e| match e {
                Arret::Renonce => Arret::Suspendu,
                e => e,
            })
        }
        None if vu["cluster"] == true => {
            if !marche {
                return Err(Arret::Texte(
                    "cette machine est dans un cluster : démarrez Ruche, puis relancez".into(),
                ));
            }
            volumes_seuls(o, &api, &vu).await
        }
        None => {
            let la: Vec<String> = liste(&vu["services"]);
            if !la.is_empty() {
                return Err(deja_servi(&la).into());
            }
            poser(o, &api, None, &vu, marche, systemd).await
        }
    }
}

/// Reprend une restauration commencée ici, à l'étape où elle en est.
async fn reprendre(
    o: &Options<'_>,
    api: &ApiClient,
    a: &Avancement,
    vu: &Value,
    marche: bool,
    systemd: bool,
) -> Result<ExitCode, Arret> {
    let donnee = match (a.etape, o.cle_s3) {
        // Sans elle, celle de l'état remonté sert.
        (_, None) => None,
        (Etape::Services | Etape::Reglages, Some(_)) if a.volumes_seuls => {
            eprintln!(
                "`--cle-s3` ne sert plus ici : ce cluster a sa propre clé, qui se change avec `ruche secret set`."
            );
            None
        }
        (Etape::Services | Etape::Reglages, Some(_)) => {
            let ou = endroit(o)?.unwrap_or_else(|| a.source.dossier.clone());
            cle(o, &ou).await?
        }
        _ => None,
    };
    match a.etape {
        Etape::Services => {}
        Etape::Reglages => {
            if marche {
                demander_l_arret(systemd)?;
                install::arreter()?;
            }
            if let Some(code) = finir(o, api, systemd).await? {
                return Ok(code);
            }
        }
        _ => return poser(o, api, Some(a), vu, marche, systemd).await,
    }
    if a.etape == Etape::Services && !marche {
        if !systemd {
            return Ok(a_demarrer(a));
        }
        install::demarrer(api).await?;
    }
    deverrouiller(api, &a.nom, None).await?;
    suivre(o, api, a, donnee).await
}

fn liste(v: &Value) -> Vec<String> {
    let v = v.as_array().into_iter().flatten();
    v.filter_map(|s| s.as_str().map(str::to_owned)).collect()
}

/// Sans systemd, personne d'autre ne reprendra les options de l'ancien serveur.
fn a_demarrer(a: &Avancement) -> ExitCode {
    println!(
        "Démarrez maintenant `ruche server`, puis relancez cette commande : les services suivront."
    );
    if let Some(r) = &a.reglages {
        println!("L'ancien serveur avait ces options : {}", options(r));
        if let Some(pem) = &r.acme_racine {
            println!(
                "et `--acme-racine` avec un fichier qui contient :\n{}",
                lignes(pem.trim())
            );
        }
    }
    ExitCode::SUCCESS
}

fn options(r: &Reglages) -> String {
    let mut o = vec![
        format!("--https {}", r.https),
        format!("--http {}", r.http),
        format!("--acme-annuaire {}", r.acme_annuaire),
        format!("--admin {}", r.admin),
    ];
    o.extend(r.acme_contact.iter().map(|c| format!("--acme-contact {c}")));
    o.extend(r.miroirs.iter().map(|m| format!("--miroir {m}")));
    printable(&o.join(" "))
}

fn demander_l_arret(systemd: bool) -> Result<(), Arret> {
    match systemd {
        true => Ok(()),
        false => Err(Arret::Texte(
            "arrêtez `ruche server`, puis relancez : l'état se remplace Ruche arrêté".into(),
        )),
    }
}

/// Reprend les options de l'ancien serveur, prend ses disques, et démarre Ruche. Un code :
/// la suite revient à la personne.
async fn finir(o: &Options<'_>, api: &ApiClient, systemd: bool) -> Result<Option<ExitCode>, Arret> {
    let fait = async {
        let p = place(o, systemd).await?;
        let fait = prendre(&p, systemd);
        p.fermer().await;
        fait
    };
    let a = fait.await.inspect_err(|_| {
        eprintln!("⚠ Ruche est arrêté : relancez la même commande pour finir.");
    })?;
    if !systemd {
        return Ok(Some(a_demarrer(&a)));
    }
    install::demarrer(api).await?;
    Ok(None)
}

fn prendre(p: &Place, systemd: bool) -> Result<Avancement, Arret> {
    let a = p
        .avancement()?
        .ok_or_else(|| Arret::Texte("avancement perdu".into()))?;
    if let (true, Etape::Reglages, Some(r)) = (systemd, a.etape, &a.reglages) {
        for n in install::reprendre(r)? {
            eprintln!("⚠ {}", printable(&n));
        }
    }
    for r in p.marquer()? {
        eprintln!(
            "⚠ non marqué, l'ancien serveur pourrait encore y écrire : {}",
            printable(&r)
        );
    }
    Ok(a)
}

/// `--abandonner`
async fn abandonner(
    o: &Options<'_>,
    api: &ApiClient,
    a: Option<&Avancement>,
    vu: &Value,
    marche: bool,
    systemd: bool,
) -> Result<ExitCode, Arret> {
    let Some(a) = a else {
        return Err(Arret::Texte(
            "aucune restauration n'est commencée ici".into(),
        ));
    };
    if a.volumes_seuls {
        return Err(Arret::Texte(
            "seuls des volumes reviennent, dans un cluster qui a son état : il n'y a rien à rendre à l'ancienne machine".into(),
        ));
    }
    if o.cle_s3.is_some() && !matches!(a.source.dossier, Endroit::S3(_)) {
        return Err(cle_de_trop(&a.source.dossier));
    }
    if marche {
        demander_l_arret(systemd)?;
    }
    let engagee = vu["engagee"] == true;
    if engagee && a.etape != Etape::Abandonnee {
        eprintln!(
            "« {0} » pourra de nouveau copier sur ses disques, et redémarrer. Ce serveur-ci, qui a son\nidentité, restera arrêté et sera à réinstaller.",
            printable(&a.nom)
        );
        demander_le_nom("Pour abandonner cette restauration", &a.nom).await?;
    }
    if marche {
        install::arreter()?;
    }
    let p = match place(o, systemd).await {
        Ok(p) => p,
        Err(e) => {
            reste_arrete(systemd);
            return Err(e);
        }
    };
    // Avant, pas après : trop tard, tout reste comme c'était.
    let possible = p.abandonnable().map(drop);
    let fait = possible.is_ok().then(|| p.abandonner());
    p.fermer().await;
    let rates = match fait {
        None => {
            if marche {
                relancer(api, systemd).await?;
            }
            possible?;
            vec![]
        }
        Some(r) => {
            let mut rates = r?;
            if engagee {
                rates.extend(rendre_loin(o, a).await);
            }
            rates
        }
    };
    if !engagee {
        if marche {
            relancer(api, systemd).await?;
        }
        println!(
            "✓ restauration de « {} » oubliée : rien n'avait changé ici",
            printable(&a.nom)
        );
        return Ok(ExitCode::SUCCESS);
    }
    for r in &rates {
        eprintln!("⚠ pas rendu à « {} » : {}", printable(&a.nom), printable(r));
    }
    match rates.is_empty() {
        true => println!(
            "✓ restauration abandonnée : « {} » a retrouvé ses disques",
            printable(&a.nom)
        ),
        false => println!(
            "⚠ restauration abandonnée, mais « {} » ne copiera pas encore sur ces disques : branchez-les, puis relancez la même commande",
            printable(&a.nom)
        ),
    }
    println!(
        "Ce serveur est arrêté. Pour qu'il serve à autre chose : `sudo ruche uninstall --effacer-donnees`, puis `sudo ruche install`."
    );
    Ok(match rates.is_empty() {
        true => ExitCode::SUCCESS,
        false => ExitCode::FAILURE,
    })
}

/// Rend à l'ancien serveur le stockage d'où venait la copie. Rend ce qui n'a pas pu l'être.
async fn rendre_loin(o: &Options<'_>, a: &Avancement) -> Option<String> {
    let c = &a.source.dossier;
    if c.dossier().is_some() {
        return None;
    }
    let fait = async {
        let cle = cle(o, c).await?;
        let (machine, n) = (a.source.machine, a.generation);
        lointain::rendre(&lanceur()?, c, cle.as_ref(), machine, n).await?;
        Ok::<_, Arret>(())
    };
    match fait.await {
        Ok(()) => None,
        Err(Arret::Echec(e)) => Some(e.texte),
        Err(Arret::Texte(t)) => Some(t),
        Err(Arret::Renonce | Arret::Suspendu) => Some(c.to_string()),
    }
}

/// Ce que dit `--depuis`.
fn endroit(o: &Options<'_>) -> Result<Option<Endroit>, Arret> {
    let Some(d) = o.depuis else {
        return Ok(None);
    };
    match lointain::comprendre(d, o.region, o.reseau_local) {
        Some(c) => Ok(Some(c?)),
        None if o.region.is_some() || o.reseau_local => Err(Arret::Texte(
            "`--region` et `--reseau-local` vont avec un stockage S3 : `--depuis https://hôte/seau/préfixe`".into(),
        )),
        None => Ok(Some(Endroit::Dossier(d.into()))),
    }
}

fn cle_de_trop(ou: &Endroit) -> Arret {
    Arret::Texte(format!(
        "`--cle-s3` ne va qu'avec un stockage S3, et les copies viennent de {ou}"
    ))
}

/// De quoi ouvrir cet endroit, s'il le faut.
async fn cle(o: &Options<'_>, ou: &Endroit) -> Result<Option<CleS3>, Arret> {
    match ou {
        Endroit::S3(c) => cle_s3(o, c).await.map(Some),
        _ if o.cle_s3.is_some() => Err(cle_de_trop(ou)),
        _ => Ok(None),
    }
}

/// La clé d'accès : jamais dans un argument, que tout le serveur peut lire.
async fn cle_s3(o: &Options<'_>, ou: &CheminS3) -> Result<CleS3, Arret> {
    let texte = match o.cle_s3 {
        Some(f) => {
            let lu = ruche_cli::lire_prive(f);
            lu.map_err(|e| format!("{} : {e}", f.display()))?
        }
        None => {
            let quoi = format!("Clé d'accès de {ou}, `identifiant:clé` : ");
            ruche_cli::demander_cache(&quoi).await
        }
    };
    let lue = CleS3::comprendre(texte.as_bytes());
    lue.map_err(|e| Arret::Texte(format!("clé d'accès illisible : {e}")))
}

/// Dépôts du disque donné, ou de celui d'avant.
async fn depots(
    o: &Options<'_>,
    lanceur: &Lanceur,
    a: Option<&Avancement>,
) -> Result<Vec<Depot>, Arret> {
    let Some(d) = endroit(o)?.or(a.map(|a| a.source.dossier.clone())) else {
        return Err(Arret::Texte(
            "dites où sont les copies : `--depuis /mnt/coffre`, le dossier où le disque est monté, `--depuis nfs://serveur/export` ou `--depuis https://hôte/seau/préfixe`"
                .into(),
        ));
    };
    let cle = cle(o, &d).await?;
    let mut depots = match &d {
        Endroit::Dossier(d) => trouver(d)?,
        c => {
            eprintln!("Recherche des copies dans {c}…");
            lointain::trouver(lanceur, c, cle.as_ref()).await?
        }
    };
    if let Some(a) = a {
        depots.retain(|d| (d.machine, d.numero) == (a.source.machine, a.source.numero));
        if depots.is_empty() {
            return Err(Arret::Texte(format!(
                "{d} n'a pas le dépôt de la restauration commencée"
            )));
        }
    }
    Ok(depots)
}

/// Remplace l'état d'ici par celui de l'ancien serveur, puis suit les services.
async fn poser(
    o: &Options<'_>,
    api: &ApiClient,
    commencee: Option<&Avancement>,
    vu: &Value,
    marche: bool,
    systemd: bool,
) -> Result<ExitCode, Arret> {
    if marche {
        demander_l_arret(systemd)?;
    }
    let lanceur = lanceur()?;
    let depots = depots(o, &lanceur, commencee).await?;
    let copie = commencee.map(|a| &*a.copie).or(o.copie);
    let (c, parts) = ouvrir(&lanceur, &depots, copie, "l'ancien serveur").await?;
    // Un refus se dit avant de demander l'accord.
    if commencee.is_none() {
        c.generation()?;
    }
    if commencee.is_none() && d_un_cluster(&c) && !o.cluster_perdu {
        return Err(cluster_refuse(&c).into());
    }
    let eteintes = c.eteintes(o.cluster_perdu);
    // Commencée, elle a donné à ce serveur l'identité de l'ancien : il se répondrait.
    if commencee.is_none() {
        let la = vivantes(&eteintes).await;
        if !la.is_empty() {
            return Err(encore_la(&la).into());
        }
        let moi = c.relue.entete.machine;
        let r = registre(c.relue.etat());
        let mut autres: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for s in services(c.relue.etat()) {
            if let Some(m) = ailleurs(r.as_ref(), s, moi) {
                autres.entry(m).or_default().push(nom(s));
            }
        }
        let mut v = resume(&c, |s| !autres.values().any(|l| l.contains(s)));
        v["ailleurs"] = json!(autres);
        v["verifie"] =
            json!(!eteintes.is_empty() && eteintes.iter().all(|m| !m.adresses.is_empty()));
        v["objets"] = vu["objets"].clone();
        v["images"] = json!(images(&c).await);
        v["disques"] = json!(c.a_savoir());
        v["recent"] = json!(c.plus_recent);
        if o.cluster_perdu {
            let moi = c.relue.entete.machine;
            let autres = eteintes.iter().filter(|m| m.id != moi);
            v["perdues"] = json!(autres.map(|m| m.nom.to_string()).collect::<Vec<_>>());
        }
        eprint!("{}", ruche_cli::montrer_serveur(&v));
        confirmer(&c.relue.entete.nom).await?;
    }

    if marche {
        install::arreter()?;
    }
    let fait = remplacer(o, &lanceur, &c, &parts, systemd).await;
    if let Err((e, rien_fait)) = fait {
        if !rien_fait {
            eprintln!(
                "⚠ Ruche est arrêté : relancez la même commande pour finir, ou laissez tout avec `--abandonner`."
            );
        } else if marche {
            relancer(api, systemd).await?;
        }
        return Err(e);
    }
    println!("✓ état de « {} » en place", printable(&c.relue.entete.nom));
    if let Some(code) = finir(o, api, systemd).await? {
        return Ok(code);
    }
    deverrouiller(api, &c.relue.entete.nom, Some(&parts)).await?;
    let a = voir(api).await?.unwrap_or_default();
    let a: Avancement =
        serde_json::from_value(a["avancement"].clone()).map_err(|e| e.to_string())?;
    // Déjà lue ou tapée : l'état remonté a peut-être celle d'avant.
    let cle = c.depot.loin.as_ref().and_then(|l| l.cle.clone());
    suivre(o, api, &a, cle).await
}

/// L'erreur, et si rien n'a changé.
async fn remplacer(
    o: &Options<'_>,
    lanceur: &Lanceur,
    c: &Contenu,
    parts: &Parts,
    systemd: bool,
) -> Result<(), (Arret, bool)> {
    let p = place(o, systemd).await.map_err(|e| (e, true))?;
    let acteur = format!("uid:{}", nix::unistd::getuid());
    let fait = async {
        p.poser(c, o.cluster_perdu, &acteur).await?;
        for (i, pourquoi) in p.images(lanceur, &parts.lues, c).await? {
            eprintln!(
                "⚠ image {} non reprise : {}",
                printable(&i.to_string()),
                printable(&pourquoi)
            );
        }
        Ok::<_, Echec>(())
    };
    let fait = fait.await;
    let fait = fait.map_err(|e| (e.into(), p.renoncer().unwrap_or(false)));
    p.fermer().await;
    fait
}

/// Ouvre Ruche avec ces parts, ou celles qu'il demande.
async fn deverrouiller(api: &ApiClient, nom: &str, parts: Option<&Parts>) -> Result<(), Arret> {
    if install::locked(api).await != Some(true) {
        return Ok(());
    }
    if let Some(p) = parts {
        return install::unlock(api, &p.textes).await.map_err(Arret::Texte);
    }
    let p = demander_parts(&format!("« {} »", printable(nom))).await?;
    install::unlock(api, &p.textes).await.map_err(Arret::Texte)
}

async fn suivre(
    o: &Options<'_>,
    api: &ApiClient,
    a: &Avancement,
    cle_s3: Option<CleS3>,
) -> Result<ExitCode, Arret> {
    let dossier = match endroit(o)? {
        // Le démon a la clé : il verra lui-même si les copies y sont.
        Some(c) if c.dossier().is_none() => Some(c),
        Some(_) => {
            let siens = depots(o, &lanceur()?, Some(a)).await?;
            siens.into_iter().next_back().map(|d| d.dossier)
        }
        None => None,
    };
    let d = Demande {
        dossier,
        cle_s3,
        volumes: None,
    };
    Ok(ruche_cli::suivre_serveur(api, &json!(d)).await)
}

/// Attend le nom de l'ancien serveur.
async fn confirmer(nom: &str) -> Result<(), Arret> {
    eprintln!(
        "Deux serveurs avec la même identité se gêneraient : l'ancien ne doit jamais redémarrer."
    );
    demander_le_nom("S'il est éteint pour de bon", nom).await
}

async fn demander_le_nom(si: &str, nom: &str) -> Result<(), Arret> {
    // Tel qu'il est montré : on ne tape que ce qu'on voit.
    let nom = printable(nom);
    if std::io::stdin().is_terminal() {
        eprint!("{si}, tapez son nom, « {nom} » : ");
    }
    match ruche_cli::saisir().await {
        Some(l) if l == nom => Ok(()),
        _ => Err(Arret::Renonce),
    }
}

/// Le cluster a gardé son état : seuls les volumes d'une machine perdue reviennent.
async fn volumes_seuls(o: &Options<'_>, api: &ApiClient, vu: &Value) -> Result<ExitCode, Arret> {
    if o.cluster_perdu {
        return Err(Arret::Texte(
            "`--cluster-perdu` : cette machine est dans un cluster, qui a encore son état ; relancez sans cette option".into(),
        ));
    }
    if vu["sert"] != true {
        return Err(Arret::Texte(
            "cette machine n'a pas encore reçu tout l'état du cluster : attendez, puis relancez"
                .into(),
        ));
    }
    let vides = liste(&vu["sans_volumes"]);
    let perdus = liste(&vu["sans_machine"]);
    if vides.is_empty() && !perdus.is_empty() {
        return Err(Arret::Texte(format!(
            "ces services attendent leurs volumes, mais leur machine n'est plus dans le cluster : {} ; donnez-leur celle-ci (`node = {}`, puis `ruche apply`), et relancez",
            perdus.join(", "),
            vu["nom"]
        )));
    }
    if vides.is_empty() {
        return Err(Arret::Texte(
            "ce cluster a encore son état, et aucun service n'y attend ses volumes : rien à restaurer ; pour un seul service : `ruche restaurer <service>`".into(),
        ));
    }
    deverrouiller(api, "ce cluster", None).await?;
    let lanceur = lanceur()?;
    let depots = depots(o, &lanceur, None).await?;
    let (c, _) = ouvrir(&lanceur, &depots, o.copie, "la machine perdue").await?;
    let nom = &c.relue.entete.nom;
    let cle = c
        .relue
        .identite
        .as_ref()
        .and_then(|i| Identite::exportee(i));
    // La clé, pas le nom : une autre machine a pu le prendre.
    let ici = cle.is_some_and(|k| vu["cle"].as_str() == Some(&k.to_string()));
    let eteintes = match ici {
        true => vec![],
        false => c.eteintes(false),
    };
    let la = vivantes(&eteintes).await;
    if !la.is_empty() {
        return Err(encore_la(&la).into());
    }
    let mut v = resume(&c, |s| vides.contains(s));
    let connus = liste(&v["noms"]);
    // Déclarés depuis cette copie : ils seront nommés au bilan.
    let neufs = vides.iter().filter(|n| !connus.contains(n));
    let neufs = neufs.map(|n| json!({ "nom": n, "donnees": true }));
    if let Some(s) = v["services"].as_array_mut() {
        s.extend(neufs);
    }
    v["volumes_seuls"] = json!(true);
    v["verifie"] = json!(!eteintes.is_empty() && eteintes.iter().all(|m| !m.adresses.is_empty()));
    let gardes = liste(&vu["services"]).into_iter();
    v["gardes"] = json!(gardes.filter(|s| !vides.contains(s)).collect::<Vec<_>>());
    eprint!("{}", ruche_cli::montrer_serveur(&v));
    confirmer(nom).await?;
    let d = Demande {
        dossier: None,
        // Le cluster a gardé son état : `ruche secret set` y change la sienne.
        cle_s3: None,
        volumes: Some(Volumes {
            nom: nom.clone(),
            copie: c.copie.id.to_string(),
            source: c.source.clone(),
            limite: Some(c.avant()),
            generation: c
                .generation()?
                .max(vu["generation"].as_u64().unwrap_or(0) + 1),
            epoques: c.relue.entete.epoques.clone(),
        }),
    };
    Ok(ruche_cli::suivre_serveur(api, &json!(d)).await)
}

/// Ce que la copie contient, pour [`ruche_cli::montrer_serveur`].
fn resume(c: &Contenu, voulu: impl Fn(&String) -> bool) -> Value {
    let e = &c.relue.entete;
    let ligne = |s: &ServiceSpec| {
        let n = nom(s);
        let i = c.copies.get(&n);
        json!({
            "donnees": a_garder(s),
            "date": i.map(|i| secondes(i.date)),
            "octets": i.map(|i| i.octets),
            "complet": i.map(|i| i.complet),
            "nom": n,
        })
    };
    let siens: Vec<&ServiceSpec> = services(c.relue.etat())
        .filter(|s| voulu(&nom(s)))
        .collect();
    let mut avertis = c.alertes.clone();
    avertis.extend(c.a_brancher());
    json!({
        "nom": e.nom,
        "date": secondes(c.copie.date),
        "copie": c.copie.id.to_string(),
        "ruche": e.ruche,
        "depot": c.depot.chemin(),
        "architecture": (e.architecture != std::env::consts::ARCH).then_some(&e.architecture),
        "avertissements": avertis,
        "services": siens.iter().map(|s| ligne(s)).collect::<Vec<_>>(),
        "noms": siens.iter().map(|s| nom(s)).collect::<Vec<_>>(),
    })
}

/// Images que ce serveur n'aura pas, et pourquoi.
async fn images(c: &Contenu) -> Vec<String> {
    let e = &c.relue.entete;
    let r = registre(c.relue.etat());
    let siens = services(c.relue.etat()).filter(|s| ailleurs(r.as_ref(), s, e.machine).is_none());
    let mut toutes: Vec<&ImageRef> = siens.flat_map(ServiceSpec::images).collect();
    toutes.sort_by(|a, b| a.reference.cmp(&b.reference));
    toutes.dedup_by(|a, b| a.reference == b.reference);
    let (locales, autres): (Vec<_>, Vec<_>) = toutes.into_iter().partition(|i| i.registry == LOCAL);
    let ailleurs = e.architecture != std::env::consts::ARCH;
    let locales = locales.into_iter().filter_map(|i| {
        let pourquoi = match (e.images.contains(&i.digest), ailleurs) {
            (true, false) => return None,
            (true, true) => "faite pour l'autre processeur, à refaire ici",
            (false, _) => "faite sur l'ancien serveur, absente de la copie",
        };
        Some(format!("{} : {pourquoi}", i.reference))
    });
    let mut manquent: Vec<String> = locales.collect();
    if autres.is_empty() {
        return manquent;
    }
    eprintln!(
        "Recherche de {} image(s) dans leurs registres…",
        autres.len()
    );
    let puller = match crate::images::tireur(&e.reglages.miroirs) {
        Ok(p) => p,
        Err(e) => {
            manquent.push(e);
            return manquent;
        }
    };
    let essais = autres.into_iter().map(|i| {
        let puller = &puller;
        async move {
            let r = tokio::time::timeout(REGISTRE, ruche_image::presente(i, puller)).await;
            let pourquoi = match r {
                Ok(Ok(())) => return None,
                Ok(Err(ImageError::NoPlatform { .. })) => {
                    "son registre ne l'a pas pour ce processeur".to_owned()
                }
                Ok(Err(e)) => e.to_string(),
                Err(_) => "son registre ne répond pas".to_owned(),
            };
            Some(format!("{} : {pourquoi}", i.reference))
        }
    });
    let essais = futures::stream::iter(essais).buffered(DEMANDES);
    let essais: Vec<Option<String>> = essais.collect().await;
    manquent.extend(essais.into_iter().flatten());
    manquent
}

#[cfg(test)]
mod tests {
    use super::*;

    /// L'auteur de la copie choisit ces textes : ils ne commandent pas le terminal de root.
    #[test]
    fn texts_from_the_copy_do_not_drive_the_terminal() {
        let r = Reglages {
            https: "[::]:443".into(),
            http: "[::]:80\r\u{1b}[2K".into(),
            miroirs: vec!["https://m\u{1b}]0;x\u{7}".into()],
            acme_annuaire: "https://a\nfaux".into(),
            acme_contact: Some("moi@exemple.org".into()),
            acme_racine: None,
            cgroup: String::new(),
            admin: "non".into(),
        };
        let dit = options(&r);
        assert!(!dit.contains(char::is_control), "{dit:?}");
        assert!(dit.contains("--acme-contact moi@exemple.org"), "{dit}");
        assert_eq!(lignes("a\u{1b}[2J\nb\r"), "a·[2J\nb·");
    }

    /// Donnée pour un dossier ou un NFS, elle tromperait : elle est refusée, pas lue.
    #[tokio::test]
    async fn a_key_is_refused_where_it_opens_nothing() {
        for depuis in ["/mnt/coffre", "nfs://nas/copies"] {
            let o = Options {
                depuis: Some(depuis),
                region: None,
                reseau_local: false,
                cle_s3: Some(Path::new("/absent")),
                copie: None,
                cluster_perdu: false,
                abandonner: false,
                data: Path::new("/absent"),
                socket: Path::new("/absent"),
            };
            let Err(Arret::Texte(t)) = depots(&o, &Lanceur::Fil, None).await else {
                panic!("{depuis}");
            };
            assert!(t.contains("--cle-s3"), "{t}");
        }
    }
}
