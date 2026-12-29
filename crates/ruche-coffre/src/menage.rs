//! Ménage : retirer les vieilles copies, et ranger ce qui ne sert plus.
//!
//! Rien n'est effacé tout de suite. Ce qui part va dans `corbeille/<date>/`, avec
//! les mêmes noms que dans le dépôt, et y reste 30 jours. Remettre une copie, c'est
//! recopier là-dessus le contenu de la corbeille.
//!
//! Tout ce qui peut refuser vient d'abord : contrôles, lecture de ce qui sera récrit,
//! puis paquets et index neufs, qui ne font qu'ajouter. Alors seulement la vieille
//! corbeille se vide, les instantanés partent, puis les index, puis les paquets,
//! quand plus aucun index ne les cite. À chaque étape, les copies gardées se lisent.
//! Coupé n'importe où, le ménage suivant reprend.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::io::ErrorKind;
use std::ops::ControlFlow;
use std::time::{Duration, Instant, SystemTime};

use serde::{Deserialize, Serialize};

use crate::corbeille::{
    CORBEILLE, Calendrier, Jete, Mauvais, contenu, ecrire_mauvais, jour, lire_mauvais, vider,
};
use crate::depot::INSTANTANES;
use crate::fichier::{NIVEAU, noms, sur};
use crate::index::{self, FichierIndex, MorceauEcrit, PAR_FICHIER, PaquetEcrit, Place, presents};
use crate::instantane::Vue;
use crate::lecteur::Lecteur;
use crate::lire::Vus;
use crate::paquet::{Paquet, TAILLE, chemin, part};
use crate::{CoffreError, Depot, Empreinte, Sorte};

/// Morceaux rangés deux fois relus avant de se passer d'un des deux. Au-delà, les
/// deux restent.
const RELUS: u64 = 8 << 30;
/// Octets récrits entre deux fichiers d'index.
const LOT: u64 = 1 << 30;

/// Ce qu'il faut garder, pour chaque service et pour l'état de Ruche.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Regle {
    /// Seules les copies de cette machine sont triées.
    pub machine: String,
    /// Derniers jours qui ont une copie.
    pub jours: usize,
    /// Dernières semaines qui ont une copie.
    pub semaines: usize,
    /// Derniers mois qui ont une copie.
    pub mois: usize,
    /// Services dont une copie bien plus petite a été acceptée : sa date.
    pub acceptes: BTreeMap<String, SystemTime>,
    /// Blocs abîmés auxquels on renonce, par service : [`Abime`].
    pub renonces: BTreeSet<(String, Empreinte)>,
    /// Copies à ne pas retirer, par leur numéro : une restauration y revient.
    pub proteges: BTreeSet<String>,
}

impl Regle {
    /// 7 jours, 4 semaines et 6 mois.
    pub fn new(machine: &str) -> Self {
        Regle {
            machine: machine.to_owned(),
            jours: 7,
            semaines: 4,
            mois: 6,
            acceptes: BTreeMap::new(),
            renonces: BTreeSet::new(),
            proteges: BTreeSet::new(),
        }
    }
}

/// Copie à retirer, ou retirée.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Retire {
    /// Nom de l'instantané.
    pub id: Empreinte,
    /// Service copié.
    pub service: String,
    /// Date de la copie.
    pub date: SystemTime,
}

/// Service dont une copie fait moins de la moitié de la précédente : rien n'y est
/// retiré.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Retreci {
    /// Service copié.
    pub service: String,
    /// Date de la dernière copie d'avant.
    pub avant: SystemTime,
    /// Sa taille.
    pub avant_octets: u64,
    /// Date de la petite copie.
    pub date: SystemTime,
    /// Sa taille.
    pub octets: u64,
}

/// Service dont des copies gardées ont des blocs qui ne se lisent plus : il garde toutes
/// ses copies, les vieilles sont peut-être les seules bonnes. La prochaine renvoie ce que
/// le service a encore.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Abime {
    /// Service touché ; vide, ce sont des copies d'une autre origine, et rien ne change.
    pub service: String,
    /// Blocs illisibles, sauf ceux auxquels on a renoncé.
    pub blocs: Vec<Empreinte>,
    /// Copies qui s'en servent, et leur date, de la plus récente à la plus ancienne.
    pub copies: Vec<(Empreinte, SystemTime)>,
}

/// Ce que la règle dit des copies du dépôt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tri {
    /// Copies à retirer, de la plus ancienne à la plus récente.
    pub retires: Vec<Retire>,
    /// Services laissés tels quels.
    pub retrecis: Vec<Retreci>,
    regle: Regle,
    maintenant: SystemTime,
}

/// Limites d'un ménage. Ce qui reste est pour la fois suivante.
#[derive(Debug, Clone, Copy)]
pub struct Bornes {
    /// Passé ce temps, plus aucun paquet n'est récrit.
    pub temps: Duration,
    /// Octets récrits au plus. L'ancien paquet garde sa place 30 jours : récrire en
    /// prend donc d'abord.
    pub recrits: u64,
}

/// Ce qu'un ménage a fait.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Bilan {
    /// Copies retirées.
    pub retires: Vec<Retire>,
    /// Services laissés tels quels.
    pub retrecis: Vec<Retreci>,
    /// Données utiles qui ne se lisent plus.
    pub abimes: Vec<Abime>,
    /// Paquets rangés dans la corbeille.
    pub paquets: u64,
    /// Leur taille.
    pub octets: u64,
    /// Octets utiles récrits ailleurs.
    pub recrits: u64,
    /// Octets effacés de la corbeille, après 30 jours.
    pub vides: u64,
    /// Taille de la corbeille à la fin.
    pub corbeille: u64,
    /// Le disque plein a empêché une partie du ménage.
    pub plein: bool,
    /// Le temps ou la place ont manqué pour tout récrire.
    pub reste: bool,
}

/// Le compte des jours, et de quoi le garder pour la fois suivante. Il est noté avant le
/// premier geste.
type Jours<'a> = (&'a mut Calendrier, &'a mut dyn FnMut(&Calendrier));
/// Appelé souvent. `Break` arrête le ménage, sans rien perdre.
type Suivi<'a> = &'a mut dyn FnMut() -> ControlFlow<()>;

impl Depot {
    /// Applique la règle aux copies du dépôt, sans rien changer.
    ///
    /// Seules comptent les copies faites par ce crate pour cette machine. Un
    /// instantané de restic, ou récrit par lui (`restic tag`), est toujours gardé.
    pub fn a_garder(&self, regle: Regle, maintenant: SystemTime) -> Result<Tri, CoffreError> {
        // Ce qui part se décide sur le vrai dépôt.
        self.support.sans_cache();
        let vues = self.vues(false).map_err(impossible)?;
        trier(&vues, regle, maintenant)
    }

