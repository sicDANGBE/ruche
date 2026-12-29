//! Du dossier de données jusqu'au disque physique.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::Theme::Disque;
use super::machine::{Machine, Quoi, Sonde, Sortie};
use super::{Bilan, Constat, GUIDE, duree, nombre, taille};

pub const JOUR: u64 = 86_400;
/// En dessous, une écriture de Ruche peut échouer d'un instant à l'autre.
const VIDE: u64 = 64 << 20;

/// Une ligne du journal du noyau.
#[derive(Debug, Clone)]
struct Ligne {
    /// Secondes depuis 1970.
    at: u64,
    texte: String,
}

/// Ce que le noyau a dit depuis 7 jours, ou depuis le démarrage.
#[derive(Debug, Default)]
pub struct Noyau(Vec<Ligne>);

impl Noyau {
    pub fn lire(m: &Machine) -> Result<Self, String> {
        if !m.root {
            return Err("journal du noyau réservé à root".into());
        }
        let args = [
            "-k",
            "-o",
            "short-unix",
            "--since=-7days",
            "--no-pager",
            "-q",
        ];
        let long = m.lancer("journalctl", &args).map(|s| s.texte);
        if let Ok(t) = &long
            && !t.trim().is_empty()
        {
            // `1798390000.123456 dsm01 kernel: texte`
            let lignes = t.lines().filter_map(|l| {
                let (at, reste) = l.split_once(' ')?;
                Some(Ligne {
                    at: at.split('.').next()?.parse().ok()?,
                    texte: reste.split_once("kernel: ")?.1.to_owned(),
                })
            });
            return Ok(Noyau(lignes.collect()));
        }
        // Sans journald : seulement depuis le démarrage.
        let court = m
            .lancer("dmesg", &[])
            .map_err(|e| long.err().unwrap_or(e))?;
        let marche = m.lire("/proc/uptime").unwrap_or_default();
        let marche: f64 = marche
            .split(' ')
            .next()
            .and_then(|u| u.parse().ok())
            .unwrap_or(0.0);
        let depart = m.maintenant().saturating_sub(marche as u64);
        // `[  123.456789] texte`
        let lignes = court.texte.lines().filter_map(|l| {
            let (at, texte) = l.strip_prefix('[')?.split_once("] ")?;
            Some(Ligne {
                at: depart + at.trim().parse::<f64>().ok()? as u64,
                texte: texte.to_owned(),
            })
        });
        Ok(Noyau(lignes.collect()))
    }

    /// Conteneurs tués par manque de mémoire : quand, et quelle instance.
    pub fn tues(&self) -> Vec<(u64, String)> {
        let un = |l: &Ligne| {
            let r = l.texte.split_once("oom-kill:")?.1;
            let cg = r.split_once("task_memcg=")?.1.split(',').next()?;
            let id = cg.strip_prefix("/ruche/")?;
            // `eq.<équipe>` et `pr.<projet>` portent un point, une instance jamais.
            let id = id.split('/').find(|p| !p.contains('.'))?;
            Some((l.at, id.to_owned()))
        };
        self.0.iter().filter_map(un).collect()
    }

    fn quand(&self, f: impl Fn(&str) -> bool) -> Vec<u64> {
        let l = self.0.iter().filter(|l| f(&l.texte));
        l.map(|l| l.at).collect()
    }

    /// Erreurs d'entrée/sortie du disque `nom`, partitions comprises.
    fn erreurs(&self, nom: &str) -> Vec<u64> {
        let dit = |t: &str| {
            // Un effacement refusé (TRIM) ne perd rien.
            if t.contains("(DISCARD)") {
                return false;
            }
            let erreur = [
                "I/O error",
                "critical medium error",
                "critical target error",
            ];
            let qui = erreur.iter().any(|e| t.contains(e)) && t.contains("dev ");
            qui && t.split_once("dev ").is_some_and(|(_, r)| du_disque(r, nom))
        };
        let directes = self.quand(|t| dit(t) && !t.contains("Buffer I/O"));
        // Une même lecture ratée donne souvent les deux.
        match directes.is_empty() {
            true => self.quand(dit),
            false => directes,
        }
    }

    /// Dernier montage du périphérique `nom`, s'il est encore au journal.
    fn monte(&self, nom: &str) -> Option<u64> {
        let dit = format!("({nom}): mounted filesystem");
        self.quand(|t| t.contains(&dit)).into_iter().max()
    }

    /// Erreurs de transmission du port `ata3`.
    fn cable(&self, port: &str) -> Vec<u64> {
        self.quand(|t| {
            let ici = t.strip_prefix(port).is_some_and(|r| {
                // `ata3: ` ou `ata3.00: `, pas `ata31`.
                r.starts_with(':') || r.starts_with('.')
            });
            ici && ["ICRC", "BadCRC"].iter().any(|e| t.contains(e))
        })
    }
}

/// `sdb1, sector 5` parle de `sdb` ; `sdbc` non.
fn du_disque(texte: &str, nom: &str) -> bool {
    let mot = |c: char| c.is_ascii_alphanumeric() || c == '-';
    let dev = texte.split(|c| !mot(c)).next().unwrap_or("");
    let Some(reste) = dev.strip_prefix(nom) else {
        return false;
    };
    // `nvme0n1p2` : le nom finit par un chiffre, la partition commence par `p`.
    let reste = match nom.ends_with(|c: char| c.is_ascii_digit()) {
        true if reste.is_empty() => return true,
        true => match reste.strip_prefix('p') {
            Some(r) if !r.is_empty() => r,
            _ => return false,
        },
        false => reste,
    };
    reste.bytes().all(|b| b.is_ascii_digit())
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Montage {
    /// `8:17`
    dev: String,
    point: String,
    source: String,
    lecture_seule: bool,
}

/// Le montage qui porte `p`, d'après `/proc/self/mountinfo`.
fn montage(infos: &str, p: &Path) -> Option<Montage> {
    let clair = |s: &str| s.replace("\\040", " ");
    let tous = infos.lines().filter_map(|l| {
        let (avant, apres) = l.split_once(" - ")?;
        let a: Vec<&str> = avant.split(' ').collect();
        let b: Vec<&str> = apres.split(' ').collect();
        let ro = |o: &str| o.split(',').any(|o| o == "ro");
        Some(Montage {
            dev: a.get(2)?.to_string(),
            point: clair(a.get(4)?),
            source: clair(b.get(1)?),
            lecture_seule: ro(a.get(5)?) || b.get(2).is_some_and(|o| ro(o)),
        })
    });
    // À égalité, le dernier monté cache les autres.
    tous.filter(|m| p.starts_with(&m.point))
        .max_by_key(|m| m.point.len())
}

/// Un disque physique.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Physique {
    /// `sdb`, `nvme0n1`
    nom: String,
    sys: PathBuf,
}

