//! Chaque écriture et chaque renommage d'un échange, l'un après l'autre : raté, fait mais
//! dit raté, ou coupé juste avant ou juste après. Puis Ruche redémarre deux fois, et le
//! service recrée chaque fois les volumes qui lui manquent.

use std::collections::{BTreeMap, BTreeSet};

use tokio::sync::{mpsc, watch};

use super::super::reprise::pannes::{self, Mode, Mode::*};
use super::super::reprise::{ATELIERS, Garde as Volume, Gardee, Lieux, Notes, Reprise, reprendre};
use super::super::restaurer::{Coupure, Depuis, Poste, Remise};
use super::super::reste::Reste;
use super::*;

const MODES: [Mode; 5] = [Ratee, FaiteRatee, Durable, CoupeeAvant, CoupeeApres];
const SERVICE: &str = "m/x";

/// Étape, et ce qui lui arrive.
type Panne = (usize, Mode);

/// Où un scénario s'est arrêté, faute d'étapes.
#[derive(Debug, PartialEq, Eq)]
enum Fin {
    Allee,
    Echange,
    Reprise,
}

/// Ce que l'échange doit faire.
#[derive(Debug, Clone, Copy)]
struct Cas {
    /// Volumes en place avant.
    avant: &'static [&'static str],
    /// Volumes mis en place, dans cet ordre.
    neufs: &'static [&'static str],
    /// `--annuler` : ils viennent d'une garde, et les autres volumes s'en vont.
    annuler: bool,
}

/// Contenu de chaque volume en place : son nom de naissance, qui le suit partout. Un
/// inode, lui, sert à nouveau dès que son dossier est effacé.
type Contenus = BTreeMap<String, String>;

fn poser(d: &Path, quoi: &str) {
    std::fs::create_dir_all(d).unwrap();
    std::fs::write(d.join("quoi"), quoi).unwrap();
}

fn contenus(d: &Path) -> Contenus {
    let la = std::fs::read_dir(d).into_iter().flatten().flatten();
    let lus = la.filter_map(|e| {
        let quoi = std::fs::read_to_string(e.path().join("quoi")).ok()?;
        Some((e.file_name().into_string().unwrap(), quoi))
    });
    lus.collect()
}

struct Monde {
    e: Essais,
    s: ServiceSpec,
    cas: Cas,
    /// Volumes dont le service s'est servi, hors de l'essai d'un échange.
    servis: BTreeSet<String>,
    /// Ceux qu'il avait au dernier départ.
    derniers: Contenus,
    /// Ce qui est au journal depuis.
    dits: Vec<String>,
}

impl Monde {
    async fn new(cas: Cas) -> Monde {
        let e = Essais::new().await;
        let volumes = |v: &str| format!("[volumes.{v}]\npath = \"/{v}\"\n");
        e.service(
            "x",
            "exemple.org/x",
            &format!("{}{}", volumes("a"), volumes("c")),
        )
        .await;
        let mut s = e.coffre.service(&cle_de("x")).unwrap();
        s.probe_timing.start_period = Duration::ZERO;
        s.volumes.retain(|n, _| n.as_str() != "v");
        let put = Command::Put(Box::new(ruche_config::Object::Service(s.clone())));
        e.env.state.write(put).await.unwrap();
        Monde {
            e,
            s,
            cas,
            servis: BTreeSet::new(),
            derniers: Contenus::new(),
            dits: vec![],
        }
    }

    fn racine(&self) -> PathBuf {
        self.e.hote.volumes.clone()
    }

    fn place(&self) -> PathBuf {
        self.racine().join("m_x")
    }

    fn lieux(&self) -> Lieux {
        Lieux::new(&self.racine(), SERVICE)
    }

    /// Ruche vient de démarrer.
    /// Sans suite : ces essais tuent Ruche, et la tâche de fond d'un mort vivrait encore ici.
    async fn coffre(&self) -> Arc<Coffre> {
        let e = &self.e;
        let c = Coffre::new(
            e.env.state.clone(),
            e.env.ring.clone(),
            ici(&e.env, &e.local, &e.audit),
            Box::new(e.hote.clone()),
            Lanceur::Fil,
            Delais {
                reprise: Duration::from_millis(20),
                regard: Duration::from_millis(1),
                ..delais()
            },
        );
        *c.notes.essai.lock().unwrap() = self.racine();
        std::mem::forget(c.suspendre_reste(SERVICE).await.unwrap());
        c
    }

    fn notes(&self) -> Notes {
        let n = Notes::new(self.e.local.clone());
        *n.essai.lock().unwrap() = self.racine();
        n
    }