    /// Retire les copies de `tri`, et range dans la corbeille ce qui ne sert plus à
    /// aucune autre. Refuse, avant de rien retirer, si quelqu'un se sert du dépôt, si
    /// l'horloge a sauté, si un index, un instantané ou un dossier utile ne se lit
    /// pas, ou si un paquet manque. Des données abîmées n'arrêtent que leurs services.
    ///
    /// `jours` : celui du dernier ménage de ce dépôt, et de quoi le garder. Il est donné
    /// avant le premier geste, et même si la suite échoue.
    pub fn menage(
        &mut self,
        tri: &Tri,
        bornes: Bornes,
        jours: Jours<'_>,
        suivi: Suivi<'_>,
    ) -> Result<Bilan, CoffreError> {
        let mut bilan = Bilan::default();
        let debut = Instant::now();
        let index_abime = |e| match e {
            CoffreError::IndexAbime(_) => impossible(e),
            e => e,
        };
        match self.reserver() {
            // Même un verrou ne s'écrit plus : ce qui devait partir fait de la place,
            // si tout le reste se lit.
            Err(CoffreError::Support { cause, .. }) if est_plein(&cause) => {
                self.relire_index().map_err(index_abime)?;
                let mut menage = Menage::new(self, bornes, debut, suivi);
                let examen = menage.examiner(tri, (&mut *jours.0, &mut *jours.1), false)?;
                menage.purger(&examen)?;
                bilan.vides = menage.bilan.vides;
                self.reserver()
            }
            r => r,
        }
        .map_err(index_abime)?;
        let mut menage = Menage::new(self, bornes, debut, suivi);
        menage.bilan = bilan;
        let fait = menage.faire(tri, jours);
        // Le ménage est fait, même si l'index ne se relit pas : seul ce dépôt ouvert
        // ne sert plus.
        if self.rendre_reserve().is_err() {
            self.casse = true;
        }
        fait
    }
}

fn impossible(e: CoffreError) -> CoffreError {
    CoffreError::MenageImpossible(Box::new(e))
}

fn est_plein(e: &std::io::Error) -> bool {
    use ErrorKind::{QuotaExceeded, StorageFull};
    matches!(e.kind(), StorageFull | QuotaExceeded)
}

/// Vrai si l'étape s'est faite, faux s'il a manqué de la place.
fn sauf_plein<T>(r: Result<T, CoffreError>) -> Result<Option<T>, CoffreError> {
    match r {
        Err(CoffreError::Support { cause, .. }) if est_plein(&cause) => Ok(None),
        r => r.map(Some),
    }
}

/// Vrai si ce morceau est abîmé : il ne se lira pas mieux demain.
fn est_abime(e: &CoffreError) -> bool {
    match e {
        CoffreError::Altere(_) => true,
        // Secteur mort.
        CoffreError::Support { cause, .. } => {
            cause.raw_os_error() == Some(rustix::io::Errno::IO.raw_os_error())
        }
        _ => false,
    }
}

fn trier(vues: &[Vue], regle: Regle, maintenant: SystemTime) -> Result<Tri, CoffreError> {
    let mut services: BTreeMap<&str, Vec<&Vue>> = BTreeMap::new();
    let a_nous = |v: &&Vue| v.a_nous && v.machine == regle.machine;
    let (mut total, mut futures) = (0, 0);
    for v in vues.iter().filter(a_nous) {
        total += 1;
        // Du futur, elle reste, et ne dit rien de l'heure qu'il est.
        if v.date > maintenant {
            futures += 1;
        } else {
            services.entry(&v.service).or_default().push(v);
        }
    }
    if futures * 2 > total {
        return Err(CoffreError::Horloge);
    }
    let (mut retires, mut retrecis) = (Vec::new(), Vec::new());
    for (service, mut copies) in services {
        copies.sort_by_key(|v| Reverse((v.date, v.id)));
        // Un accord daté du futur cacherait tout ce qui rétrécit d'ici là.
        let accepte = regle.acceptes.get(service).filter(|a| **a <= maintenant);
        if let Some(r) = retreci(&copies, accepte) {
            retrecis.push(r);
            continue;
        }
        let garder = gardees(&copies, &regle)?;
        let protege = |v: &Vue| regle.proteges.contains(&v.id.to_string());
        let partent = copies.iter();
        let partent = partent.filter(|v| !garder.contains(&v.id) && !protege(v));
        retires.extend(partent.map(|v| Retire {
            id: v.id,
            service: service.to_owned(),
            date: v.date,
        }));
    }
    retires.sort_by_key(|r| (r.date, r.id));
    Ok(Tri {
        retires,
        retrecis,
        regle,
        maintenant,
    })
}

/// Cherche une copie de moins de la moitié de la précédente, en remontant depuis la
/// plus récente. Celles d'avant la dernière acceptée ne comptent plus.
fn retreci(copies: &[&Vue], accepte: Option<&SystemTime>) -> Option<Retreci> {
    let comptent = copies
        .iter()
        .take_while(|v| accepte.is_none_or(|a| v.date >= *a));
    let comptent: Vec<_> = comptent.collect();
    comptent
        .windows(2)
        .map(|deux| (deux[1], deux[0]))
        .find(|(avant, apres)| apres.octets < avant.octets.div_ceil(2))
        .map(|(avant, apres)| Retreci {
            service: apres.service.clone(),
            avant: avant.date,
            avant_octets: avant.octets,
            date: apres.date,
            octets: apres.octets,
        })
}

/// Copies d'un service que la règle garde. `copies` va de la plus récente à la plus
/// ancienne.
fn gardees(copies: &[&Vue], regle: &Regle) -> Result<HashSet<Empreinte>, CoffreError> {
    let completes: Vec<&Vue> = copies.iter().copied().filter(|v| v.complet).collect();
    let mut garder = HashSet::new();
    // Les complètes d'abord, seules : aucune incomplète ne leur prend de place.
    for liste in [&completes[..], copies] {
        garder.extend(liste.first().map(|v| v.id));
        let mut dates = Vec::with_capacity(liste.len());
        for v in liste {
            let jour = jour(v.date)?;
            let semaine = jour.iso_week_date();
            dates.push([
                (jour.year(), jour.month(), jour.day()),
                (semaine.year(), semaine.week(), 0),
                (jour.year(), jour.month(), 0),
            ]);
        }
        for (i, combien) in [regle.jours, regle.semaines, regle.mois]
            .into_iter()
            .enumerate()
        {
            let mut places = 0;
            let mut debut = 0;
            while places < combien && debut < liste.len() {
                let suite = dates[debut..]
                    .iter()
                    .take_while(|d| d[i] == dates[debut][i]);
                let fin = debut + suite.count();
                let meme = &liste[debut..fin];
                let choisie = meme.iter().find(|v| v.complet).unwrap_or(&meme[0]);
                garder.insert(choisie.id);
                (places, debut) = (places + 1, fin);
            }
        }
    }
    Ok(garder)
}