impl Physique {
    fn usb(&self) -> bool {
        self.sys.to_string_lossy().contains("/usb")
    }

    fn virtuel(&self) -> bool {
        ["vd", "xvd"].iter().any(|v| self.nom.starts_with(v))
    }

    /// `ata3`
    fn port(&self) -> Option<String> {
        let c = self.sys.components();
        let c = c.filter_map(|c| c.as_os_str().to_str());
        let mut ports = c.filter(|c| {
            c.strip_prefix("ata")
                .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
        });
        ports.next().map(str::to_owned)
    }

    fn dit(&self) -> String {
        let sorte = if self.usb() { "disque USB" } else { "disque" };
        format!("{sorte} {}", self.nom)
    }
}

/// Dossier de `/sys` du périphérique d'un montage.
fn sys(m: &Machine, mt: &Montage) -> Option<PathBuf> {
    let direct = m.chemin(&format!("/sys/dev/block/{}", mt.dev));
    // btrfs et consorts ont un numéro qui ne mène à rien.
    let nom = mt.source.rsplit('/').next().unwrap_or("");
    let nom = m.chemin(&format!("/sys/class/block/{nom}"));
    std::fs::canonicalize(direct)
        .or_else(|_| std::fs::canonicalize(nom))
        .ok()
}

/// Descend de LVM, RAID ou LUKS jusqu'aux disques.
fn physiques(dir: &Path, fond: u8, out: &mut BTreeSet<Physique>) {
    if fond > 8 {
        return;
    }
    let dessous: Vec<_> = std::fs::read_dir(dir.join("slaves"))
        .map(|d| d.flatten().map(|e| e.path()).collect())
        .unwrap_or_default();
    if !dessous.is_empty() {
        for d in dessous {
            physiques(&std::fs::canonicalize(&d).unwrap_or(d), fond + 1, out);
        }
        return;
    }
    let disque = match (dir.join("partition").exists(), dir.parent()) {
        (true, Some(parent)) => parent,
        _ => dir,
    };
    if let Some(nom) = disque.file_name() {
        out.insert(Physique {
            nom: nom.to_string_lossy().into_owned(),
            sys: disque.into(),
        });
    }
}

/// Ce qui porte les données de Ruche.
#[derive(Debug, Default)]
struct Chaine {
    /// Périphérique du système de fichiers des données : `loop0`, `dm-1`.
    dev: String,
    /// Le fichier qui sert de disque, et le périphérique qui le porte.
    fichier: Option<(PathBuf, String)>,
    lecture_seule: bool,
    disques: BTreeSet<Physique>,
    /// Un périphérique monté n'existe plus.
    parti: Option<String>,
}

fn nom_de(dir: &Path) -> String {
    let n = dir.file_name().unwrap_or_default();
    n.to_string_lossy().into_owned()
}

fn chaine(m: &Machine, infos: &str, data: &Path) -> Result<Chaine, String> {
    let mt = montage(infos, data).ok_or("montages illisibles")?;
    let mut c = Chaine {
        lecture_seule: mt.lecture_seule,
        ..Chaine::default()
    };
    let descendre = |mt: &Montage, c: &mut Chaine| match sys(m, mt) {
        Some(d) => {
            physiques(&d, 0, &mut c.disques);
            nom_de(&d)
        }
        None => {
            if mt.source.starts_with("/dev/") && !mt.dev.starts_with("0:") {
                c.parti = Some(mt.source.clone());
            }
            String::new()
        }
    };
    let porte = sys(m, &mt).map(|d| (nom_de(&d), d.join("loop/backing_file")));
    if let Some((nom, porte)) = porte
        && let Ok(f) = std::fs::read_to_string(porte)
    {
        c.dev = nom;
        let f = PathBuf::from(f.trim_end());
        let hote = montage(infos, &f).ok_or("montages illisibles")?;
        c.lecture_seule |= hote.lecture_seule;
        let dev = descendre(&hote, &mut c);
        c.fichier = Some((f, dev));
        return Ok(c);
    }
    c.dev = descendre(&mt, &mut c);
    Ok(c)
}

/// Ce qui tient les données de Ruche, à relire d'un bout à l'autre : un fichier,
/// ou un disque.
pub fn support(m: &Machine, data: &Path) -> Option<PathBuf> {
    let c = chaine(m, &m.lire("/proc/self/mountinfo")?, data).ok()?;
    match c.fichier {
        Some((f, _)) => Some(f),
        None if c.dev.is_empty() => None,
        None => Some(Path::new("/dev").join(c.dev)),
    }
}

/// Le compteur d'erreurs de câble d'un disque. Il ne redescend jamais : seule
/// sa hausse dit que le câble est mauvais aujourd'hui.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Crc {
    pub valeur: u64,
    /// Avant la dernière hausse, et quand elle a été vue.
    avant: u64,
    hausse: u64,
}

impl Crc {
    pub fn suivre(ancien: Option<&Crc>, valeur: u64, maintenant: u64) -> Self {
        match ancien {
            Some(a) if valeur > a.valeur => Crc {
                valeur,
                avant: if a.nouvelles(maintenant) > 0 {
                    a.avant
                } else {
                    a.valeur
                },
                hausse: maintenant,
            },
            Some(a) if valeur == a.valeur => a.clone(),
            _ => Crc {
                valeur,
                avant: valeur,
                hausse: 0,
            },
        }
    }