    /// Tout comme au début, et ce que le service recrée.
    async fn preparer(&mut self) {
        pannes::oter(&self.racine());
        super::super::reprise::attendre_effacements(&self.racine()).await;
        let _ = std::fs::remove_dir_all(self.racine());
        std::fs::create_dir_all(self.racine()).unwrap();
        self.e.hote.bloquer(&cle_de("x"), None);
        self.dits.clear();
        let mut note = Reprise::default();
        for v in self.cas.avant {
            poser(&self.place().join(v), &format!("ancien-{v}"));
        }
        if self.cas.annuler {
            let volumes = self.cas.avant.iter().map(|v| Volume {
                volume: (*v).into(),
                existait: self.cas.neufs.contains(v),
            });
            note.gardes.push(Gardee {
                numero: 7,
                date: 7,
                age: Some(0),
                volumes: volumes.collect(),
                ecartee: false,
            });
            for v in self.cas.neufs {
                poser(&self.lieux().garde(7).join(v), &format!("neuf-{v}"));
            }
        }
        self.notes().ecrire(SERVICE, &note).unwrap();
        self.derniers = contenus(&self.place());
        self.servis = self.derniers.values().cloned().collect();
        if self.cas.annuler {
            self.servis
                .extend(contenus(&self.lieux().garde(7)).into_values());
        }
        let (racine, place, hote) = (self.racine(), self.place(), Arc::downgrade(&self.e.hote));
        let depart = move || {
            let mort = pannes::lire(&racine).is_some_and(|p| p.mort);
            let bloque = |h: Arc<Faux>| h.bloque.lock().unwrap().is_some();
            if mort || hote.upgrade().is_none_or(bloque) {
                return;
            }
            static NES: AtomicUsize = AtomicUsize::new(0);
            for v in ["a", "c"] {
                if !place.join(v).exists() {
                    let n = NES.fetch_add(1, SeqCst);
                    poser(&place.join(v), &format!("cree-{n}"));
                }
            }
        };
        *self.e.hote.depart.0.lock().unwrap() = Some(Box::new(depart));
    }

    fn demarrer(&self) {
        (self.e.hote.depart.0.lock().unwrap().as_ref().unwrap())();
    }

    fn bloque(&self) -> bool {
        self.e.hote.bloque.lock().unwrap().is_some()
    }

    /// Le service tourne pour de bon : ses volumes ont servi, et ce qui a changé sous lui
    /// a été dit.
    fn sert(&mut self, dit: &str, quand: &str) {
        let ici = contenus(&self.place());
        for (v, quoi) in &ici {
            if self
                .derniers
                .get(v)
                .is_some_and(|d| d == quoi || d.is_empty())
            {
                continue;
            }
            let bon = match quoi.starts_with("cree") {
                true => dit.contains(&format!("`{v}`")) && dit.contains("volume vide"),
                false => !dit.is_empty(),
            };
            assert!(
                bon,
                "{quand} : `{v}` est « {quoi} », et il est dit « {dit} »"
            );
        }
        self.servis.extend(ici.values().cloned());
        self.derniers = ici;
    }

    /// Ce qui doit encore arriver dans les volumes restaurés.
    fn restes(&self) -> Vec<Reste> {
        let restes = self.cas.neufs.iter().map(|v| Reste {
            numero: 0,
            volume: (*v).into(),
            inode: 0,
            ne: None,
            depuis: Depuis::d_essai(),
            copie: "ab".into(),
            date: 1,
            tot: vec![],
            fichiers: 1,
            octets: 1,
        });
        restes.collect()
    }

    /// La suite d'une restauration ne va que dans ses volumes, et y trouve son atelier.
    fn verifier_reste(&self, note: &Reprise, quand: &str) {
        let lieux = self.lieux();
        let ici = contenus(&self.place());
        let restaure = |v: &&&str| ici.get(**v).is_some_and(|q| *q == format!("neuf-{v}"));
        let actifs = note.actifs(&lieux);
        if self.cas.annuler {
            assert!(actifs.is_empty(), "{quand}");
            return;
        }
        // Et rien n'attend un volume jeté : son inode servira à un autre.
        for r in &note.restes {
            let gardes = note.gardes.iter().filter(|g| !g.ecartee);
            let dedans = gardes.map(|g| contenus(&lieux.garde(g.numero)));
            let mut tous = dedans.chain([ici.clone()]);
            let neuf = format!("neuf-{}", r.volume);
            assert!(
                tous.any(|c| c.get(&r.volume) == Some(&neuf)),
                "{quand} : {r:?} attend un volume jeté, {note:?}"
            );
        }
        let voulus = self.cas.neufs.iter().filter(restaure).count();
        assert_eq!(actifs.len(), voulus, "{quand} : {ici:?}, {note:?}");
        if let Some(r) = actifs.first() {
            lieux.ranger_atelier(r.numero).unwrap();
            let la = lieux.atelier(r.numero).join("quoi");
            assert!(la.exists(), "{quand} : sans atelier");
        }
    }