/// Ménage en cours, sous le verrou exclusif.
struct Menage<'a> {
    depot: &'a mut Depot,
    /// Dossier de la corbeille qui sert à ce ménage.
    dossier: String,
    bornes: Bornes,
    debut: Instant,
    suivi: Suivi<'a>,
    bilan: Bilan,
    /// Fichiers d'index écrits par ce ménage pour ses paquets neufs.
    index_neufs: HashSet<Empreinte>,
}

/// Ce que deviennent les paquets.
struct Sorts {
    /// Places dont on se sert, par rang dans l'index.
    choisies: Vus,
    /// Paquets sans rien d'utile.
    inutiles: Vec<u32>,
    /// Paquets utiles à moins de la moitié, ou abîmés là où rien n'est utile, et ce
    /// qu'ils ont d'utile. Les abîmés d'abord, puis le plus gros gâchis.
    a_recrire: Vec<(u32, u64)>,
    /// Morceaux utiles qui ne se lisent nulle part, et leurs paquets.
    malades: BTreeMap<(Empreinte, Sorte), Vec<u32>>,
}

/// Ce qu'il faut savoir avant le premier geste.
struct Examen {
    utiles: Vus,
    /// Paquets sans rien d'utile.
    inutiles: Vec<u32>,
    a_recrire: Vec<Source>,
    /// Paquets présents, et leur taille.
    presents: Vec<(Empreinte, u64)>,
    /// Ceux que rien ne cite.
    orphelins: Vec<Empreinte>,
    corbeille: Vec<Jete>,
    /// Dossiers de la corbeille à vider.
    perimes: BTreeSet<String>,
    /// Morceaux notés illisibles dans le dépôt, et leurs fichiers.
    connus: (BTreeSet<Mauvais>, Vec<Empreinte>),
}

/// Paquet à récrire, dont tout ce qui est utile vient d'être lu.
struct Source {
    paquet: u32,
    utile: u64,
    /// Ses morceaux utiles, par rang dans l'index, dans l'ordre du paquet.
    rangs: Vec<usize>,
}

/// Paquets neufs, pas encore dans un index.
#[derive(Default)]
struct Lot {
    ouverts: [Option<Paquet>; 2],
    ecrits: Vec<PaquetEcrit>,
    sources: Vec<Empreinte>,
    morceaux: usize,
    octets: u64,
}

impl<'a> Menage<'a> {
    fn new(depot: &'a mut Depot, bornes: Bornes, debut: Instant, suivi: Suivi<'a>) -> Self {
        Menage {
            depot,
            dossier: String::new(),
            bornes,
            debut,
            suivi,
            bilan: Bilan::default(),
            index_neufs: HashSet::new(),
        }
    }

    fn faire(mut self, tri: &Tri, jours: Jours<'_>) -> Result<Bilan, CoffreError> {
        // Tout ce qui peut faire refuser vient avant le premier geste.
        let support = self.depot.support.clone();
        let mut examen = self.examiner(tri, jours, true)?;
        let utiles = std::mem::take(&mut examen.utiles);
        self.noter(&examen)?;
        // N'ajoute que des fichiers neufs.
        let nom = |n: &u32| self.depot.index.paquet(*n).copied();
        let mut perdus: HashSet<Empreinte> = examen.inutiles.iter().filter_map(nom).collect();
        self.recrire(std::mem::take(&mut examen.a_recrire), &mut perdus)?;
        self.couvert(&utiles, &perdus)?;

        // À partir d'ici, plus rien n'est à lire que ce qui vient de l'être.
        self.purger(&examen)?;
        for r in 0..self.bilan.retires.len() {
            self.pas()?;
            let nom = format!("{INSTANTANES}/{}", self.bilan.retires[r].id);
            self.ranger(&nom)?;
        }
        let touches = self.oublier(&mut perdus)?;
        if let Err(e) = self.couvert(&utiles, &perdus) {
            // Ne devrait jamais arriver. Les paquets sont encore tous là : les
            // anciens index suffisent à tout retrouver.
            for nom in touches {
                let de = format!("{CORBEILLE}/{}/{nom}", self.dossier);
                let _ = support.deplacer(&de, &nom);
            }
            return Err(e);
        }

        // Seulement maintenant, les données.
        let mut perdus: Vec<_> = perdus.into_iter().collect();
        perdus.sort_unstable();
        for paquet in perdus.iter().chain(&examen.orphelins) {
            self.pas()?;
            let nom = chemin(paquet);
            if self.ranger(&nom)? {
                self.bilan.paquets += 1;
                let presents = &examen.presents;
                let la = presents.binary_search_by_key(paquet, |(nom, _)| *nom);
                self.bilan.octets += la.map_or(0, |i| presents[i].1);
            }
        }
        self.bilan.corbeille = contenu(&*support)?.iter().map(|j| j.taille).sum();
        Ok(self.bilan)
    }

    /// Contrôle tout, choisit ce qui part, et lit ce qui sera récrit. N'écrit rien dans le
    /// dépôt.
    fn examiner(
        &mut self,
        tri: &Tri,
        (jours, garder): Jours<'_>,
        recrire: bool,
    ) -> Result<Examen, CoffreError> {
        let support = self.depot.support.clone();
        self.depot.index.controler(&*support)?;
        let vues = self.depot.vues(true).map_err(impossible)?;
        let neuf = trier(&vues, tri.regle.clone(), tri.maintenant)?;
        self.bilan.retrecis = neuf.retrecis;
        self.bilan.retires = neuf.retires;
        // Le dépôt a pu changer depuis le tri : ne part que ce qui était annoncé.
        let annonces: HashSet<_> = tri.retires.iter().map(|r| r.id).collect();
        self.bilan.retires.retain(|r| annonces.contains(&r.id));

        let corbeille = contenu(&*support)?;
        let dates = corbeille.iter().map(|j| j.date.clone()).collect();
        let sert = jours.avancer(jour(tri.maintenant)?, &dates);
        garder(jours);
        self.dossier = sert?;
        let connus = lire_mauvais(&*support, &self.depot.cles)?;
        self.reprendre_mauvais(&connus.0)?;
        let mut lus = HashSet::new();
        let (utiles, inutiles, a_recrire) = loop {
            self.bilan.reste = false;
            let partent: HashSet<_> = self.bilan.retires.iter().map(|r| r.id).collect();
            let restent = || vues.iter().filter(|v| !partent.contains(&v.id));
            let utiles = self.marquer(restent().map(|v| v.arbre).collect())?;
            let sorts = self.choisir(&utiles)?;
            let mauvais = self.depot.index.mauvais().len();
            let sources = match recrire {
                true => self.lire_avant(&sorts, &mut lus)?,
                false => Vec::new(),
            };
            if self.depot.index.mauvais().len() > mauvais {
                // D'autres places à prendre, ou d'autres services à laisser.
                continue;
            }
            let retires = self.bilan.retires.len();
            self.epargner(&sorts, restent(), &tri.regle)?;
            if self.bilan.retires.len() == retires {
                break (utiles, sorts.inutiles, sources);
            }
        };
        // L'index en mémoire date peut-être d'hier : ses fichiers doivent encore se
        // lire.
        self.couvert(&utiles, &HashSet::new())?;
        let cites: HashSet<_> = self.depot.index.paquets().iter().flatten().collect();
        let presents = presents(&*support)?;
        let orphelins = presents.iter().filter(|(nom, _)| !cites.contains(nom));
        let orphelins = orphelins.map(|(nom, _)| *nom).collect();
        let garde = self.bilan.abimes.iter().any(|a| !a.service.is_empty());
        let perimes = jours.perimes(garde);
        Ok(Examen {
            utiles,
            inutiles,
            a_recrire,
            presents,
            orphelins,
            corbeille,
            perimes,
            connus,
        })
    }