    /// Erreurs comptées depuis un jour.
    fn nouvelles(&self, maintenant: u64) -> u64 {
        match maintenant.saturating_sub(self.hausse) < JOUR {
            true => self.valeur - self.avant,
            false => 0,
        }
    }
}

/// Ce que les disques ont répondu, demandé à tous à la fois : l'un d'eux peut
/// ne jamais répondre.
struct Lectures {
    dossier: Result<Sonde, String>,
    fichier: Option<Result<Sonde, String>>,
    smart: Vec<Option<Result<Sortie, String>>>,
}

fn lectures(m: &Machine, data: &Path, c: &Chaine, disques: &BTreeSet<Physique>) -> Lectures {
    let perdu = || Err("lecture interrompue".to_owned());
    std::thread::scope(|s| {
        let dossier = s.spawn(|| m.sonder(Quoi::Dossier, data));
        let fichier = c.fichier.as_ref();
        let fichier = fichier.map(|(f, _)| s.spawn(|| m.sonder(Quoi::Fichier, f)));
        let smart: Vec<_> = disques
            .iter()
            .map(|d| {
                (m.root && m.smart && !d.virtuel()).then(|| {
                    s.spawn(|| {
                        let dev = format!("/dev/{}", d.nom);
                        m.lancer("smartctl", &["--json=c", "-i", "-H", "-A", &dev])
                    })
                })
            })
            .collect();
        Lectures {
            dossier: dossier.join().unwrap_or_else(|_| perdu()),
            fichier: fichier.map(|f| f.join().unwrap_or_else(|_| perdu())),
            smart: smart
                .into_iter()
                .map(|t| {
                    t.map(|t| {
                        t.join()
                            .unwrap_or_else(|_| Err("lecture interrompue".into()))
                    })
                })
                .collect(),
        }
    })
}

/// Rend les dernières erreurs du journal de Ruche, si elles se lisent.
pub fn examiner(
    m: &Machine,
    data: &Path,
    noyau: &Result<Noyau, String>,
    b: &mut Bilan,
) -> Vec<ruche_journal::Entry> {
    let infos = m.lire("/proc/self/mountinfo").unwrap_or_default();
    let point = montage(&infos, data).map(|m| m.point).unwrap_or_default();
    let unite = m.chemin("/etc/systemd/system/var-lib-ruche.mount");
    if unite.exists() && data == Path::new("/var/lib/ruche") && Path::new(&point) != data {
        b.constats.push(
            Constat::new("R1614", Disque, "le disque de Ruche n'est pas monté")
                .detail(format!("{} montre le disque du système, sans vos données.", data.display()))
                .remede("branchez le disque s'il est externe, puis : `sudo systemctl start var-lib-ruche.mount`")
                .remede("si cela échoue, la raison est dans : `systemctl status var-lib-ruche.mount`"),
        );
        return vec![];
    }
    let c = match chaine(m, &infos, data) {
        Ok(c) => c,
        Err(e) => {
            b.non_vu(Disque, e);
            return vec![];
        }
    };
    // Celui du système compte aussi : Ruche en dépend.
    let mut disques = c.disques.clone();
    if let Some(d) = montage(&infos, Path::new("/")).and_then(|r| sys(m, &r)) {
        physiques(&d, 0, &mut disques);
    }
    let lu = lectures(m, data, &c, &disques);
    let depart = b.constats.len();
    match noyau {
        Err(e) => b.non_vu(Disque, format!("erreurs des disques : {e}")),
        Ok(n) => {
            for d in &disques {
                erreurs(m, d, n, c.disques.contains(d), &c, b);
            }
        }
    }
    if let Some(p) = &c.parti {
        b.constats.push(
            Constat::new("R1607", Disque, format!("le disque {p} n'est plus là"))
                .detail("Il porte les données de Ruche, et il est encore monté : débranché, ou en panne.")
                .remede("arrêtez tout, données gardées : `sudo ruche uninstall`")
                .remede("rebranchez-le ailleurs, sur un port USB du boîtier s'il est externe, puis relancez `ruche install`"),
        );
    }
    let cause = b.constats[depart..]
        .iter()
        .any(|c| ["R1601", "R1607"].contains(&c.code));
    place(m, data, &c, &lu, noyau.as_ref().ok(), cause, b);
    systeme_de_fichiers(m, &c, b);
    let vide = BTreeMap::new();
    let crc = lu.dossier.as_ref().map_or(&vide, |s| &s.crc);
    for (d, r) in disques.iter().zip(lu.smart) {
        smart(m, d, r, noyau.as_ref().ok(), crc, b);
    }
    let noms: Vec<_> = disques.iter().map(|d| d.nom.as_str()).collect();
    if b.constats.len() == depart && noyau.is_ok() {
        b.bien(Disque, format!("aucune erreur sur {}", noms.join(", ")));
    }
    lu.dossier.map(|s| s.erreurs).unwrap_or_default()
}