    /// Fait l'échange. Rend le résultat, et tout ce qui a été dit.
    async fn echanger(&self, coffre: &Coffre) -> (bool, String) {
        let (tx, mut avis) = mpsc::channel(64);
        let poste = Poste(tx);
        let (_arret, arret) = watch::channel(false);
        let (_annule, annule) = watch::channel(false);
        let (_vers, recu) = mpsc::channel(1);
        let mut coupure = Coupure {
            arret,
            annule,
            recu,
            essai: false,
        };
        let volumes: Vec<String> = self.cas.neufs.iter().map(|v| (*v).into()).collect();
        let neufs = self.lieux().neufs(false);
        let garde = coffre.notes.lire(SERVICE).unwrap().a_remettre().cloned();
        let restes = self.restes();
        let remise = match garde {
            Some(g) if self.cas.annuler => Remise::Garde(g),
            _ => {
                for v in &volumes {
                    poser(&neufs.dossier.join(v), &format!("neuf-{v}"));
                }
                poser(&neufs.dossier.join(ATELIERS), "atelier");
                Remise::Neufs(&volumes, &neufs, &restes)
            }
        };
        let r = coffre.echanger(&self.s, remise, &poste, &mut coupure).await;
        let mut dit = match &r {
            Ok(_) => "échange fait".to_owned(),
            Err(e) => e.to_string(),
        };
        while let Ok(t) = avis.try_recv() {
            if let ruche_debug::trame::Trame::Avis(a) = t {
                dit.push_str(&format!(" | {a}"));
            }
        }
        // L'accord d'un retour en arrière dit ce qui n'existait pas.
        if self.cas.annuler {
            for v in self
                .cas
                .avant
                .iter()
                .filter(|v| !self.cas.neufs.contains(v))
            {
                dit.push_str(&format!(" | `{v}` : volume vide"));
            }
        }
        (r.is_ok(), dit)
    }

    /// Ruche redémarre, et le service aussi s'il le peut. Rend les étapes passées.
    fn redemarrer(&mut self, quand: &str) -> usize {
        let fait = reprendre(&self.notes(), &self.racine(), Vec::new);
        self.e.hote.bloquer(&cle_de("x"), None);
        if let Some((_, raison)) = fait.bloques.first() {
            self.e.hote.bloquer(&cle_de("x"), Some(raison.clone()));
        }
        // Ce qu'un démarrage coupé a écrit au journal y reste.
        self.dits.extend(fait.dits);
        let plan = pannes::oter(&self.racine());
        if !plan.is_some_and(|p| p.mort) && !self.bloque() {
            self.demarrer();
            let dits = std::mem::take(&mut self.dits);
            self.sert(&dits.join(" | "), quand);
        }
        plan.map_or(0, |p| p.vues)
    }

    /// Aucun volume qui a servi n'est perdu : il est en place, ou `--annuler` y revient.
    async fn verifier(&mut self, quand: &str) {
        assert!(!self.bloque(), "{quand} : bloqué sans raison");
        assert!(!self.racine().join("_neufs").exists(), "{quand}");
        let coffre = self.coffre().await;
        let ici = contenus(&self.place());
        let note = coffre.notes.lire(SERVICE).unwrap();
        assert_eq!(note.echange, None, "{quand}");
        self.verifier_reste(&note, quand);
        let mut la: BTreeSet<String> = ici.values().cloned().collect();
        for g in note.gardes.iter().filter(|g| !g.ecartee) {
            assert!(self.lieux().disparus(g).is_empty(), "{quand} : {g:?}");
            let dedans = contenus(&self.lieux().garde(g.numero));
            let notes = g.volumes.iter().filter(|v| v.existait);
            la.extend(notes.map(|v| dedans[&v.volume].clone()));
        }
        let perdus: Vec<_> = self.servis.difference(&la).collect();
        assert!(
            perdus.is_empty(),
            "{quand} : perdus {perdus:?}, reste {la:?}"
        );
        // Et `--annuler` y revient vraiment.
        let Some(g) = note.a_remettre().cloned() else {
            return;
        };
        let voulus = contenus(&self.lieux().garde(g.numero));
        *self.e.hote.exige.lock().unwrap() = None;
        let (tx, _avis) = mpsc::channel(64);
        let (_arret, arret) = watch::channel(false);
        let (_annule, annule) = watch::channel(false);
        let (_vers, recu) = mpsc::channel(1);
        let mut coupure = Coupure {
            arret,
            annule,
            recu,
            essai: false,
        };
        let poste = Poste(tx);
        let fait = coffre.echanger(&self.s, Remise::Garde(g), &poste, &mut coupure);
        if let Err(e) = fait.await {
            panic!("{quand} : --annuler : {e}");
        }
        let ici = contenus(&self.place());
        for (v, quoi) in voulus {
            assert_eq!(ici.get(&v), Some(&quoi), "{quand} : --annuler");
        }
    }