    /// Note dans le dépôt ce que la prochaine copie doit renvoyer.
    fn noter(&mut self, examen: &Examen) -> Result<(), CoffreError> {
        let (connus, fichiers) = &examen.connus;
        let mauvais = self.depot.index.mauvais();
        if mauvais == *connus {
            return Ok(());
        }
        self.pas()?;
        let depot = &*self.depot;
        let ecrit = ecrire_mauvais(&*depot.support, &depot.cles, &mauvais, fichiers);
        self.bilan.plein |= sauf_plein(ecrit)?.is_none();
        Ok(())
    }

    fn purger(&mut self, examen: &Examen) -> Result<(), CoffreError> {
        let support = self.depot.support.clone();
        let (corbeille, perimes) = (&examen.corbeille, &examen.perimes);
        self.bilan.vides += vider(&*support, corbeille, perimes, &mut || self.pas())?;
        Ok(())
    }

    /// Relit les morceaux trouvés abîmés les autres fois, et note ceux qui le sont
    /// encore.
    fn reprendre_mauvais(&mut self, connus: &BTreeSet<Mauvais>) -> Result<(), CoffreError> {
        for (id, sorte, place) in self.depot.index.retrouver(connus) {
            if (self.suivi)().is_break() {
                return Err(CoffreError::Annule);
            }
            if !self.depot.index.est_douteux(place.paquet) {
                self.essayer(id, sorte, place)?;
            }
        }
        Ok(())
    }

    /// Vrai si ce morceau se lit à cette place. Sinon, le note.
    fn essayer(&mut self, id: Empreinte, sorte: Sorte, place: Place) -> Result<bool, CoffreError> {
        let depot = &mut *self.depot;
        let support = depot.support.clone();
        let lu = depot.lire(&depot.index, &id, (sorte, place), &mut |nom, p| {
            support.lire(nom, p.debut.into(), p.taille as usize)
        });
        match lu {
            Ok(_) => Ok(true),
            Err(e) if est_abime(&e) => {
                depot.index.noter_mauvais(id, sorte, place.paquet);
                Ok(false)
            }
            Err(e) => Err(e),
        }
    }

    /// Lit tout ce qui sera récrit. Un paquet dont un morceau utile est abîmé n'y est
    /// pas. `lus` : paquets déjà lus en entier, et ce qu'ils avaient d'utile.
    fn lire_avant(
        &mut self,
        sorts: &Sorts,
        lus: &mut HashSet<(u32, u64)>,
    ) -> Result<Vec<Source>, CoffreError> {
        let mut sources: Vec<Source> = Vec::new();
        let mut total = 0;
        for (paquet, utile) in &sorts.a_recrire {
            // Un plus petit rentrera peut-être.
            if total + utile > self.bornes.recrits {
                self.bilan.reste = true;
                continue;
            }
            total += utile;
            sources.push(Source {
                paquet: *paquet,
                utile: *utile,
                rangs: Vec::new(),
            });
        }
        if sources.is_empty() {
            return Ok(sources);
        }
        let index = &self.depot.index;
        let mut ordre = vec![u32::MAX; index.paquets().len()];
        for (i, s) in (0..).zip(&sources) {
            ordre[s.paquet as usize] = i;
        }
        for rang in 0..index.nombre() {
            let i = ordre[index.entree(rang).2.paquet as usize];
            if i != u32::MAX && sorts.choisies.deja(rang) {
                sources[i as usize].rangs.push(rang);
            }
        }
        let mut bonnes = Vec::with_capacity(sources.len());
        for mut source in sources {
            // L'autre moitié du temps est pour écrire.
            if self.debut.elapsed() >= self.bornes.temps / 2 {
                self.bilan.reste = true;
                break;
            }
            let index = &self.depot.index;
            source
                .rangs
                .sort_unstable_by_key(|r| index.entree(*r).2.debut);
            let cle = (source.paquet, source.utile);
            let mut bonne = true;
            if !lus.contains(&cle) {
                for rang in &source.rangs {
                    if (self.suivi)().is_break() {
                        return Err(CoffreError::Annule);
                    }
                    let (id, sorte, place) = self.depot.index.entree(*rang);
                    bonne &= self.essayer(id, sorte, place)?;
                }
            }
            if bonne {
                lus.insert(cle);
                bonnes.push(source);
            }
        }
        Ok(bonnes)
    }

