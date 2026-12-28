//! `ruche monitor` : ce que consomment la machine et chaque service.

use std::collections::BTreeMap;
use std::io::{IsTerminal, Read, Write};
use std::process::ExitCode;
use std::time::Duration;

use ruche_api::{ApiClient, Historique, MesureInstance, MesureMachine, MesureService, TROU};
use ruche_core::human;
use serde_json::{Value, json};
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::mpsc;

use crate::debug::{Raw, printable};
use crate::fail;
use crate::rendu::{BOLD, DIM, Style};
use crate::status::text;

const RYTHME: Duration = Duration::from_secs(2);
/// Entre deux lectures des courbes, qui n'ont qu'un point par minute.
const COURBES: u32 = 30;
const PATIENCE: Duration = Duration::from_secs(4);
/// Largeur des courbes hors d'un terminal.
const LARGEUR: usize = 80;
const ROUGE: Style = "31";
const JAUNE: Style = "33";
const CYAN: Style = "36";
const INVERSE: Style = "7";

/// Morceaux d'une ligne, chacun son style.
type Ligne = Vec<(String, Style)>;

fn mot(t: impl Into<String>) -> (String, Style) {
    (t.into(), "")
}

#[derive(Debug, Clone, Default, PartialEq)]
struct Service {
    namespace: String,
    nom: String,
    etat: &'static str,
    /// En cœurs ; absents sans instance, ou à la première lecture.
    cpu: Option<f64>,
    cpu_max: f64,
    memoire: Option<u64>,
    memoire_max: u64,
    disque: Option<[u64; 2]>,
    /// Octets par seconde.
    recu: Option<u64>,
    envoye: Option<u64>,
    relances: u32,
}