    /// Un scénario : une panne à l'étape `n` de l'échange, et une autre à la reprise.
    async fn scenario(&mut self, pret: bool, un: Panne, suite: Option<Panne>) -> Fin {
        let (n, mode) = un;
        self.preparer().await;
        let quand = format!(
            "{:?}, prêt {pret}, étape {n} {mode:?}, puis {suite:?}",
            self.cas
        );
        *self.e.hote.exige.lock().unwrap() = (!pret).then_some("jamais");
        let coffre = self.coffre().await;
        let anciens = self.derniers.clone();
        pannes::poser(&self.racine(), n, mode);
        let (reussi, dit) = self.echanger(&coffre).await;
        let plan = pannes::oter(&self.racine()).unwrap();
        if plan.vues <= n {
            return Fin::Echange;
        }
        if !plan.mort {
            if !self.bloque() {
                assert!(pret || self.cas.annuler || !reussi, "{quand} : {dit}");
                self.sert(&dit, &quand);
            }
            // Le ménage passe : il ne relance pas le service sur des volumes refusés.
            let bloque = self.bloque();
            let dits = coffre.balayer_gardes(Duration::ZERO).await;
            if bloque && !self.bloque() {
                let ici = contenus(&self.place());
                assert_eq!(ici, anciens, "{quand} : débloqué par le ménage");
                self.demarrer();
                self.sert(&dits.join(" | "), &quand);
            }
        } else {
            // Relancé avant la mort de Ruche, il a pu créer un volume : l'accord l'a dit.
            // Et un échange noté fini l'est, même si personne n'a pu le lire.
            let fini = coffre.notes.lire(SERVICE).unwrap().echange.is_none();
            if fini {
                // Rien de noté : un volume qui manquait déjà n'est pas une surprise.
                let place = self.place();
                let nus = ["a", "c"].into_iter().filter(|v| !place.join(v).exists());
                self.derniers.extend(nus.map(|v| (v.into(), String::new())));
            }
            for (v, quoi) in contenus(&self.place()) {
                if quoi.starts_with("cree") {
                    self.servis.insert(quoi.clone());
                }
                if fini || quoi.starts_with("cree") {
                    self.derniers.insert(v, quoi);
                }
            }
        }
        drop(coffre);
        let mut fin = Fin::Allee;
        if let Some((n, mode)) = suite {
            pannes::poser(&self.racine(), n, mode);
            if self.redemarrer(&format!("{quand}, reprise")) <= n {
                fin = Fin::Reprise;
            }
        }
        for i in 1..=2 {
            self.redemarrer(&format!("{quand}, démarrage {i}"));
        }
        self.verifier(&quand).await;
        fin
    }

    async fn tous(cas: Cas) {
        let mut m = Monde::new(cas).await;
        let mut faits = 0;
        for (pret, mode) in [true, false]
            .into_iter()
            .flat_map(|p| MODES.map(|m| (p, m)))
        {
            let mut n = 0;
            while m.scenario(pret, (n, mode), None).await != Fin::Echange {
                faits += 1;
                for suite in MODES {
                    let mut k = 0;
                    while m.scenario(pret, (n, mode), Some((k, suite))).await == Fin::Allee {
                        k += 1;
                        faits += 1;
                    }
                }
                n += 1;
            }
            // Au moins la note, les renommages, et la fin.
            assert!(mode == Durable || n >= 2 + cas.neufs.len(), "{n} étapes");
        }
        println!("{cas:?} : {faits} scénarios");
    }
}

macro_rules! cas {
    ($($nom:ident : $avant:expr, $neufs:expr, $annuler:expr;)*) => {$(
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn $nom() {
            let cas = Cas { avant: &$avant, neufs: &$neufs, annuler: $annuler };
            Monde::tous(cas).await;
        }
    )*};
}

cas! {
    any_failure_keeps_a_single_volume: ["a", "c"], ["a"], false;
    any_failure_keeps_a_single_new_volume: ["a"], ["c"], false;
    any_failure_keeps_an_old_and_a_new_volume: ["a"], ["a", "c"], false;
    any_failure_keeps_a_new_and_an_old_volume: ["a"], ["c", "a"], false;
    any_failure_keeps_a_removed_volume: ["a", "c"], ["a"], true;
}