fn erreurs(m: &Machine, d: &Physique, n: &Noyau, donnees: bool, c: &Chaine, b: &mut Bilan) {
    let vues = n.erreurs(&d.nom);
    let Some(derniere) = vues.iter().max() else {
        return;
    };
    let age = m.maintenant().saturating_sub(*derniere);
    let recent = age < JOUR;
    let porte = match (&c.fichier, donnees) {
        (Some((f, _)), true) => format!("Il porte les données de Ruche ({}).", f.display()),
        (None, true) => "Il porte les données de Ruche.".into(),
        (_, false) => "Il porte le système, pas les données de Ruche.".into(),
    };
    let titre = match recent {
        true => format!("le {} renvoie des erreurs", d.dit()),
        false => format!("le {} a renvoyé des erreurs cette semaine", d.dit()),
    };
    let mut constat = Constat::new(if recent { "R1601" } else { "W1601" }, Disque, titre)
        .detail(porte)
        .detail(format!(
            "{} dans le journal du noyau, la dernière il y a {}.",
            nombre(vues.len(), "erreur", "erreurs"),
            duree(age)
        ));
    if d.port().is_some_and(|p| !n.cable(&p).is_empty()) {
        constat = constat.detail(
            "Le câble perd aussi des données : il est peut-être seul en cause, essayez-en un autre.",
        );
    }
    b.constats.push(if donnees {
        constat
            .remede("arrêtez tout, services compris, données gardées : `sudo ruche uninstall`")
            .remede(format!(
                "copiez les données sur un autre disque avant tout essai : {GUIDE}#disque-en-panne"
            ))
    } else {
        constat.remede(format!(
            "sauvegardez la machine, puis remplacez ce disque : {GUIDE}#disque-en-panne"
        ))
    });
}

/// La place, et la cause d'une lecture impossible quand le disque physique
/// n'a rien dit.
fn place(
    m: &Machine,
    data: &Path,
    c: &Chaine,
    lu: &Lectures,
    n: Option<&Noyau>,
    cause: bool,
    b: &mut Bilan,
) {
    let mut plein = false;
    if let (Some((f, _)), Some(Ok(s))) = (&c.fichier, &lu.fichier)
        && s.a_prendre > 0
        && s.libre < s.a_prendre
    {
        plein = s.libre < VIDE;
        let vu = format!(
            "{} peut encore grossir de {}, mais son disque n'a plus que {} libres.",
            f.display(),
            taille(s.a_prendre),
            taille(s.libre)
        );
        b.constats.push(if plein {
            Constat::new("R1603", Disque, "le disque qui porte le fichier de Ruche est plein")
                .detail(vu)
                .detail("Les écritures de Ruche échouent avec « os error 5 », comme pour un disque en panne.")
                .remede("libérez de la place sur ce disque")
                .remede(format!("puis réparez, car libérer ne suffit pas : {GUIDE}#disque-hôte-plein"))
        } else {
            Constat::new("W1603", Disque, "le disque qui porte le fichier de Ruche peut se remplir")
                .detail(vu)
                .detail("S'il se remplit, les services s'arrêtent sur des erreurs de disque.")
                .remede("libérez de la place, ou réservez-la tant qu'il en reste assez : ".to_owned()
                    + &format!("`sudo fallocate -l $(stat -c %s {0}) {0}`", f.display()))
        });
    }
    let s = match &lu.dossier {
        Ok(s) if s.absent => return,
        Ok(s) => s,
        Err(e) if cause => return b.non_vu(Disque, format!("place des données : {e}")),
        Err(e) => {
            b.constats.push(
                Constat::new("R1607", Disque, "le disque de Ruche ne répond pas")
                    .detail(format!("Lire {} : {e} après 5 s.", data.display()))
                    .remede("redémarrez la machine ; si cela revient, remplacez le disque")
                    .remede(format!("{GUIDE}#disque-en-panne")),
            );
            return;
        }
    };
    remplissage(s, b);
    if !m.root {
        return b.non_vu(Disque, "lecture des données : réservée à root");
    }
    let boucle = n.map(|n| n.erreurs(&c.dev)).unwrap_or_default();
    let il_y_a = |a: u64| m.maintenant().saturating_sub(a);
    // `loop0` est un nom qui resert : avant le dernier montage, c'était
    // peut-être un autre fichier, sur un autre disque.
    let monte = n.and_then(|n| n.monte(&c.dev)).unwrap_or(0);
    let (avant, boucle): (Vec<u64>, Vec<u64>) = boucle.into_iter().partition(|a| *a < monte);
    let derniere = |l: &[u64]| l.iter().max().map(|a| il_y_a(*a)).filter(|a| *a < JOUR);
    let recentes = derniere(&boucle);
    if let (Some(age), None, None) = (derniere(&avant), recentes, &s.illisible)
        && !cause
        && !plein
    {
        b.constats.push(
            Constat::new("W1601", Disque, "erreurs de lecture avant le dernier montage du disque de Ruche")
                .detail(format!(
                    "{} sur {}, la dernière il y a {} ; aucune depuis le montage, il y a {}.",
                    nombre(avant.len(), "erreur", "erreurs"),
                    c.dev,
                    duree(age),
                    duree(il_y_a(monte))
                ))
                .detail("Si Ruche était alors sur un autre disque, elles viennent de lui, et celui-ci n'est pas en cause.")
                .remede("si vous n'avez pas changé de disque, copiez les données : ".to_owned() + GUIDE + "#disque-en-panne")
                .remede("pour en avoir le cœur net : `sudo ruche test disque --complet` relit tout"),
        );
    }
    if !cause && !plein && (s.illisible.is_some() || recentes.is_some()) {
        let vu = match &s.illisible {
            Some(e) => format!("Lecture refusée : {e}."),
            None => format!(
                "{} sur {} dans le journal du noyau, la dernière il y a {}.",
                nombre(boucle.len(), "erreur", "erreurs"),
                c.dev,
                duree(recentes.unwrap_or(0))
            ),
        };
        b.constats.push(
            Constat::new("R1601", Disque, "les données de Ruche se lisent mal")
                .detail(vu)
                .detail("Aucun disque physique ne s'en plaint : le fichier ou son système de fichiers est abîmé.")
                .remede("arrêtez tout, données gardées : `sudo ruche uninstall`")
                .remede(format!("copiez puis réparez : {GUIDE}#disque-en-panne")),
        );
    }
}

/// Vrai si plus de `part` % de `total` est pris. La même règle pour le disque de
/// Ruche et pour les disques de sauvegarde.
pub fn pris_a_plus_de(part: u64, libre: u64, total: u64) -> bool {
    let pris = u128::from(total.saturating_sub(libre));
    pris * 100 > u128::from(total) * u128::from(part)
}