    /// Les services dont une copie gardée a des blocs illisibles gardent toutes leurs
    /// copies, sauf si on a renoncé à ces blocs.
    fn epargner<'v>(
        &mut self,
        sorts: &Sorts,
        restent: impl Iterator<Item = &'v Vue>,
        regle: &Regle,
    ) -> Result<(), CoffreError> {
        self.bilan.abimes.clear();
        if sorts.malades.is_empty() {
            return Ok(());
        }
        let restent: Vec<&Vue> = restent.collect();
        // Qui cite un dossier, ou un bloc illisible : chaque dossier n'est lu qu'une fois.
        let mut liens: Vec<(usize, usize)> = Vec::new();
        let mut vus = Vus::default();
        let pile = restent.iter().map(|v| v.arbre).collect();
        self.suivre(pile, |index, parent, id, sorte| {
            let arbre = sorte == Sorte::Arbre;
            if !arbre && !sorts.malades.contains_key(&(*id, sorte)) {
                return false;
            }
            let Some((rang, _)) = index.rang(id, sorte) else {
                return false;
            };
            let parent = parent.and_then(|p| index.rang(p, Sorte::Arbre));
            liens.extend(parent.map(|(p, _)| (rang, p)));
            let neuf = arbre && !vus.deja(rang);
            vus.noter(rang);
            neuf
        })?;
        liens.sort_unstable();
        liens.dedup();
        let index = &self.depot.index;
        let mut racines: BTreeMap<usize, Vec<&Vue>> = BTreeMap::new();
        for v in &restent {
            let rang = index.rang(&v.arbre, Sorte::Arbre);
            racines.entry(rang.map_or(0, |r| r.0)).or_default().push(v);
        }
        let mut touches: BTreeMap<&str, (BTreeSet<Empreinte>, BTreeSet<_>)> = BTreeMap::new();
        for (id, sorte) in sorts.malades.keys() {
            // Du bloc vers les copies.
            let mut pile: Vec<usize> = index.rang(id, *sorte).map(|r| r.0).into_iter().collect();
            let mut montes: HashSet<usize> = HashSet::new();
            while let Some(rang) = pile.pop() {
                if !montes.insert(rang) {
                    continue;
                }
                let debut = liens.partition_point(|(enfant, _)| *enfant < rang);
                let parents = liens[debut..].iter().take_while(|(e, _)| *e == rang);
                pile.extend(parents.map(|(_, p)| *p));
                for v in racines.get(&rang).into_iter().flatten() {
                    // Une copie d'ailleurs n'a pas de vieilles copies à garder.
                    let sienne = v.a_nous && v.machine == regle.machine;
                    let service = if sienne { &v.service[..] } else { "" };
                    if !regle.renonces.contains(&(service.to_owned(), *id)) {
                        let (blocs, copies) = touches.entry(service).or_default();
                        blocs.insert(*id);
                        copies.insert(Reverse((v.date, v.id)));
                    }
                }
            }
        }
        for (service, (blocs, copies)) in touches {
            // Vide, il n'est celui d'aucune copie retirée.
            self.bilan.retires.retain(|r| r.service != service);
            self.bilan.abimes.push(Abime {
                service: service.to_owned(),
                blocs: blocs.into_iter().collect(),
                copies: copies.into_iter().map(|Reverse((d, id))| (id, d)).collect(),
            });
        }
        Ok(())
    }

    /// Avant chaque geste : le verrou tient, et personne ne demande l'arrêt.
    fn pas(&mut self) -> Result<(), CoffreError> {
        if let Some(verrou) = &self.depot.verrou {
            verrou.verifier()?;
        }
        match (self.suivi)() {
            ControlFlow::Break(()) => Err(CoffreError::Annule),
            ControlFlow::Continue(()) => Ok(()),
        }
    }

    /// Passe un fichier du dépôt à la corbeille. Faux s'il n'y est plus.
    fn ranger(&mut self, nom: &str) -> Result<bool, CoffreError> {
        let vers = format!("{CORBEILLE}/{}/{nom}", self.dossier);
        match self.depot.support.deplacer(nom, &vers) {
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
            r => r.map(|()| true).map_err(sur(nom)),
        }
    }

    /// Suit les arbres des copies gardées, et note le premier rang de chaque morceau
    /// dont elles ont besoin.
    fn marquer(&mut self, pile: Vec<Empreinte>) -> Result<Vus, CoffreError> {
        let mut utiles = Vus::default();
        let mut absent = None;
        self.suivre(pile, |index, _, id, sorte| match index.rang(id, sorte) {
            None => {
                absent = Some(*id);
                false
            }
            Some((rang, _)) if utiles.deja(rang) => false,
            Some((rang, _)) => {
                utiles.noter(rang);
                true
            }
        })?;
        match absent {
            Some(id) => Err(impossible(CoffreError::Inconnu(id))),
            None => Ok(utiles),
        }
    }

    /// Passe à `noter` chaque morceau de ces arbres, après celui qui le cite, et suit les arbres pour lesquels il
    /// répond vrai.
    fn suivre(
        &mut self,
        mut pile: Vec<Empreinte>,
        mut noter: impl FnMut(&index::Index, Option<&Empreinte>, &Empreinte, Sorte) -> bool,
    ) -> Result<(), CoffreError> {
        let depot = &*self.depot;
        let mut lecteur = Lecteur::new(depot)?;
        let mut noter = |de: Option<&_>, id: &_, sorte| noter(&depot.index, de, id, sorte);
        pile.retain(|arbre| noter(None, arbre, Sorte::Arbre));
        while let Some(id) = pile.pop() {
            if (self.suivi)().is_break() {
                return Err(CoffreError::Annule);
            }
            let illisible = || impossible(CoffreError::Altere(format!("arbre {id}")));
            let mut arbre = lecteur.arbre(Some(id)).map_err(impossible)?;
            while let Some(noeud) = arbre.suivant().map_err(|_| illisible())? {
                for morceau in noeud.content.iter().flatten() {
                    noter(Some(&id), morceau, Sorte::Donnees);
                }
                if let Some(sous) = noeud.subtree
                    && noter(Some(&id), &sous, Sorte::Arbre)
                {
                    pile.push(sous);
                }
            }
        }
        Ok(())
    }

    /// Choisit une place pour chaque morceau utile, et trie les paquets.
    fn choisir(&mut self, utiles: &Vus) -> Result<Sorts, CoffreError> {
        let depot = &*self.depot;
        let index = &depot.index;
        let tailles = index.tailles();
        // D'abord tout ce qui pourrait servir, puis ce qui servira.
        let mut possible = vec![0u64; tailles.len()];
        let mut choisi = vec![0u64; tailles.len()];
        let mut choisies = Vus::default();
        chaque_utile(index, utiles, |rangs| {
            let mut sains = rangs.map(|r| index.entree(r).2);
            let premier = sains.clone().next();
            let mut sain = false;
            for place in sains.by_ref().filter(|p| !index.est_douteux(p.paquet)) {
                possible[place.paquet as usize] += part(&place);
                sain = true;
            }
            match premier.and_then(|p| index.paquet(p.paquet)) {
                Some(nom) if !sain => Err(impossible(CoffreError::PaquetPerdu(chemin(nom)))),
                _ => Ok(()),
            }
        })?;
        let mut lecteur = Lecteur::new(depot)?;
        let mut relus = 0;
        let mut malades: BTreeMap<(Empreinte, Sorte), Vec<u32>> = BTreeMap::new();
        let mut mauvais = Vec::new();
        chaque_utile(index, utiles, |rangs| {
            let plusieurs = rangs.len() > 1;
            let entiers: Vec<usize> = rangs
                .filter(|r| !index.est_douteux(index.entree(*r).2.paquet))
                .collect();
            let bon = |r: &usize| {
                let (id, sorte, place) = index.entree(*r);
                !index.est_mauvais(&id, sorte, place.paquet)
            };
            let mut sains: Vec<usize> = entiers.iter().copied().filter(bon).collect();
            let mut garder = |rang: usize| {
                let place = index.entree(rang).2;
                choisies.noter(rang);
                choisi[place.paquet as usize] += part(&place);
            };
            let (id, sorte, _) = index.entree(entiers[0]);
            let paquet = |r: &usize| index.entree(*r).2.paquet;
            if sains.is_empty() {
                malades.insert((id, sorte), entiers.iter().map(paquet).collect());
                entiers.into_iter().for_each(garder);
                return Ok(());
            }
            if !plusieurs {
                sains.into_iter().for_each(garder);
                return Ok(());
            }
            if (self.suivi)().is_break() {
                return Err(CoffreError::Annule);
            }
            // Le paquet qui a le moins de restes inutiles. Le numéro départage, pour
            // que des morceaux rangés deux fois ensemble restent ensemble.
            sains.sort_by_key(|r| {
                let p = index.entree(*r).2;
                let n = p.paquet as usize;
                (tailles[n].saturating_sub(possible[n]), p.paquet, p.debut)
            });
            let taille = index.entree(sains[0]).2.taille;
            if relus > RELUS || self.debut.elapsed() > self.bornes.temps / 2 {
                sains.into_iter().for_each(garder);
                return Ok(());
            }
            // Les autres vont partir : celui-ci doit être bon.
            for rang in sains {
                relus += u64::from(taille);
                let (id, sorte, place) = index.entree(rang);
                match lecteur.a_la_place(&id, (sorte, place)) {
                    Ok(_) => {
                        garder(rang);
                        return Ok(());
                    }
                    Err(e) if est_abime(&e) => mauvais.push((id, sorte, place.paquet)),
                    Err(e) => return Err(e),
                }
            }
            malades.insert((id, sorte), entiers.iter().map(paquet).collect());
            entiers.into_iter().for_each(garder);
            Ok(())
        })?;
        drop(lecteur);
        let paquets = (0..).zip(tailles.iter().zip(&choisi));
        // Zéro : dans aucun index.
        let paquets = paquets.filter(|(_, (taille, _))| **taille != 0);
        let pris: HashSet<u32> = malades.values().flatten().copied().collect();
        let connus = index.mauvais();
        let connus = index
            .retrouver(&connus)
            .into_iter()
            .map(|(_, _, p)| p.paquet);
        let abimes: HashSet<u32> = connus.chain(mauvais.iter().map(|m| m.2)).collect();
        let (mut inutiles, mut a_recrire) = (Vec::new(), Vec::new());
        for (n, (taille, utile)) in paquets {
            if *utile == 0 {
                inutiles.push(n);
            } else if pris.contains(&n) {
                // Seule trace de ce qui ne se lit plus : il reste tel quel.
            } else if *utile < taille.div_ceil(2) || abimes.contains(&n) {
                a_recrire.push((n, *utile));
            }
        }
        a_recrire.sort_by_key(|(n, utile)| {
            let gachis = tailles[*n as usize] - utile;
            Reverse((abimes.contains(n), gachis, *n))
        });
        for (id, sorte, paquet) in mauvais {
            self.depot.index.noter_mauvais(id, sorte, paquet);
        }
        Ok(Sorts {
            choisies,
            inutiles,
            a_recrire,
            malades,
        })
    }

    /// Récrit ailleurs ce qu'ont d'utile les paquets surtout inutiles, et ajoute
    /// ceux-ci à `perdus` une fois les neufs relus et dans un index.
    fn recrire(
        &mut self,
        sources: Vec<Source>,
        perdus: &mut HashSet<Empreinte>,
    ) -> Result<(), CoffreError> {
        if sources.is_empty() {
            return Ok(());
        }
        let mut zstd = zstd::bulk::Compressor::new(NIVEAU)
            .map_err(|_| CoffreError::Interne("compression impossible"))?;
        let mut lot = Lot::default();
        let mut fait = Ok(());
        for source in sources {
            if self.debut.elapsed() >= self.bornes.temps {
                self.bilan.reste = true;
                break;
            }
            if lot.morceaux + source.rangs.len() > PAR_FICHIER || lot.octets >= LOT {
                fait = self.finir(&mut lot, perdus);
            }
            fait = fait.and_then(|()| self.reprendre(&mut lot, &source.rangs, &mut zstd));
            if fait.is_err() {
                break;
            }
            lot.sources.extend(self.depot.index.paquet(source.paquet));
            lot.morceaux += source.rangs.len();
            lot.octets += source.utile;
        }
        let fait = fait.and_then(|()| self.finir(&mut lot, perdus));
        if fait.is_err() && self.aucun_index_inconnu() {
            // Rien ne les cite : rendre leur place.
            for paquet in &lot.ecrits {
                let _ = self.depot.support.effacer(&chemin(&paquet.id));
            }
        }
        if sauf_plein(fait)?.is_none() {
            self.bilan.plein = true;
        }
        Ok(())
    }

    /// Ajoute au lot les morceaux d'un paquet.
    fn reprendre(
        &mut self,
        lot: &mut Lot,
        rangs: &[usize],
        zstd: &mut zstd::bulk::Compressor<'static>,
    ) -> Result<(), CoffreError> {
        let support = self.depot.support.clone();
        for rang in rangs {
            self.pas()?;
            let depot = &*self.depot;
            let (id, sorte, place) = depot.index.entree(*rang);
            let clair = depot
                .lire(&depot.index, &id, (sorte, place), &mut |nom, p| {
                    support.lire(nom, p.debut.into(), p.taille as usize)
                })
                // Il se lit peut-être encore ailleurs.
                .or_else(|_| depot.prendre(&id))
                .map_err(|e| match e {
                    CoffreError::Altere(_) => impossible(e),
                    e => e,
                })?;
            let case = &mut lot.ouverts[sorte as usize];
            let deborde = |p: &mut Paquet| p.deborde(clair.len());
            if let Some(plein) = case.take_if(deborde) {
                fermer(depot, plein, &mut lot.ecrits)?;
            }
            let paquet = case.get_or_insert_with(|| Paquet::new(0, sorte));
            paquet.ajouter(&depot.cles, zstd, id, &clair)?;
            drop(clair);
            if let Some(plein) = case.take_if(|p| p.plein(TAILLE)) {
                fermer(depot, plein, &mut lot.ecrits)?;
            }
        }
        Ok(())
    }

    /// Ferme les paquets du lot, puis écrit et relit leur index.
    fn finir(&mut self, lot: &mut Lot, perdus: &mut HashSet<Empreinte>) -> Result<(), CoffreError> {
        if lot.sources.is_empty() {
            return Ok(());
        }
        for case in &mut lot.ouverts {
            if let Some(paquet) = case.take() {
                fermer(self.depot, paquet, &mut lot.ecrits)?;
            }
        }
        self.pas()?;
        // Rendus au lot si l'index ne s'écrit pas : il faut savoir les effacer.
        let copie = lot.ecrits.iter().map(PaquetEcrit::clone).collect();
        let nom = ecrire_index(self.depot, copie, index::DOSSIER)?;
        self.index_neufs.insert(nom);
        self.bilan.recrits += lot.octets;
        perdus.extend(lot.sources.drain(..));
        *lot = Lot::default();
        Ok(())
    }

    /// Faux si un fichier d'index a pu être écrit malgré une erreur : il cite
    /// peut-être les paquets neufs.
    fn aucun_index_inconnu(&self) -> bool {
        let depot = &*self.depot;
        let connus: HashSet<_> = depot.index.fichiers().chain(&self.index_neufs).collect();
        noms(&*depot.support, index::DOSSIER)
            .is_ok_and(|presents| presents.iter().all(|nom| connus.contains(nom)))
    }

    /// Retire `perdus` des fichiers d'index. Ce qu'ils en disaient va dans la
    /// corbeille, pour qu'il suffise de tout remettre en place. Faute de place, un
    /// fichier d'index reste tel quel, et ses paquets aussi.
    ///
    /// Rend les fichiers d'index écrits dans la corbeille.
    fn oublier(&mut self, perdus: &mut HashSet<Empreinte>) -> Result<Vec<String>, CoffreError> {
        let depot = &*self.depot;
        let anciens: Vec<Empreinte> = depot.index.fichiers().copied().collect();
        let corbeille = format!("{CORBEILLE}/{}/{}", self.dossier, index::DOSSIER);
        let mut touches = Vec::new();
        let mut epargnes = HashSet::new();
        for ancien in anciens {
            self.pas()?;
            let depot = &*self.depot;
            let (support, cles) = (&*depot.support, &depot.cles);
            let lu = FichierIndex::lire(support, cles, &ancien).map_err(impossible)?;
            let (partent, restent): (Vec<_>, Vec<_>) = lu
                .packs
                .unwrap_or_default()
                .into_iter()
                .partition(|p| perdus.contains(&p.id));
            if partent.is_empty() {
                continue;
            }
            let ids: Vec<Empreinte> = partent.iter().map(|p| p.id).collect();
            let nom = format!("{}/{ancien}", index::DOSSIER);
            if restent.is_empty() {
                self.ranger(&nom)?;
                touches.push(nom);
                continue;
            }
            // Un support qui garde ce qu'on efface garde l'ancien index entier.
            let jete = match support.garde() {
                true => Ok(ancien),
                false => ecrire_index(depot, partent, &corbeille),
            };
            let ecrits =
                jete.and_then(|jete| Ok((jete, ecrire_index(depot, restent, index::DOSSIER)?)));
            match sauf_plein(ecrits)? {
                Some((jete, _)) => {
                    support.effacer(&nom).map_err(sur(&nom))?;
                    touches.push(format!("{}/{jete}", index::DOSSIER));
                }
                None => {
                    self.bilan.plein = true;
                    epargnes.extend(ids);
                }
            }
        }
        perdus.retain(|p| !epargnes.contains(p));
        Ok(touches)
    }

    /// Relit les index du dépôt, et vérifie que chaque morceau utile est dans un
    /// paquet présent, entier, et qui reste.
    fn couvert(&mut self, utiles: &Vus, perdus: &HashSet<Empreinte>) -> Result<(), CoffreError> {
        let support = self.depot.support.clone();
        let presents = presents(&*support)?;
        let mut trouves = Vus::default();
        for nom in noms(&*support, index::DOSSIER)? {
            self.pas()?;
            let depot = &*self.depot;
            let lu = FichierIndex::lire(&*support, &depot.cles, &nom).map_err(impossible)?;
            for paquet in lu.packs.unwrap_or_default() {
                let la = (paquet.id, paquet.taille());
                if perdus.contains(&paquet.id) || presents.binary_search(&la).is_err() {
                    continue;
                }
                for m in &paquet.blobs {
                    if let Some((rang, _)) = depot.index.rang(&m.id, m.sorte) {
                        trouves.noter(rang);
                    }
                }
            }
        }
        let index = &self.depot.index;
        match (0..index.nombre()).find(|r| utiles.deja(*r) && !trouves.deja(*r)) {
            Some(rang) => Err(impossible(CoffreError::Inconnu(index.entree(rang).0))),
            None => Ok(()),
        }
    }
}