impl Service {
    fn cle(&self) -> String {
        format!("{}/{}", self.namespace, self.nom)
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
struct Vue {
    /// Heure de Ruche, en millisecondes depuis 1970.
    a_ms: u64,
    verrouille: bool,
    /// Réservée à l'administrateur.
    machine: Option<MesureMachine>,
    /// Part occupée des processeurs, de 0 à 1.
    cpu: Option<f64>,
    services: Vec<Service>,
}

/// Les débits, entre deux relevés de Ruche.
fn vue(avant: Option<&Value>, v: &Value) -> Vue {
    let ms = |v: &Value| v["a_ms"].as_u64().unwrap_or(0);
    let ecart = avant.map_or(0, |a| ms(v).saturating_sub(ms(a)));
    let lire = |v: &Value| serde_json::from_value::<MesureMachine>(v["machine"].clone()).ok();
    let machine = lire(v);
    let cpu = avant
        .and_then(lire)
        .zip(machine.as_ref())
        .and_then(|(a, m)| occupe(a.cpu, m.cpu));
    let mesure = |s: &Value| -> MesureService {
        serde_json::from_value(s["mesure"].clone()).unwrap_or_default()
    };
    let tous = |v: &Value| v["services"].as_array().cloned().unwrap_or_default();
    let cle = |s: &Value| format!("{}/{}", text(&s["namespace"]), text(&s["nom"]));
    let anciens: BTreeMap<String, MesureService> = avant
        .map(|a| tous(a).iter().map(|s| (cle(s), mesure(s))).collect())
        .unwrap_or_default();
    let services = tous(v)
        .iter()
        .map(|s| {
            let m = mesure(s);
            let vieux = anciens.get(&cle(s)).filter(|_| ecart > 0);
            // Une instance apparue entre les deux compte depuis son lancement.
            let debit = |f: fn(&MesureInstance) -> u64| {
                let vieux = vieux.filter(|_| !m.instances.is_empty())?;
                let un = |(id, i): (&String, &MesureInstance)| {
                    f(i).saturating_sub(vieux.instances.get(id).map_or(0, f))
                };
                Some(m.instances.iter().map(un).sum::<u64>() as f64 / ecart as f64)
            };
            let octets = |f| debit(f).map(|d| (d * 1000.0) as u64);
            Service {
                namespace: text(&s["namespace"]).into(),
                nom: text(&s["nom"]).into(),
                etat: match () {
                    () if s["arrete"] == true => "arrêté",
                    () if s["pretes"].as_u64().unwrap_or(0) == 0 => "en attente",
                    () if s["attend"] == true => "à voir",
                    () => "prêt",
                },
                cpu: debit(|i| i.cpu_us).map(|d| d / 1000.0),
                cpu_max: s["cpu_max"].as_f64().unwrap_or(0.0) / 1000.0,
                memoire: (!m.instances.is_empty())
                    .then(|| m.instances.values().map(|i| i.memoire).sum()),
                memoire_max: s["memoire_max"].as_u64().unwrap_or(0),
                disque: m.disque,
                recu: octets(|i| i.recu),
                envoye: octets(|i| i.envoye),
                relances: m.relances,
            }
        })
        .collect();
    Vue {
        a_ms: ms(v),
        verrouille: v["verrouille"] == true,
        machine,
        cpu,
        services,
    }
}

fn en_json(v: &Vue, noeuds: &[Value], h: Option<&Historique>) -> Value {
    let services = v.services.iter().map(|s| {
        json!({
            "namespace": s.namespace, "nom": s.nom, "etat": s.etat,
            "cpu": s.cpu, "cpu_max": s.cpu_max,
            "memoire": s.memoire, "memoire_max": s.memoire_max,
            "disque": s.disque.map(|d| d[0]), "disque_max": s.disque.map(|d| d[1]),
            "recu_s": s.recu, "envoye_s": s.envoye,
            "relances_24h": s.relances,
        })
    });
    let machine = v.machine.as_ref().map(|m| {
        let soucis = m.soucis.iter();
        json!({
            "nom": m.nom, "coeurs": m.coeurs, "cpu": v.cpu, "charge": m.charge,
            "memoire": m.memoire[0], "memoire_max": m.memoire[1],
            "disque": m.disque.map(|d| d[0]), "disque_max": m.disque.map(|d| d[1]),
            "soucis": soucis.map(|(c, t)| json!({ "code": c, "titre": t })).collect::<Vec<_>>(),
        })
    });
    let mut out = json!({
        "a_ms": v.a_ms,
        "verrouille": v.verrouille,
        "machine": machine,
        "machines": noeuds,
        "services": services.collect::<Vec<_>>(),
    });
    if let Some(h) = h {
        let trou = |n: u32| (n != TROU).then_some(n);
        let points = h.points.iter().map(|p| p.map(trou));
        out["historique"] = json!({
            "pas_s": h.pas,
            "colonnes": ["cpu_millicoeurs", "memoire_kio", "recu_s", "envoye_s"],
            "points": points.collect::<Vec<_>>(),
        });
    }
    out
}

fn pour_cent(coeurs: f64) -> String {
    format!("{:.1} %", coeurs * 100.0).replace('.', ",")
}

/// `1,2/2 Gio`, `310 Mio/2 Gio`
fn sur(n: u64, max: u64) -> String {
    let (n, max) = (human(n), human(max));
    let unite = |s: &str| s.split_once(' ').map(|(_, u)| u.to_owned());
    match unite(&n) == unite(&max) {
        true => format!("{}/{max}", n.split(' ').next().unwrap_or("")),
        false => format!("{n}/{max}"),
    }
}

/// Jaune à 90 %.
fn plein(n: u64, max: u64) -> Style {
    if max > 0 && n / 9 >= max / 10 {
        JAUNE
    } else {
        ""
    }
}

/// Une valeur par colonne, la plus haute de chaque tranche : un pic court se
/// voit. `None` : un trou.
fn tranches(points: &[u32], largeur: usize) -> Vec<Option<u32>> {
    let pas = points.len().div_ceil(largeur.max(1)).max(1);
    let pic = |c: &[u32]| c.iter().filter(|n| **n != TROU).max().copied();
    // Aligné sur la fin : la dernière tranche est toujours entière.
    points.rchunks(pas).rev().map(pic).collect()
}

/// Courbe en blocs, de haut en bas. `max` : le haut, sinon la plus grande valeur.
fn courbe(points: &[u32], max: Option<u32>, largeur: usize, hauteur: usize) -> Vec<String> {
    const BLOCS: [char; 9] = [' ', '▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];
    let l = tranches(points, largeur);
    let max = max.or(l.iter().flatten().max().copied()).unwrap_or(0);
    let max = u64::from(max).max(1);
    let plein = hauteur as u64 * 8;
    let ligne = |h: usize| {
        let bas = (hauteur - 1 - h) as u64 * 8;
        let bloc = |v: &Option<u32>| match v {
            None => ' ',
            // Un service qui tourne se voit, même au repos.
            Some(v) => {
                let n = (u64::from(*v) * plein).div_ceil(max).max(1);
                BLOCS[n.saturating_sub(bas).min(8) as usize]
            }
        };
        l.iter().map(bloc).collect()
    };
    (0..hauteur).map(ligne).collect()
}

fn duree(s: u64) -> String {
    match s {
        0..3600 => format!("{} min", s / 60),
        _ => format!("{} h", s / 3600),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tri {
    Nom,
    Cpu,
    Memoire,
}

fn trier(v: &mut Vue, tri: Tri) {
    let services = &mut v.services;
    services.sort_by_key(Service::cle);
    match tri {
        Tri::Nom => {}
        Tri::Cpu => services.sort_by(|a, b| {
            let c = |s: &Service| s.cpu.unwrap_or(-1.0);
            c(b).total_cmp(&c(a))
        }),
        Tri::Memoire => services.sort_by_key(|s| std::cmp::Reverse(s.memoire)),
    }
}

/// Ce que montre l'écran, en plus des mesures.
#[derive(Debug, Default)]
struct Autour<'a> {
    noeuds: &'a [Value],
    /// 24 h de la machine.
    machine: Option<&'a Historique>,
    choisi: Option<usize>,
    /// Lignes disponibles pour les services.
    place: Option<usize>,
}

fn entete(v: &Vue, a: &Autour<'_>) -> Vec<Ligne> {
    let heure = crate::rendu::date(v.a_ms);
    let heure = heure.split(' ').nth(1).unwrap_or("").to_owned();
    let nom = v.machine.as_ref().map_or("Ruche", |m| &m.nom);
    let mut un = vec![(printable(nom), BOLD), mot("   ")];
    un.push(match v.verrouille {
        true => ("verrouillé : `sudo ruche unlock`".into(), ROUGE),
        false => mot("déverrouillé"),
    });
    let mut out = Vec::new();
    if let Some(m) = &v.machine {
        if let Some((t, style)) = soucis(m) {
            out.push(vec![(format!("  ⚠ {t} : `sudo ruche doctor`"), style)]);
        }
        let mut l = vec![mot("  CPU "), (v.cpu.map_or("-".into(), pour_cent), BOLD)];
        if let Some(h) = a.machine {
            let cpu: Vec<u32> = h.points.iter().map(|p| p[0]).collect();
            // La dernière heure, deux minutes par colonne.
            let derniere = &cpu[cpu.len().saturating_sub(60)..];
            l.push(mot(" "));
            l.push((
                courbe(derniere, Some(m.coeurs * 1000), 30, 1).concat(),
                CYAN,
            ));
        }
        l.push(mot("   mémoire "));
        l.push((
            sur(m.memoire[0], m.memoire[1]),
            plein(m.memoire[0], m.memoire[1]),
        ));
        if let Some([n, max]) = m.disque {
            l.push(mot("   disque de Ruche "));
            l.push((sur(n, max), plein(n, max)));
        }
        let charge = format!("{:.1}", m.charge).replace('.', ",");
        l.push(mot(format!("   charge {charge} pour {} cœurs", m.coeurs)));
        out.push(l);
    }
    un.push((format!("   {heure}"), DIM));
    out.insert(0, un);
    for n in a.noeuds {
        let nom = printable(text(&n["nom"]));
        let mut l = vec![(nom, BOLD), mot("   ")];
        l.push(match (n["presente"] == true, n["vue_il_y_a"].as_u64()) {
            (true, _) => {
                let ms = n["aller_retour_ms"].as_u64();
                mot(ms.map_or("présente".into(), |ms| format!("présente, {ms} ms")))
            }
            (false, Some(s)) => (format!("absente depuis {}", duree(s)), JAUNE),
            (false, None) => ("absente".into(), JAUNE),
        });
        l.extend(la_bas(n));
        out.push(l);
    }
    out
}

fn etat(s: &Service) -> Style {
    match s.etat {
        "prêt" => "",
        "arrêté" => DIM,
        _ => ROUGE,
    }
}

fn debit(o: Option<u64>) -> String {
    o.map_or("-".into(), |o| match o {
        0 => "0".into(),
        // `human` part du Kio.
        1..1024 => format!("{o} o/s"),
        o => format!("{}/s", human(o)),
    })
}

fn tableau(v: &Vue, a: &Autour<'_>) -> Vec<Ligne> {
    if v.services.is_empty() {
        return vec![vec![mot("Aucun service.")]];
    }
    let noms = v.services.iter().map(|s| s.cle().chars().count());
    let w = noms.max().unwrap_or(0).max(7);
    let titres = format!(
        "{:<w$}  {:<10}  {:>8}  {:>17}  {:>17}  {:>12}  {:>12}  RELANCES 24 H",
        "SERVICE", "ÉTAT", "CPU", "MÉMOIRE", "DISQUE", "REÇU", "ENVOYÉ"
    );
    let mut out = vec![vec![(titres, BOLD)]];
    let place = a.place.unwrap_or(usize::MAX).max(1);
    // La ligne choisie reste visible.
    let debut = a.choisi.unwrap_or(0).saturating_sub(place - 1);
    for (i, s) in v.services.iter().enumerate().skip(debut).take(place) {
        let memoire = s.memoire.map_or("-".into(), |m| sur(m, s.memoire_max));
        let disque = s.disque.map_or("-".into(), |[n, max]| sur(n, max));
        let nom = if a.choisi == Some(i) { INVERSE } else { "" };
        out.push(vec![
            (format!("{:<w$}", s.cle()), nom),
            (format!("  {:<10}", s.etat), etat(s)),
            mot(format!("  {:>8}", s.cpu.map_or("-".into(), pour_cent))),
            (
                format!("  {memoire:>17}"),
                plein(s.memoire.unwrap_or(0), s.memoire_max),
            ),
            (
                format!("  {disque:>17}"),
                s.disque.map_or("", |[n, max]| plein(n, max)),
            ),
            mot(format!("  {:>12}", debit(s.recu))),
            mot(format!("  {:>12}", debit(s.envoye))),
            (
                format!("  {}", s.relances),
                if s.relances > 0 { JAUNE } else { "" },
            ),
        ]);
    }
    out
}

/// Un service, ses limites et ses courbes.
fn detail(s: &Service, h: Option<&Historique>, largeur: usize) -> Vec<Ligne> {
    let mut out = vec![vec![
        (s.cle(), BOLD),
        mot("   "),
        (s.etat.into(), etat(s)),
        (
            match s.relances {
                0 => String::new(),
                1 => "   1 relance en 24 h".into(),
                n => format!("   {n} relances en 24 h"),
            },
            JAUNE,
        ),
    ]];
    if let Some([n, max]) = s.disque {
        out.push(vec![mot("volumes "), (sur(n, max), plein(n, max))]);
    }
    let vide = Historique::default();
    let h = h.unwrap_or(&vide);
    let colonne = |i: usize| h.points.iter().map(|p| p[i]).collect::<Vec<u32>>();
    let kio = |n: u32| u64::from(n) << 10;
    let un = |t: &str, maintenant: String, i: usize, dire: &dyn Fn(u32) -> String| {
        let c = colonne(i);
        let pic = c.iter().filter(|n| **n != TROU).max();
        let pic = pic.map_or(String::new(), |p| format!("   au plus {}", dire(*p)));
        let mut l = vec![
            vec![],
            vec![(format!("{t:<8}"), BOLD), mot(maintenant), (pic, DIM)],
        ];
        l.extend(
            courbe(&c, None, largeur, 3)
                .into_iter()
                .map(|c| vec![(c, CYAN)]),
        );
        l
    };
    let max = match s.cpu_max {
        0.0 => String::new(),
        m => format!(" sur {}", pour_cent(m)),
    };
    out.extend(un(
        "CPU",
        format!("{}{max}", s.cpu.map_or("-".into(), pour_cent)),
        0,
        &|n| pour_cent(f64::from(n) / 1000.0),
    ));
    out.extend(un(
        "mémoire",
        s.memoire.map_or("-".into(), |m| sur(m, s.memoire_max)),
        1,
        &|n| human(kio(n)),
    ));
    out.extend(un("reçu", debit(s.recu), 2, &|n| debit(Some(n.into()))));
    out.extend(un("envoyé", debit(s.envoye), 3, &|n| {
        debit(Some(n.into()))
    }));
    let n = h.points.len();
    out.push(match n {
        0 => vec![("pas encore de courbe : un point par minute".into(), DIM)],
        n => {
            let large = tranches(&colonne(0), largeur).len();
            let debut = format!("il y a {}", duree(n as u64 * u64::from(h.pas)));
            let fin = "maintenant";
            let trou = large
                .saturating_sub(debut.chars().count() + fin.len())
                .max(1);
            vec![(format!("{debut}{}{fin}", " ".repeat(trou)), DIM)]
        }
    });
    out
}

/// Coupe à la largeur de l'écran : une ligne repliée décalerait tout.
fn peindre(l: &Ligne, largeur: usize, couleur: bool) -> String {
    let mut reste = largeur;
    let mut out = String::new();
    for (t, style) in l {
        let t: String = t.chars().take(reste).collect();
        reste -= t.chars().count();
        match couleur && !style.is_empty() && !t.is_empty() {
            true => out += &format!("\x1b[{style}m{t}\x1b[0m"),
            false => out += &t,
        }
    }
    out
}

async fn lire(api: &ApiClient, chemin: &str) -> Result<Value, String> {
    let r = tokio::time::timeout(PATIENCE, api.request("GET", chemin, None, &[])).await;
    match r {
        Err(_) => Err("Ruche ne répond plus".into()),
        Ok(Err(e)) => Err(e.to_string()),
        Ok(Ok((statut, corps))) => {
            let v: Value = serde_json::from_slice(&corps).unwrap_or(Value::Null);
            match (statut, v["erreur"].as_str()) {
                (200, _) => Ok(v),
                (404, None) => Err("cette version de Ruche n'a pas de mesures".into()),
                (s, e) => Err(e.map_or(format!("réponse {s}"), printable)),
            }
        }
    }
}

async fn mesures(api: &ApiClient, ns: Option<&str>) -> Result<Value, String> {
    let mut v = lire(api, "/v1/mesures").await?;
    if let (Some(ns), Some(l)) = (ns, v["services"].as_array_mut()) {
        l.retain(|s| {
            let ici = text(&s["namespace"]);
            ici == ns || ici.starts_with(&format!("{ns}/"))
        });
    }
    Ok(v)
}

/// Une courbe ; absente, c'est un écran sans courbe, pas une erreur.
async fn historique(api: &ApiClient, cle: &str) -> Option<Historique> {
    let v = lire(api, &format!("/v1/mesures?historique={cle}")).await;
    serde_json::from_value(v.ok()?).ok()
}

/// Les autres machines, pour l'administrateur. `avant` : la lecture d'avant,
/// d'où vient leur CPU.
async fn noeuds(api: &ApiClient, avant: &[Value]) -> Vec<Value> {
    let v = lire(api, "/v1/noeuds").await.unwrap_or_default();
    let mut l = v["noeuds"].as_array().cloned().unwrap_or_default();
    l.retain(|n| n["ici"] != true);
    if l.is_empty() {
        return l;
    }
    let corps = Some(b"\"mesure\"".to_vec());
    let r = api.request("POST", "/v1/noeuds/sante", corps, &[]);
    let v = match tokio::time::timeout(PATIENCE, r).await {
        Ok(Ok((200, b))) => serde_json::from_slice(&b).unwrap_or_default(),
        // Ruche plus ancien, ou droits insuffisants : leur présence suffit.
        _ => Value::Null,
    };
    for r in v["machines"].as_array().into_iter().flatten() {
        if let Some(n) = l.iter_mut().find(|n| n["nom"] == r["nom"]) {
            n["sante"] = r["reponse"].clone();
        }
    }
    let cpu = |v: &Value| Some([v["cpu"][0].as_u64()?, v["cpu"][1].as_u64()?]);
    for n in &mut l {
        let vieux = avant.iter().find(|a| a["nom"] == n["nom"]);
        let deux = vieux.and_then(|a| cpu(&a["sante"])).zip(cpu(&n["sante"]));
        n["cpu"] = json!(deux.and_then(|(a, b)| occupe(a, b)));
    }
    l
}

/// Part occupée des processeurs entre deux relevés, de 0 à 1.
fn occupe(avant: [u64; 2], apres: [u64; 2]) -> Option<f64> {
    let [occupe, total] = [0, 1].map(|i| apres[i].saturating_sub(avant[i]));
    (total > 0).then(|| occupe as f64 / total as f64)
}

/// CPU, mémoire et problèmes d'une autre machine. Un témoin n'en reçoit qu'un
/// mot.
fn la_bas(n: &Value) -> Ligne {
    let s = &n["sante"];
    let mut l = Vec::new();
    if let Ok(m) = serde_json::from_value::<MesureMachine>(s.clone()) {
        if let Some(c) = n["cpu"].as_f64() {
            l.push(mot(format!("   CPU {}", pour_cent(c))));
        }
        let [n, max] = m.memoire;
        l.push(mot("   mémoire "));
        l.push((sur(n, max), plein(n, max)));
        if let Some((t, style)) = soucis(&m) {
            l.push((format!("   ⚠ {t}"), style));
        }
    }
    match s["etat"].as_str() {
        Some("probleme") => l.push(("   ⚠ un problème".into(), ROUGE)),
        Some("avertissement") => l.push(("   ⚠ un avertissement".into(), JAUNE)),
        _ => {}
    }
    l
}

/// Le plus grave des problèmes en cours, et combien d'autres.
fn soucis(m: &MesureMachine) -> Option<(String, Style)> {
    let (code, titre) = m.soucis.iter().max_by_key(|s| s.0.starts_with('R'))?;
    let suite = match m.soucis.len() {
        1 => String::new(),
        n => format!(" et {} autre{}", n - 1, if n > 2 { "s" } else { "" }),
    };
    let style = if code.starts_with('R') { ROUGE } else { JAUNE };
    let t = format!("{} ({}){suite}", printable(titre), printable(code));
    Some((t, style))
}

pub(crate) async fn run(
    api: &ApiClient,
    service: Option<&str>,
    ns: Option<&str>,
    une_fois: bool,
    as_json: bool,
) -> ExitCode {
    let cle = service
        .zip(ns)
        .map(|(s, ns)| format!("{}/{s}", ns.trim_matches('/')));
    let premier = match mesures(api, ns).await {
        Ok(v) => v,
        Err(e) => return fail(e),
    };
    if let Some(c) = &cle
        && !vue(None, &premier).services.iter().any(|s| s.cle() == *c)
    {
        return fail(format!("`{c}` n'existe pas, ou vous n'y avez pas droit"));
    }
    let terminal = std::io::stdout().is_terminal() && std::io::stdin().is_terminal();
    if !une_fois && !as_json && terminal {
        return suivre(api, ns, cle, premier).await;
    }
    let (_, premiers) = tokio::join!(tokio::time::sleep(Duration::from_secs(1)), noeuds(api, &[]));
    let v = match mesures(api, ns).await {
        Ok(v) => v,
        Err(e) => return fail(e),
    };
    let mut v = vue(Some(&premier), &v);
    trier(&mut v, Tri::Nom);
    let (noeuds, courbes) = tokio::join!(
        noeuds(api, &premiers),
        historique(api, cle.as_deref().unwrap_or(""))
    );
    if let Some(c) = &cle {
        v.services.retain(|s| s.cle() == *c);
    }
    if as_json {
        let h = courbes.as_ref().filter(|_| cle.is_some());
        return crate::status::json(&en_json(&v, &noeuds, h));
    }
    let ecran = crate::rendu::Screen::new(crate::Couleur::Auto);
    let lignes = match (&cle, v.services.first()) {
        (Some(_), Some(s)) => detail(s, courbes.as_ref(), LARGEUR),
        _ => {
            let a = Autour {
                noeuds: &noeuds,
                machine: courbes.as_ref(),
                ..Autour::default()
            };
            [entete(&v, &a), vec![vec![]], tableau(&v, &a)].concat()
        }
    };
    let mut out = std::io::stdout().lock();
    for l in lignes {
        let l = peindre(&l, usize::MAX, ecran.color);
        // Lecteur parti (`| head`).
        if writeln!(out, "{}", l.trim_end()).is_err() {
            break;
        }
    }
    ExitCode::SUCCESS
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Touche {
    Quitter,
    Retour,
    Haut,
    Bas,
    Ouvrir,
    Trier(Tri),
}

/// Touches d'une lecture du clavier. Une flèche arrive d'un bloc.
fn touches(mut b: &[u8]) -> Vec<Touche> {
    let mut out = Vec::new();
    while let Some(c) = b.first() {
        let (t, n) = match (c, b) {
            (_, [0x1b, b'[' | b'O', b'A', ..]) => (Some(Touche::Haut), 3),
            (_, [0x1b, b'[' | b'O', b'B', ..]) => (Some(Touche::Bas), 3),
            // Autre séquence : ignorée jusqu'à sa lettre finale.
            (_, [0x1b, b'[' | b'O', r @ ..]) => {
                let fin = r.iter().position(|c| (0x40..0x7f).contains(c));
                (None, 3 + fin.unwrap_or(r.len()))
            }
            (0x1b, _) => (Some(Touche::Retour), 1),
            (b'q' | b'Q' | 3 | 4, _) => (Some(Touche::Quitter), 1),
            (b'\r' | b'\n', _) => (Some(Touche::Ouvrir), 1),
            (b'c' | b'C', _) => (Some(Touche::Trier(Tri::Cpu)), 1),
            (b'm' | b'M', _) => (Some(Touche::Trier(Tri::Memoire)), 1),
            (b'n' | b'N', _) => (Some(Touche::Trier(Tri::Nom)), 1),
            _ => (None, 1),
        };
        out.extend(t);
        b = &b[n.min(b.len())..];
    }
    out
}

/// Écran à part, rendu tel qu'il était à la destruction.
struct Plein(#[allow(dead_code)] Raw);

impl Plein {
    fn enter() -> Option<Self> {
        let raw = Raw::enter()?;
        print!("\x1b[?1049h\x1b[?25l");
        Some(Plein(raw))
    }
}

impl Drop for Plein {
    fn drop(&mut self) {
        print!("\x1b[?25h\x1b[?1049l");
        let _ = std::io::stdout().flush();
    }
}

fn clavier() -> mpsc::Receiver<Vec<Touche>> {
    let (tx, rx) = mpsc::channel(16);
    std::thread::spawn(move || {
        let mut b = [0u8; 256];
        let mut stdin = std::io::stdin().lock();
        loop {
            let t = match stdin.read(&mut b) {
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Ok(0) | Err(_) => vec![Touche::Quitter],
                Ok(n) => touches(&b[..n]),
            };
            if tx.blocking_send(t).is_err() {
                return;
            }
        }
    });
    rx
}

/// Ce que l'écran retient d'un tour à l'autre.
struct Suivi {
    vue: Vue,
    noeuds: Vec<Value>,
    courbes: Option<Historique>,
    /// Service ouvert, par son nom complet.
    ouvert: Option<String>,
    /// Service choisi : son nom, car le tri le déplace.
    choisi: Option<String>,
    tri: Tri,
    erreur: Option<String>,
}

impl Suivi {
    fn rang(&self) -> usize {
        let l = self.vue.services.iter();
        let r = l.clone().position(|s| Some(s.cle()) == self.choisi);
        r.unwrap_or(0)
    }

    /// Rend faux pour finir.
    fn touche(&mut self, t: Touche) -> bool {
        match t {
            Touche::Quitter => return false,
            Touche::Retour => {
                self.ouvert = None;
                self.courbes = None;
            }
            Touche::Ouvrir if self.ouvert.is_none() => {
                self.ouvert = self.vue.services.get(self.rang()).map(Service::cle);
                self.courbes = None;
            }
            Touche::Ouvrir => {}
            Touche::Haut | Touche::Bas => {
                let r = match t {
                    Touche::Haut => self.rang().saturating_sub(1),
                    _ => self.rang() + 1,
                };
                if let Some(s) = self.vue.services.get(r) {
                    self.choisi = Some(s.cle());
                }
            }
            Touche::Trier(tri) => {
                self.tri = tri;
                trier(&mut self.vue, tri);
            }
        }
        true
    }

    fn lignes(&self, largeur: usize, hauteur: usize) -> Vec<Ligne> {
        let ouvert = self.ouvert.as_ref();
        let service = ouvert.and_then(|c| self.vue.services.iter().find(|s| s.cle() == *c));
        let aide = match (ouvert, self.erreur.as_ref()) {
            (_, Some(e)) => (format!("⚠ {e} ; nouvel essai dans 2 s"), ROUGE),
            (Some(_), _) => ("Échap retour   q quitter".into(), DIM),
            _ => (
                "q quitter   c trier par CPU   m par mémoire   n par nom   ↑ ↓ Entrée détail"
                    .into(),
                DIM,
            ),
        };
        let mut l = match (ouvert, service) {
            (Some(_), Some(s)) => detail(s, self.courbes.as_ref(), largeur),
            (Some(c), None) => vec![vec![mot(format!("{c} n'existe plus"))]],
            _ => {
                let mut a = Autour {
                    noeuds: &self.noeuds,
                    machine: self.courbes.as_ref(),
                    choisi: Some(self.rang()),
                    place: None,
                };
                let haut = entete(&self.vue, &a);
                // Une ligne vide, les titres, une ligne vide, l'aide.
                a.place = Some(hauteur.saturating_sub(haut.len() + 4));
                [haut, vec![vec![]], tableau(&self.vue, &a)].concat()
            }
        };
        l.truncate(hauteur.saturating_sub(2));
        l.push(vec![]);
        l.push(vec![aide]);
        l
    }

    fn dessiner(&self) {
        let t = rustix::termios::tcgetwinsize(std::io::stdout()).ok();
        let t = t.filter(|t| t.ws_col > 0 && t.ws_row > 0);
        let (w, h) = t.map_or((LARGEUR, 24), |t| (t.ws_col.into(), t.ws_row.into()));
        let sans = std::env::var_os("NO_COLOR").is_some_and(|v| !v.is_empty());
        let l = self.lignes(w, h);
        let l: Vec<String> = l.iter().map(|l| peindre(l, w, !sans) + "\x1b[K").collect();
        // D'un seul coup, sans effacer d'abord : pas de clignotement.
        print!("\x1b[H{}\x1b[J", l.join("\r\n"));
        let _ = std::io::stdout().flush();
    }
}

async fn suivre(
    api: &ApiClient,
    ns: Option<&str>,
    ouvert: Option<String>,
    premier: Value,
) -> ExitCode {
    let signaux = [
        SignalKind::terminate(),
        SignalKind::hangup(),
        SignalKind::window_change(),
    ]
    .map(signal);
    let [Ok(mut fin), Ok(mut parti), Ok(mut taille)] = signaux else {
        return fail("signaux indisponibles");
    };
    let seul = ouvert.is_some();
    let mut avant = Some(premier);
    let mut s = Suivi {
        vue: vue(None, avant.as_ref().unwrap_or(&Value::Null)),
        noeuds: noeuds(api, &[]).await,
        courbes: None,
        ouvert,
        choisi: None,
        tri: Tri::Nom,
        erreur: None,
    };
    trier(&mut s.vue, s.tri);
    let Some(ecran) = Plein::enter() else {
        return fail("ce terminal ne se laisse pas régler : essayez `--une-fois`");
    };
    let mut clavier = clavier();
    let mut rythme = tokio::time::interval(RYTHME);
    rythme.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // Le premier relevé vient d'être lu.
    rythme.tick().await;
    let mut tour = 0u32;
    loop {
        if s.courbes.is_none() || tour.is_multiple_of(COURBES) {
            let cle = s.ouvert.clone().unwrap_or_default();
            // Vide plutôt qu'absent : pas de nouvelle demande à chaque touche.
            s.courbes = Some(historique(api, &cle).await.unwrap_or_default());
        }
        s.dessiner();
        tokio::select! {
            _ = rythme.tick() => {
                tour = tour.wrapping_add(1);
                match mesures(api, ns).await {
                    Ok(v) => {
                        s.vue = vue(avant.as_ref(), &v);
                        trier(&mut s.vue, s.tri);
                        avant = Some(v);
                        s.erreur = None;
                    }
                    Err(e) => {
                        s.erreur = Some(e);
                        avant = None;
                    }
                }
                if tour.is_multiple_of(5) && s.vue.machine.is_some() {
                    s.noeuds = noeuds(api, &s.noeuds).await;
                }
            }
            t = clavier.recv() => {
                let mut l = t.unwrap_or_else(|| vec![Touche::Quitter]).into_iter();
                // Ouvert directement : il n'y a pas d'écran où revenir.
                let continuer = l.all(|t| !(seul && t == Touche::Retour) && s.touche(t));
                if !continuer {
                    break;
                }
            }
            _ = taille.recv() => {}
            _ = fin.recv() => break,
            _ = parti.recv() => break,
        }
    }
    drop(ecran);
    ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
    use super::*;

    fn releve(a_ms: u64, instance: &str, cpu_us: u64) -> Value {
        json!({
            "a_ms": a_ms,
            "verrouille": false,
            "machine": {
                "nom": "dsm01", "coeurs": 4, "cpu": [a_ms / 40, a_ms / 10],
                "memoire": [5u64 << 30, 8u64 << 30], "disque": [34u64 << 30, 60u64 << 30],
                "charge": 0.8, "soucis": [["W1602", "le câble perd des données"], ["R1601", "sdb en panne"]],
            },
            "services": [
                {
                    "namespace": "perso", "nom": "web", "pretes": 1, "attend": false, "arrete": false,
                    "cpu_max": 500, "memoire_max": 512u64 << 20,
                    "mesure": {
                        "instances": { instance: {
                            "cpu_us": cpu_us, "memoire": 500u64 << 20, "recu": cpu_us, "envoye": 0,
                        }},
                        "disque": null, "relances": 3,
                    },
                },
                {
                    "namespace": "perso", "nom": "base", "pretes": 0, "attend": false, "arrete": true,
                    "cpu_max": 0, "memoire_max": 1u64 << 30,
                    "mesure": { "instances": {}, "disque": [1u64 << 30, 2u64 << 30], "relances": 0 },
                },
            ],
        })
    }

    fn texte(l: &[Ligne]) -> String {
        let l = l.iter().map(|l| peindre(l, usize::MAX, false));
        l.collect::<Vec<_>>().join("\n")
    }

    #[test]
    fn rates_come_from_two_readings() {
        let a = releve(10_000, "w1", 1_000_000);
        let v = vue(Some(&a), &releve(12_000, "w1", 2_000_000));
        assert_eq!(v.cpu, Some(0.25));
        let web = &v.services[0];
        assert_eq!((web.cpu, web.recu), (Some(0.5), Some(500_000)));
        assert_eq!((web.etat, v.services[1].etat), ("prêt", "arrêté"));
        assert_eq!((v.services[1].cpu, v.services[1].memoire), (None, None));
        // Instance remplacée : ni négatif, ni pic.
        let v = vue(Some(&a), &releve(12_000, "w2", 200_000));
        assert_eq!(v.services[0].cpu, Some(0.1));
        assert_eq!(vue(None, &a).services[0].cpu, None);
    }

    #[test]
    fn screen_names_the_worst_first() {
        let a = releve(10_000, "w1", 1_000_000);
        let mut v = vue(Some(&a), &releve(12_000, "w1", 2_000_000));
        let noeuds = [
            json!({ "nom": "ionos", "presente": true, "aller_retour_ms": 24, "cpu": 0.03, "sante": {
                "nom": "ionos", "coeurs": 2, "cpu": [1, 2], "memoire": [1u64 << 29, 2u64 << 30],
                "disque": null, "charge": 0.1, "soucis": [["W1650", "mémoire pleine\u{1b}"]],
            }}),
            json!({ "nom": "vps", "presente": true, "sante": { "etat": "probleme" } }),
            json!({ "nom": "pc\x1b[2J", "presente": false, "vue_il_y_a": 10_800 }),
        ];
        let autour = Autour {
            noeuds: &noeuds,
            ..Autour::default()
        };
        let t = texte(&entete(&v, &autour));
        assert!(
            t.contains("sdb en panne (R1601) et 1 autre : `sudo ruche doctor`"),
            "{t}"
        );
        assert!(
            t.contains("CPU 25,0 %") && t.contains("mémoire 5/8 Gio"),
            "{t}"
        );
        assert!(
            t.contains("absente depuis 3 h") && !t.contains('\x1b'),
            "{t}"
        );
        assert!(
            t.contains("présente, 24 ms   CPU 3,0 %   mémoire 512 Mio/2 Gio   ⚠ mémoire"),
            "{t}"
        );
        assert!(t.contains("vps   présente   ⚠ un problème"), "{t}");
        trier(&mut v, Tri::Nom);
        let t = texte(&tableau(&v, &autour));
        let l: Vec<&str> = t.lines().collect();
        assert!(
            l[1].starts_with("perso/base  arrêté") && l[1].contains("1/2 Gio"),
            "{t}"
        );
        assert!(
            l[2].contains("50,0 %") && l[2].contains("500/512 Mio"),
            "{t}"
        );
        assert!(l[2].contains("488,2 Kio/s") && l[2].ends_with(" 3"), "{t}");
        trier(&mut v, Tri::Cpu);
        assert_eq!(v.services[0].nom, "web");
    }

    #[test]
    fn curves_keep_peaks_and_holes() {
        let mut p = vec![0; 1440];
        p[700] = 800;
        p[1439] = TROU;
        let t = tranches(&p, 100);
        assert!(t.len() <= 100 && t.contains(&Some(800)), "{t:?}");
        assert_eq!(courbe(&[0, 4, 8, TROU], None, 10, 1), ["▁▄█ "]);
        assert_eq!(courbe(&[4, 8], None, 10, 2), [" █", "██"]);
        assert_eq!(courbe(&[], None, 10, 1), [""]);
        assert_eq!(courbe(&[1000], Some(4000), 10, 1), ["▂"]);
        assert_eq!(tranches(&[TROU, TROU, 5], 2), [None, Some(5)]);
    }

    #[test]
    fn detail_shows_a_day() {
        let a = releve(10_000, "w1", 1_000_000);
        let v = vue(Some(&a), &releve(12_000, "w1", 2_000_000));
        let h = Historique {
            points: vec![[250, 1 << 20, 0, 2048]; 1440],
            pas: 60,
        };
        let l = detail(&v.services[0], Some(&h), 80);
        let t = texte(&l);
        assert!(t.contains("3 relances en 24 h"), "{t}");
        assert!(t.contains("50,0 % sur 50,0 %   au plus 25,0 %"), "{t}");
        assert!(
            t.contains("au plus 1 Gio") && t.contains("au plus 2 Kio/s"),
            "{t}"
        );
        assert!(
            t.contains("il y a 24 h") && t.ends_with("maintenant"),
            "{t}"
        );
        assert!(t.lines().all(|l| l.chars().count() <= 80), "{t}");
        assert!(texte(&detail(&v.services[1], None, 80)).contains("pas encore de courbe"));
    }

    #[test]
    fn screen_never_overflows() {
        let mut v = vue(None, &releve(0, "w1", 0));
        let web = v.services[0].clone();
        v.services = (0..50)
            .map(|i| Service {
                nom: format!("web{i:02}"),
                ..web.clone()
            })
            .collect();
        let mut s = Suivi {
            vue: v,
            noeuds: vec![],
            courbes: None,
            ouvert: None,
            choisi: None,
            tri: Tri::Nom,
            erreur: None,
        };
        for _ in 0..40 {
            assert!(s.touche(Touche::Bas));
        }
        for (w, h) in [(40, 12), (200, 50), (10, 3), (1, 1)] {
            let l = s.lignes(w, h);
            assert!(l.len() <= h.max(2), "{w}x{h} : {}", l.len());
            assert!(l.iter().all(|l| peindre(l, w, false).chars().count() <= w));
        }
        assert!(
            texte(&s.lignes(100, 12)).contains("web40"),
            "choisi visible"
        );
        s.touche(Touche::Ouvrir);
        assert_eq!(s.ouvert.as_deref(), Some("perso/web40"));
        s.touche(Touche::Retour);
        assert!(s.ouvert.is_none() && !s.touche(Touche::Quitter));
    }

    #[test]
    fn keys_and_escape_sequences() {
        use Touche::*;
        assert_eq!(touches(b"\x1b[A\x1bOB\r"), [Haut, Bas, Ouvrir]);
        assert_eq!(touches(b"\x1b"), [Retour]);
        assert_eq!(touches(b"\x1b[5~c"), [Trier(Tri::Cpu)]);
        assert_eq!(touches(b"xq"), [Quitter]);
        assert_eq!(touches(b"\x1b["), []);
    }
}