fn remplissage(s: &Sonde, b: &mut Bilan) {
    if s.total == 0 {
        return;
    }
    let plus_de = |part| pris_a_plus_de(part, s.libre, s.total);
    let vu = format!("{} libres sur {}", taille(s.libre), taille(s.total));
    let (code, titre) = if plus_de(97) {
        ("R1605", "l'espace de Ruche est plein")
    } else if plus_de(90) {
        ("W1605", "l'espace de Ruche est presque plein")
    } else {
        return b.bien(Disque, vu);
    };
    b.constats.push(
        Constat::new(code, Disque, titre)
            .detail(format!("{vu}."))
            .remede("agrandissez-le, sans rien arrêter : `sudo ruche install --taille <taille>` (pour LVM : `lvextend -r`)"),
    );
}

fn systeme_de_fichiers(m: &Machine, c: &Chaine, b: &mut Bilan) {
    let porteur = c.fichier.as_ref().map(|(_, d)| d.as_str());
    let abimes: Vec<String> = [Some(c.dev.as_str()), porteur]
        .into_iter()
        .flatten()
        .filter(|d| !d.is_empty())
        .filter_map(|d| {
            let n = m.lire(&format!("/sys/fs/ext4/{d}/errors_count"))?;
            (n.parse::<u64>().ok()? > 0).then(|| {
                format!("{d} : {n} erreurs notées par ext4 depuis sa dernière vérification.")
            })
        })
        .collect();
    if abimes.is_empty() && !c.lecture_seule {
        return;
    }
    let titre = match c.lecture_seule {
        true => "le disque de Ruche est passé en lecture seule",
        false => "le système de fichiers de Ruche est abîmé",
    };
    let mut constat = Constat::new("R1604", Disque, titre);
    constat.details = abimes;
    if c.lecture_seule {
        constat = constat.detail("Le noyau le fait pour protéger les données après une erreur.");
    }
    b.constats.push(
        constat
            .remede("s'il y a aussi une erreur de disque ci-dessus, traitez-la d'abord")
            .remede("arrêtez tout, données gardées : `sudo ruche uninstall`")
            .remede(format!(
                "copiez, puis vérifiez la copie avec e2fsck : {GUIDE}#système-de-fichiers-abîmé"
            )),
    );
}

fn smart(
    m: &Machine,
    d: &Physique,
    r: Option<Result<Sortie, String>>,
    n: Option<&Noyau>,
    connus: &BTreeMap<String, Crc>,
    b: &mut Bilan,
) {
    if d.virtuel() {
        return b.bien(
            Disque,
            format!("{} est virtuel : son état relève de l'hébergeur", d.nom),
        );
    }
    let port = d.port();
    let recentes: Vec<u64> = match (&port, n) {
        (Some(p), Some(n)) => n.cable(p),
        _ => vec![],
    };
    let mut crc = None;
    let mut nouvelles = 0;
    match r {
        // Contrôle régulier entre deux lectures de SMART.
        None if m.root => {}
        None => b.non_vu(Disque, format!("SMART de {} : réservé à root", d.nom)),
        Some(Err(e)) if e.contains("pas installé") => b.non_vu(
            Disque,
            format!("SMART de {} : installez le paquet `smartmontools`", d.nom),
        ),
        Some(Err(e)) => b.non_vu(Disque, format!("SMART de {} : {e}", d.nom)),
        Some(Ok(s)) => {
            let v: Value = serde_json::from_str(&s.texte).unwrap_or_default();
            crc = lire_smart(&v, d, b);
            if let (Some(n), Some(serie)) = (crc, v["serial_number"].as_str()) {
                let c = Crc::suivre(connus.get(serie), n, m.maintenant());
                nouvelles = c.nouvelles(m.maintenant());
                b.crc.insert(serie.into(), c);
            }
        }
    }
    let ancien = crc.filter(|n| *n > 0);
    let derniere = recentes.iter().max();
    if derniere.is_some() || nouvelles > 0 {
        let mut constat = Constat::new(
            "W1602",
            Disque,
            format!("le câble du {} perd des données en route", d.dit()),
        );
        if let Some(derniere) = derniere {
            constat = constat.detail(format!(
                "{} de transmission cette semaine, la dernière il y a {}.",
                nombre(recentes.len(), "erreur", "erreurs"),
                duree(m.maintenant().saturating_sub(*derniere))
            ));
        }
        if nouvelles > 0 {
            constat = constat.detail(format!(
                "{} depuis hier, d'après le disque.",
                nombre(nouvelles as usize, "erreur nouvelle", "erreurs nouvelles")
            ));
        }
        if let Some(n) = ancien {
            constat = constat.detail(format!("{n} erreurs CRC en tout, d'après le disque."));
        }
        b.constats
            .push(constat.remede("machine éteinte, rebranchez ou changez le câble SATA"));
    } else if let Some(n) = ancien {
        b.bien(
            Disque,
            format!(
                "{} : {n} erreurs CRC en tout, aucune au journal depuis 7 jours (ce compteur ne redescend jamais)",
                d.nom
            ),
        );
    }
}