/// Passe à `faire` les rangs de chaque morceau utile : un par place.
fn chaque_utile(
    index: &index::Index,
    utiles: &Vus,
    mut faire: impl FnMut(std::ops::Range<usize>) -> Result<(), CoffreError>,
) -> Result<(), CoffreError> {
    let mut rang = 0;
    while rang < index.nombre() {
        let (id, sorte, _) = index.entree(rang);
        let mut fin = rang + 1;
        while fin < index.nombre() && (index.entree(fin).0, index.entree(fin).1) == (id, sorte) {
            fin += 1;
        }
        if utiles.deja(rang) {
            faire(rang..fin)?;
        }
        rang = fin;
    }
    Ok(())
}

/// Écrit un paquet neuf et le relit.
fn fermer(depot: &Depot, paquet: Paquet, ecrits: &mut Vec<PaquetEcrit>) -> Result<(), CoffreError> {
    let (nom, octets, (_, sorte, contenu)) = paquet.fermer(&depot.cles)?;
    let (fichier, taille) = (chemin(&nom), octets.len());
    depot
        .support
        .ecrire(&fichier, &octets)
        .map_err(sur(&fichier))?;
    drop(octets);
    let blobs = contenu.iter();
    ecrits.push(PaquetEcrit {
        id: nom,
        blobs: blobs
            .map(|(id, place)| MorceauEcrit::new(*id, sorte, place))
            .collect(),
    });
    let relu = depot.support.lire_tout(&fichier, taille);
    match relu.map_err(sur(&fichier))? {
        relu if Empreinte::de(&relu) == nom => Ok(()),
        _ => Err(CoffreError::Altere(fichier)),
    }
}