/// Juge une réponse de `smartctl` ; rend le compteur d'erreurs du câble.
fn lire_smart(v: &Value, d: &Physique, b: &mut Bilan) -> Option<u64> {
    let table = v["ata_smart_attributes"]["table"].as_array();
    let nvme = &v["nvme_smart_health_information_log"];
    if table.is_none() && nvme.is_null() && v["smart_status"]["passed"].is_null() {
        let pourquoi = if d.usb() {
            "l'adaptateur USB ne le transmet pas"
        } else {
            "ce disque ne le donne pas"
        };
        b.non_vu(Disque, format!("SMART de {} : {pourquoi}", d.nom));
        return None;
    }
    let brut = |id: u64| {
        let a = table?.iter().find(|a| a["id"] == id)?;
        a["raw"]["value"].as_u64()
    };
    let mut usure = Vec::new();
    let secteurs = brut(197).unwrap_or(0).max(brut(198).unwrap_or(0));
    if secteurs > 0 {
        usure.push(format!(
            "{secteurs} secteurs illisibles ou en attente de remplacement."
        ));
    }
    if let Some(p) = nvme["percentage_used"].as_u64().filter(|p| *p >= 90) {
        usure.push(format!("Usure : {p} % de sa durée de vie prévue."));
    }
    if let Some(n) = nvme["media_errors"].as_u64().filter(|n| *n > 0) {
        usure.push(format!("{n} erreurs de lecture ou d'écriture internes."));
    }
    let chaud = if nvme.is_null() { 60 } else { 80 };
    let degres = v["temperature"]["current"].as_u64();
    if let Some(t) = degres.filter(|t| *t >= chaud) {
        usure.push(format!("{t} °C : trop chaud."));
    }
    let condamne = v["smart_status"]["passed"] == false
        || nvme["critical_warning"].as_u64().is_some_and(|w| w > 0);
    if condamne || !usure.is_empty() {
        let (code, titre) = match condamne {
            true => ("R1606", format!("le {} annonce sa panne", d.dit())),
            false => (
                "W1606",
                format!("le {} donne des signes de fatigue", d.dit()),
            ),
        };
        let mut c = Constat::new(code, Disque, titre);
        c.details = usure;
        if condamne {
            c = c.detail("Son propre contrôle (SMART) échoue.");
        }
        b.constats
            .push(c.remede("sauvegardez vos données maintenant, puis prévoyez son remplacement"));
    } else {
        let t = degres.map_or(String::new(), |t| format!(", {t} °C"));
        b.bien(Disque, format!("{} se dit sain{t}", d.nom));
    }
    brut(199)
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::symlink;

    use super::*;
    use crate::sante::Theme;

    const DATA: &str = "/var/lib/ruche";
    const SMART: &str = "smartctl --json=c -i -H -A /dev/";
    const NOYAU: &str = "journalctl -k -o short-unix --since=-7days --no-pager -q";
    const SAIN: &str = r#"{"smart_status":{"passed":true},"temperature":{"current":34},
        "ata_smart_attributes":{"table":[{"id":199,"raw":{"value":20}}]}}"#;

    /// dsm01 : système sur sda (SATA), données dans un fichier sur sdb (USB).
    struct Dsm01 {
        d: tempfile::TempDir,
        m: Machine,
        noyau: String,
    }

    impl Dsm01 {
        fn new() -> Self {
            let d = tempfile::tempdir().unwrap();
            let r = d.path().to_owned();
            let ecrire = |p: &str, t: &str| {
                let p = r.join(p);
                std::fs::create_dir_all(p.parent().unwrap()).unwrap();
                std::fs::write(p, t).unwrap();
            };
            let sda = "sys/devices/pci0/ata1/host0/block/sda";
            let sdb = "sys/devices/pci0/usb2/2-1/host4/block/sdb";
            ecrire(&format!("{sda}/sda2/partition"), "2");
            ecrire(&format!("{sdb}/sdb1/partition"), "1");
            ecrire(
                "sys/devices/virtual/block/loop0/loop/backing_file",
                "/srv/ssd/ruche.img\n",
            );
            ecrire(
                "proc/self/mountinfo",
                "22 1 8:2 / / rw,relatime shared:1 - ext4 /dev/sda2 rw,errors=remount-ro\n\
                 30 22 8:17 / /srv/ssd rw shared:2 - ext4 /dev/sdb1 rw\n\
                 31 22 7:0 / /var/lib/ruche rw shared:3 - ext4 /dev/loop0 rw,prjquota\n",
            );
            for (dev, p) in [
                ("8:2", format!("{sda}/sda2")),
                ("8:17", format!("{sdb}/sdb1")),
                ("7:0", "sys/devices/virtual/block/loop0".into()),
            ] {
                std::fs::create_dir_all(r.join("sys/dev/block")).unwrap();
                symlink(r.join(p), r.join("sys/dev/block").join(dev)).unwrap();
            }
            let mut m = Machine::fausse(&r);
            m.repond(&format!("{SMART}sda"), Ok(SAIN));
            m.repond(
                &format!("{SMART}sdb"),
                Ok(r#"{"smartctl":{"exit_status":2}}"#),
            );
            let mut s = Dsm01 {
                d,
                m,
                noyau: String::new(),
            };
            s.sonde("dossier", DATA, r#"{"libre":50,"total":100}"#);
            s.sonde(
                "fichier",
                "/srv/ssd/ruche.img",
                r#"{"libre":900,"total":1000}"#,
            );
            s.dit(60, "usb 2-1: new SuperSpeed USB device");
            s
        }

        fn sonde(&mut self, quoi: &str, p: &str, r: &str) {
            self.m.repond(&format!("ruche __sante {quoi} {p}"), Ok(r));
        }

        fn dit(&mut self, il_y_a: u64, texte: &str) {
            let at = self.m.maintenant() - il_y_a;
            self.noyau += &format!("{at}.123456 dsm01 kernel: {texte}\n");
        }

        fn bilan(&mut self) -> Bilan {
            self.m.repond(NOYAU, Ok(&self.noyau));
            let mut b = Bilan::default();
            examiner(&self.m, Path::new(DATA), &Noyau::lire(&self.m), &mut b);
            b
        }
    }

    fn codes(b: &Bilan) -> Vec<&str> {
        b.constats.iter().map(|c| c.code).collect()
    }

    #[test]
    fn healthy_machine_has_nothing_to_say() {
        let b = Dsm01::new().bilan();
        assert!(b.constats.is_empty(), "{b:?}");
        assert!(
            b.bien
                .contains(&(Theme::Disque, "aucune erreur sur sda, sdb".into())),
            "{b:?}"
        );
        // sdb est muet, et cela se dit.
        assert_eq!(b.non_vus.len(), 1, "{b:?}");
        assert!(b.non_vus[0].1.contains("adaptateur USB"), "{b:?}");
        // Le compteur de sda ne redescendra jamais : pas une alarme.
        assert!(
            b.bien
                .iter()
                .any(|(_, t)| t.contains("20 erreurs CRC en tout")),
            "{b:?}"
        );
    }

    #[test]
    fn usb_disk_with_io_errors_is_the_cause() {
        let mut t = Dsm01::new();
        t.dit(
            7200,
            "I/O error, dev sdb, sector 2048 op 0x0:(READ) flags 0x0 phys_seg 1 prio class 0",
        );
        t.dit(
            121,
            "blk_update_request: I/O error, dev sdb, sector 9 op 0x1:(WRITE)",
        );
        t.dit(
            121,
            "Buffer I/O error on dev sdb1, logical block 1, lost sync page write",
        );
        t.dit(120, "I/O error, dev loop0, sector 5 op 0x1:(WRITE)");
        t.sonde(
            "dossier",
            DATA,
            r#"{"libre":50,"total":100,"illisible":"Input/output error (os error 5)"}"#,
        );
        let b = t.bilan();
        assert_eq!(codes(&b), ["R1601"], "{b:?}");
        let c = &b.constats[0];
        assert_eq!(c.titre, "le disque USB sdb renvoie des erreurs");
        assert!(c.details[0].contains("/srv/ssd/ruche.img"), "{c:?}");
        assert!(
            c.details[1].starts_with("2 erreurs") && c.details[1].contains("2 min"),
            "{c:?}"
        );
    }

    #[test]
    fn a_dead_disk_does_not_need_to_answer() {
        let mut t = Dsm01::new();
        t.m.repond(&format!("ruche __sante dossier {DATA}"), Err("fige"));
        assert_eq!(codes(&t.bilan()), ["R1607"]);
        t.dit(60, "I/O error, dev sdb, sector 9 op 0x0:(READ)");
        assert_eq!(codes(&t.bilan()), ["R1601"]);
    }

    #[test]
    fn loop_errors_with_full_host_blame_the_space() {
        let mut t = Dsm01::new();
        t.dit(120, "I/O error, dev loop0, sector 5 op 0x1:(WRITE)");
        t.sonde(
            "fichier",
            "/srv/ssd/ruche.img",
            r#"{"libre":4096,"total":9000,"a_prendre":8589934592}"#,
        );
        let b = t.bilan();
        assert_eq!(codes(&b), ["R1603"], "{b:?}");
        assert!(b.constats[0].details[0].contains("8,0 Gio"), "{b:?}");
        // Pas encore plein : prévenir avant.
        let mut t = Dsm01::new();
        t.sonde(
            "fichier",
            "/srv/ssd/ruche.img",
            r#"{"libre":4294967296,"total":9000,"a_prendre":8589934592}"#,
        );
        assert_eq!(codes(&t.bilan()), ["W1603"]);
    }

    /// Vu sur dsm01 : Ruche a quitté un SSD en panne, `loop0` a resservi.
    #[test]
    fn errors_from_before_the_mount_do_not_blame_this_disk() {
        let monte = "EXT4-fs (loop0): mounted filesystem 1a-2b r/w with ordered data mode.";
        let mut t = Dsm01::new();
        t.dit(9000, "I/O error, dev loop0, sector 5 op 0x0:(READ)");
        t.dit(8000, monte);
        let b = t.bilan();
        assert_eq!(codes(&b), ["W1601"], "{b:?}");
        assert!(
            b.constats[0].details[0].contains("il y a 2 h ; aucune"),
            "{b:?}"
        );
        assert!(!format!("{b:?}").contains("uninstall"), "{b:?}");
        // Une seule depuis : c'est bien lui.
        t.dit(60, "I/O error, dev loop0, sector 5 op 0x0:(READ)");
        let b = t.bilan();
        assert_eq!(codes(&b), ["R1601"], "{b:?}");
        assert!(b.constats[0].details[0].starts_with("1 erreur "), "{b:?}");
    }

    #[test]
    fn recent_crc_errors_name_the_cable() {
        let mut t = Dsm01::new();
        t.dit(3600, "ata1.00: error: { ICRC ABRT }");
        t.dit(3600, "ata11.00: error: { ICRC ABRT }");
        let b = t.bilan();
        assert_eq!(codes(&b), ["W1602"], "{b:?}");
        assert!(b.constats[0].titre.contains("sda"), "{b:?}");
        assert!(b.constats[0].details[0].starts_with("1 erreur "), "{b:?}");
    }

    /// Le journal du noyau a tourné, ou la machine n'a pas journald.
    #[test]
    fn a_rising_counter_names_the_cable_for_a_day() {
        let mut t = Dsm01::new();
        let avec = |n: u64| {
            SAIN.replace("20", &n.to_string())
                .replacen('{', r#"{"serial_number":"S1","#, 1)
        };
        t.m.repond(&format!("{SMART}sda"), Ok(&avec(20)));
        let b = t.bilan();
        assert!(b.constats.is_empty(), "{b:?}");
        let garde = |b: &Bilan| serde_json::json!({"libre":50,"total":100,"crc":b.crc}).to_string();
        t.sonde("dossier", DATA, &garde(&b));
        t.m.repond(&format!("{SMART}sda"), Ok(&avec(25)));
        let b = t.bilan();
        assert_eq!(codes(&b), ["W1602"], "{b:?}");
        assert!(
            b.constats[0].details[0].starts_with("5 erreurs nouvelles"),
            "{b:?}"
        );
        // Stable depuis, mais c'était il y a moins d'un jour.
        t.sonde("dossier", DATA, &garde(&b));
        assert_eq!(codes(&t.bilan()), ["W1602"]);

        let c = Crc::suivre(None, 20, 1000);
        let c = Crc::suivre(Some(&c), 25, 2000);
        let c = Crc::suivre(Some(&c), 27, 3000);
        assert_eq!((c.nouvelles(4000), c.nouvelles(3000 + JOUR)), (7, 0));
        let c = Crc::suivre(Some(&c), 28, 3000 + JOUR);
        assert_eq!(c.nouvelles(3000 + JOUR), 1);
    }

    #[test]
    fn errors_of_another_disk_and_trim_are_ignored() {
        let mut t = Dsm01::new();
        t.dit(60, "I/O error, dev sdbc, sector 2048 op 0x0:(READ)");
        t.dit(60, "I/O error, dev sdc1, sector 2048 op 0x0:(READ)");
        t.dit(
            60,
            "critical target error, dev sdb, sector 4 op 0x3:(DISCARD)",
        );
        assert!(t.bilan().constats.is_empty());
        assert!(du_disque("nvme0n1p2, sector", "nvme0n1"));
        assert!(!du_disque("nvme0n10, sector", "nvme0n1"));
    }

    #[test]
    fn old_errors_only_warn() {
        let mut t = Dsm01::new();
        t.dit(3 * JOUR, "I/O error, dev sdb, sector 9 op 0x0:(READ)");
        assert_eq!(codes(&t.bilan()), ["W1601"]);
    }

    #[test]
    fn smart_failure_and_wear() {
        for (json, code) in [
            (r#"{"smart_status":{"passed":false}}"#, "R1606"),
            (
                r#"{"ata_smart_attributes":{"table":[{"id":197,"raw":{"value":8}}]}}"#,
                "W1606",
            ),
            (
                r#"{"nvme_smart_health_information_log":{"percentage_used":96}}"#,
                "W1606",
            ),
            (
                r#"{"nvme_smart_health_information_log":{"critical_warning":4}}"#,
                "R1606",
            ),
            (
                r#"{"smart_status":{"passed":true},"temperature":{"current":71}}"#,
                "W1606",
            ),
        ] {
            let mut t = Dsm01::new();
            t.m.repond(&format!("{SMART}sda"), Ok(json));
            assert_eq!(codes(&t.bilan()), [code], "{json}");
        }
    }

    #[test]
    fn full_or_damaged_or_read_only() {
        let mut t = Dsm01::new();
        t.sonde("dossier", DATA, r#"{"libre":2,"total":100}"#);
        assert_eq!(codes(&t.bilan()), ["R1605"]);
        // Mêmes nombres que `the_90_percent_warning_is_the_one_of_doctor`.
        t.sonde("dossier", DATA, r#"{"libre":99,"total":1000}"#);
        assert_eq!(codes(&t.bilan()), ["W1605"]);
        t.sonde("dossier", DATA, r#"{"libre":100,"total":1000}"#);
        assert_eq!(codes(&t.bilan()), [""; 0]);

        let mut t = Dsm01::new();
        let ext4 = t.d.path().join("sys/fs/ext4/loop0");
        std::fs::create_dir_all(&ext4).unwrap();
        std::fs::write(ext4.join("errors_count"), "3\n").unwrap();
        assert_eq!(codes(&t.bilan()), ["R1604"]);

        let mut t = Dsm01::new();
        let p = t.d.path().join("proc/self/mountinfo");
        let s = std::fs::read_to_string(&p).unwrap();
        std::fs::write(&p, s.replace("/dev/loop0 rw", "/dev/loop0 ro")).unwrap();
        let b = t.bilan();
        assert_eq!(codes(&b), ["R1604"]);
        assert!(b.constats[0].titre.contains("lecture seule"));
    }

    #[test]
    fn unplugged_or_unmounted() {
        let mut t = Dsm01::new();
        std::fs::remove_file(t.d.path().join("sys/dev/block/8:17")).unwrap();
        assert_eq!(codes(&t.bilan()), ["R1607"]);

        let mut t = Dsm01::new();
        let p = t.d.path().join("proc/self/mountinfo");
        let s = std::fs::read_to_string(&p).unwrap();
        let sans: Vec<&str> = s.lines().take(2).collect();
        std::fs::write(&p, sans.join("\n")).unwrap();
        let u = t.d.path().join("etc/systemd/system");
        std::fs::create_dir_all(&u).unwrap();
        std::fs::write(u.join("var-lib-ruche.mount"), "").unwrap();
        assert_eq!(codes(&t.bilan()), ["R1614"]);
    }

    /// LVM sur LUKS sur une partition NVMe.
    #[test]
    fn lvm_and_crypt_reach_the_disk() {
        let d = tempfile::tempdir().unwrap();
        let v = d.path().join("devices/virtual/block");
        let part = d.path().join("devices/pci0/nvme0/nvme0n1/nvme0n1p3");
        std::fs::create_dir_all(&part).unwrap();
        std::fs::write(part.join("partition"), "3").unwrap();
        for (haut, bas) in [("dm-1", v.join("dm-0")), ("dm-0", part)] {
            let s = v.join(haut).join("slaves");
            std::fs::create_dir_all(&s).unwrap();
            symlink(&bas, s.join(bas.file_name().unwrap())).unwrap();
        }
        let mut out = BTreeSet::new();
        physiques(&v.join("dm-1"), 0, &mut out);
        let noms: Vec<_> = out.iter().map(|p| p.nom.as_str()).collect();
        assert_eq!(noms, ["nvme0n1"]);
    }

    #[test]
    fn memory_kills_name_the_instance() {
        let n = Noyau(vec![Ligne {
            at: 7,
            texte: "oom-kill:constraint=CONSTRAINT_MEMCG,nodemask=(null),cpuset=x,mems_allowed=0,oom_memcg=/ruche/web-1,task_memcg=/ruche/web-1,task=node,pid=9,uid=1".into(),
        }]);
        assert_eq!(n.tues(), [(7, "web-1".to_owned())]);
        let groupe = |cg: &str| {
            let texte = format!("oom-kill:task_memcg=/ruche/{cg},task=node");
            Noyau(vec![Ligne { at: 7, texte }]).tues()
        };
        for cg in ["eq.boutique/web-1", "eq.boutique/pr.site/web-1/app"] {
            assert_eq!(groupe(cg), [(7, "web-1".to_owned())], "{cg}");
        }
    }
}