/// Écrit un fichier d'index dans `dossier`, et le relit.
fn ecrire_index(
    depot: &Depot,
    packs: Vec<PaquetEcrit>,
    dossier: &str,
) -> Result<Empreinte, CoffreError> {
    let (support, cles) = (&*depot.support, &*depot.cles);
    let nom = FichierIndex { packs: Some(packs) }.ecrire(support, cles, dossier)?;
    // Son nom est son empreinte : le relire suffit à le comparer.
    FichierIndex::lire_dans(support, cles, dossier, &nom)?;
    Ok(nom)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::verrou::date_lue;

    fn quand(date: &str) -> SystemTime {
        date_lue(date).unwrap()
    }

    fn vue(service: &str, date: &str) -> Vue {
        Vue {
            id: Empreinte::de(format!("{service} {date}").as_bytes()),
            arbre: Empreinte::de(b""),
            a_nous: true,
            machine: "dsm01".into(),
            service: service.into(),
            date: quand(date),
            octets: 1000,
            complet: true,
        }
    }

    /// Une copie par jour, en remontant depuis le 20 décembre 2026, un dimanche.
    fn jours(service: &str, combien: i64) -> Vec<Vue> {
        let fin: jiff::civil::Date = "2026-12-20".parse().unwrap();
        let jour = |n| fin.checked_sub(jiff::Span::new().days(n)).unwrap();
        (0..combien)
            .map(|n| vue(service, &format!("{}T03:00:00Z", jour(n))))
            .collect()
    }

    fn tri(vues: &[Vue]) -> Tri {
        trier(vues, Regle::new("dsm01"), quand("2026-12-20T12:00:00Z")).unwrap()
    }

    /// Dates des copies gardées, dans l'ordre.
    fn gardees(vues: &[Vue]) -> Vec<String> {
        let retires: Vec<_> = tri(vues).retires.iter().map(|r| r.id).collect();
        let mut dates: Vec<_> = vues
            .iter()
            .filter(|v| !retires.contains(&v.id))
            .map(|v| jiff::Timestamp::try_from(v.date).unwrap().to_string()[..10].to_owned())
            .collect();
        dates.sort();
        dates
    }

    #[test]
    fn keeps_7_4_6() {
        let attendu = [
            // Six mois : la dernière copie de chacun.
            "2026-07-31",
            "2026-08-31",
            "2026-09-30",
            "2026-10-31",
            // Quatre semaines : chaque dimanche. Et novembre.
            "2026-11-29",
            "2026-11-30",
            "2026-12-06",
            "2026-12-13",
            // Sept jours.
            "2026-12-14",
            "2026-12-15",
            "2026-12-16",
            "2026-12-17",
            "2026-12-18",
            "2026-12-19",
            "2026-12-20",
        ];
        let mut annee = jours("essai/web", 365);
        assert_eq!(gardees(&annee), attendu);
        // Une seconde copie, plus tôt le même jour, ne prend la place d'aucune.
        annee.push(vue("essai/web", "2026-12-20T01:00:00Z"));
        annee.push(vue("essai/web", "2026-12-14T01:00:00Z"));
        assert_eq!(gardees(&annee), attendu);
        // L'état de Ruche suit la même règle, à part.
        annee.extend(jours("ruche/machine", 365));
        assert_eq!(gardees(&annee).len(), 2 * attendu.len());

        // Un ménage par jour pendant un an garde la même chose qu'un seul à la fin.
        let mut restent: Vec<Vue> = Vec::new();
        for v in jours("essai/web", 365).into_iter().rev() {
            let maintenant = v.date + Duration::from_secs(60);
            restent.push(v);
            let tri = trier(&restent, Regle::new("dsm01"), maintenant).unwrap();
            restent.retain(|v| tri.retires.iter().all(|r| r.id != v.id));
            assert!(restent.len() <= 17);
        }
        assert_eq!(gardees(&restent), attendu);
    }

    #[test]
    fn last_good_copy_is_never_removed() {
        // Vieille de deux ans, puis seulement des copies incomplètes.
        let mut vues = jours("essai/web", 300);
        vues.iter_mut().for_each(|v| v.complet = false);
        vues.push(vue("essai/web", "2024-12-01T03:00:00Z"));
        vues.push(vue("essai/web", "2024-11-30T03:00:00Z"));
        let dates = gardees(&vues);
        assert_eq!(dates[0], "2024-11-30", "un mois de copies complètes");
        assert_eq!(dates[1], "2024-12-01");
        // Même quand la règle ne garde presque rien.
        let regle = Regle {
            jours: 0,
            semaines: 0,
            mois: 0,
            ..Regle::new("dsm01")
        };
        let t = trier(&vues, regle, quand("2026-12-20T12:00:00Z")).unwrap();
        assert_eq!(t.retires.len(), vues.len() - 2);
        let retire = |v: &Vue| t.retires.iter().any(|r| r.id == v.id);
        assert!(!retire(&vues[300]) && !retire(&vues[0]) && retire(&vues[301]));
        // Seule de son service, elle reste aussi.
        assert_eq!(tri(&[vue("a/b", "2020-01-01T00:00:00Z")]).retires, []);
    }

    #[test]
    fn incomplete_copy_pushes_no_complete_one_out() {
        let bonnes = jours("essai/web", 200);
        let avant = gardees(&bonnes);
        let mut vues = bonnes.clone();
        // Plus récentes que la bonne du même jour, de la même semaine, du même mois.
        for mut v in jours("essai/web", 200) {
            v.date += Duration::from_secs(3600);
            v.id = Empreinte::de(v.id.octets());
            v.complet = false;
            vues.push(v);
        }
        let retires = tri(&vues).retires;
        let restent = bonnes
            .iter()
            .filter(|v| retires.iter().all(|r| r.id != v.id))
            .count();
        assert_eq!(restent, avant.len());
    }

    #[test]
    fn future_copy_is_kept_and_moves_no_clock() {
        let mut vues = jours("essai/web", 100);
        let avant = gardees(&vues);
        for date in ["2027-01-01T00:00:00Z", "2099-05-05T00:00:00Z"] {
            vues.push(vue("essai/web", date));
        }
        let apres = gardees(&vues);
        assert_eq!(apres[..avant.len()], avant);
        assert_eq!(apres.len(), avant.len() + 2);
        // L'horloge est revenue en arrière : on ne trie rien.
        let r = trier(&vues, Regle::new("dsm01"), quand("2026-10-01T00:00:00Z"));
        assert!(matches!(r, Err(CoffreError::Horloge)), "{r:?}");
    }

    #[test]
    fn foreign_copies_are_left_alone() {
        let mut vues = jours("essai/web", 100);
        for v in &mut vues[..40] {
            v.a_nous = false;
        }
        for v in &mut vues[40..80] {
            v.machine = "autre".into();
        }
        let t = tri(&vues);
        assert!(!t.retires.is_empty());
        for r in &t.retires {
            assert!(vues[80..].iter().any(|v| v.id == r.id));
        }
    }

    #[test]
    fn shrunk_by_half_stops_cleanup() {
        let mut vues = jours("essai/web", 100);
        vues.extend(jours("essai/base", 100));
        for v in &mut vues[..3] {
            v.octets = 499;
        }
        let t = tri(&vues);
        assert!(t.retires.iter().all(|r| r.service == "essai/base"));
        assert!(!t.retires.is_empty());
        let [r] = &t.retrecis[..] else {
            panic!("{t:?}")
        };
        assert_eq!((r.avant_octets, r.octets), (1000, 499));
        assert_eq!((r.avant, r.date), (vues[3].date, vues[2].date));
        // La moitié juste n'est pas moins de la moitié.
        vues[..3].iter_mut().for_each(|v| v.octets = 500);
        assert_eq!(tri(&vues).retrecis, []);
        vues[..3].iter_mut().for_each(|v| v.octets = 0);
        // Acceptée, le ménage reprend, même quand cette copie-là sera partie.
        let mut regle = Regle::new("dsm01");
        regle.acceptes.insert("essai/web".into(), vues[2].date);
        let maintenant = quand("2026-12-20T12:00:00Z");
        for sans in [None, Some(2)] {
            let mut vues = vues.clone();
            sans.map(|n| vues.remove(n));
            let t = trier(&vues, regle.clone(), maintenant).unwrap();
            assert_eq!(t.retrecis, []);
            assert!(t.retires.iter().any(|r| r.service == "essai/web"));
        }
        // Un accord daté du futur ne cache rien.
        let mut futur = regle.clone();
        let an = Duration::from_secs(365 * 24 * 3600);
        futur.acceptes.insert("essai/web".into(), maintenant + an);
        assert_eq!(trier(&vues, futur, maintenant).unwrap().retrecis.len(), 1);
        // Mais pas si elle rétrécit encore.
        vues[1].octets = 1000;
        assert_eq!(trier(&vues, regle, maintenant).unwrap().retrecis.len(), 1);
    }
}
