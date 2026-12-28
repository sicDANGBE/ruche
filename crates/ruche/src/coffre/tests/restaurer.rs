//! Restaurations de bout en bout, sur des dossiers ordinaires. Les volumes chiffrés,
//! leurs propriétaires et les vraies instances : `tests/coffre_vm.rs`.

use std::io;

use ruche_api::{Live, Restauration};
use ruche_debug::trame::Trame;
use tokio::io::AsyncWriteExt;

use super::super::banc::{Banc, Entree};
use super::*;

/// Une base à part : ses commandes tournent ici, dans son volume.
pub struct FauxBanc(pub PathBuf);

impl Entree for Option<tokio::process::ChildStdin> {
    fn ecrire<'a>(&'a mut self, octets: &'a [u8]) -> BoxFuture<'a, io::Result<()>> {
        Box::pin(async move { self.as_mut().unwrap().write_all(octets).await })
    }

    fn fermer(&mut self) -> BoxFuture<'_, io::Result<()>> {
        drop(self.take());
        Box::pin(async { Ok(()) })
    }
}

impl FauxBanc {
    fn commande(&self, c: &[String]) -> tokio::process::Command {
        let mut p = tokio::process::Command::new(&c[0]);
        p.args(&c[1..]).current_dir(&self.0).kill_on_drop(true);
        p
    }
}

impl Banc for FauxBanc {
    fn charger(&self, commande: &[String]) -> Result<(Box<dyn Entree>, Export), String> {
        let mut p = self.commande(commande);
        let p = p.stdin(Stdio::piped()).stdout(Stdio::null());
        let mut enfant = p.spawn().map_err(|e| e.to_string())?;
        let entree = enfant.stdin.take();
        let fin = Box::pin(async move {
            let s = enfant.wait().await.map_err(|e| e.to_string())?;
            Ok((s.code().unwrap_or(137), String::new()))
        });
        Ok((Box::new(entree), fin))
    }

    fn exporter(&self, commande: &[String], sortie: OwnedFd) -> Result<Export, String> {
        let mut p = self.commande(commande);
        let mut enfant = p.stdout(sortie).spawn().map_err(|e| e.to_string())?;
        drop(p);
        Ok(Box::pin(async move {
            let s = enfant.wait().await.map_err(|e| e.to_string())?;
            Ok((s.code().unwrap_or(137), String::new()))
        }))
    }

    fn arreter(self: Box<Self>) -> BoxFuture<'static, Result<(), Echec>> {
        Box::pin(async { Ok(()) })
    }
}

fn demande(service: &str) -> Restauration {
    Restauration {
        service: cle_de(service),
        copie: None,
        depuis: None,
        annuler: false,
    }
}

/// Attend une proposition, ou la fin. Rend aussi la clôture.
pub(super) async fn suite(l: &mut Live) -> (Value, Option<i32>) {
    let mut dit = Value::Null;
    loop {
        match l.output.recv().await.expect("une clôture d'abord") {
            Trame::Donnees(b) => {
                dit = serde_json::from_slice(&b).unwrap();
                if !dit["proposition"].is_null() {
                    return (dit, None);
                }
            }
            Trame::Cloture { code, .. } => return (dit, Some(code)),
            _ => {}
        }
    }
}

async fn accepter(l: &mut Live) -> (Value, i32) {
    l.input.send(Trame::Ligne("oui".into())).await.unwrap();
    let (v, code) = suite(l).await;
    (v, code.expect("finie"))
}

impl Essais {
    /// Un service `m/site`, ses fichiers dans son volume à lui, copié une fois.
    async fn site(&self) -> Instantane {
        self.fichiers("site", "").await;
        self.ecrire("page", "bonjour");
        self.ecrire("sous/dossier/page", "salut");
        let i = self.copier("site").await.unwrap();
        self.relire().await;
        i
    }

    fn volume_de(&self, service: &str) -> PathBuf {
        self.hote.volumes.join(format!("m_{service}/v"))
    }

    fn ecrire(&self, nom: &str, texte: &str) {
        let f = self.volume_de("site").join(nom);
        std::fs::create_dir_all(f.parent().unwrap()).unwrap();
        std::fs::write(f, texte).unwrap();
    }

    fn lu(&self, nom: &str) -> Option<String> {
        std::fs::read_to_string(self.volume_de("site").join(nom)).ok()
    }

    fn restaurer(&self, r: Restauration) -> Live {
        self.coffre.clone().restaurer(r)
    }

    /// Ni volume neuf ni volume gardé.
    fn sans_trace(&self) -> bool {
        let reste = |n: &str| {
            let d = self.hote.volumes.join(n).join("m_site");
            d.is_dir() && !vide(&d)
        };
        !reste("_neufs") && !reste("_gardes")
    }

    /// Second disque, sur un autre tmpfs.
    async fn second_disque(&self) -> tempfile::TempDir {
        let d = tempfile::tempdir_in("/dev/shm").unwrap();
        self.declarer_disque("usb", d.path()).await;
        let s = "[sauvegarde]\nvers = [\"coffre\", \"usb\"]\n";
        self.service("site", "exemple.org/site", s).await;
        d
    }
}

/// Abîme tous les paquets d'un dépôt.
fn abimer(depot: &Path) {
    let mut n = 0;
    for d in std::fs::read_dir(depot.join("data")).unwrap().flatten() {
        for f in std::fs::read_dir(d.path()).unwrap().flatten() {
            abimer_paquet(&f.path());
            n += 1;
        }
    }
    assert!(n > 0);
}

/// Le début seulement : la table, à la fin, se lit encore.
fn abimer_paquet(p: &Path) {
    let mut b = std::fs::read(p).unwrap();
    b.iter_mut().take(20).for_each(|o| *o ^= 0xff);
    std::fs::remove_file(p).unwrap();
    std::fs::write(p, b).unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restored_files_replace_the_volume_and_undo_brings_it_back() {
    let e = Essais::new().await;
    let i = e.site().await;
    e.ecrire("page", "ecrasee");
    e.ecrire("depuis", "la copie");
    std::fs::remove_dir_all(e.volume_de("site").join("sous")).unwrap();

    let mut l = e.restaurer(demande("site"));
    let (p, fin) = suite(&mut l).await;
    assert_eq!(fin, None, "{p}");
    assert_eq!(p["copie"], i.id.to_string());
    assert_eq!((&p["octets"], &p["fichiers"]), (&json!(12), &json!(2)));
    assert_eq!(
        (&p["disque"], &p["complet"]),
        (&json!("coffre"), &json!(true))
    );
    // Rien n'a changé avant l'accord.
    assert_eq!(e.lu("page").as_deref(), Some("ecrasee"));
    assert!(e.hote.arrets.lock().unwrap().is_empty());

    let (v, code) = accepter(&mut l).await;
    assert_eq!(code, 0, "{v}");
    assert_eq!(e.lu("page").as_deref(), Some("bonjour"));
    assert_eq!(e.lu("sous/dossier/page").as_deref(), Some("salut"));
    assert_eq!(e.lu("depuis"), None);
    assert_eq!(*e.hote.arrets.lock().unwrap(), ["arrêté", "relancé"]);
    assert!(!e.hote.volumes.join("_neufs/m_site").exists());

    e.ecrire("apres", "la restauration");
    let annuler = || Restauration {
        annuler: true,
        ..demande("site")
    };
    let mut l = e.restaurer(annuler());
    let (p, _) = suite(&mut l).await;
    assert_eq!(p["proposition"], "annuler", "{p}");
    assert_eq!(accepter(&mut l).await.1, 0);
    assert_eq!(e.lu("page").as_deref(), Some("ecrasee"));
    assert_eq!(e.lu("depuis").as_deref(), Some("la copie"));
    // Et dans l'autre sens : ce qui a été écrit depuis n'est pas perdu non plus.
    let mut l = e.restaurer(annuler());
    suite(&mut l).await;
    assert_eq!(accepter(&mut l).await.1, 0);
    assert_eq!(e.lu("apres").as_deref(), Some("la restauration"));
    e.relire().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn refusal_changes_nothing() {
    let e = Essais::new().await;
    e.site().await;
    e.ecrire("page", "apres");
    for (cas, voulu) in [
        ("interruption", "R1730"),
        ("depart", ""),
        ("annuler", "R1730"),
        ("arret", "R1725"),
    ] {
        let mut l = e.restaurer(demande("site"));
        let (p, _) = suite(&mut l).await;
        assert_eq!(p["proposition"], "restaurer", "{cas} : {p}");
        match cas {
            "interruption" => l.input.send(Trame::Interruption).await.unwrap(),
            "depart" => {
                let (rien, _) = tokio::sync::mpsc::channel(1);
                l.input = rien;
            }
            "annuler" => {
                let (v, _) = suite(&mut e.restaurer(demande("site"))).await;
                assert_eq!(v["code"], "R1731", "une seule à la fois : {v}");
                let r = Restauration {
                    annuler: true,
                    ..demande("site")
                };
                let (v, code) = suite(&mut e.restaurer(r)).await;
                assert_eq!(code, Some(0), "{v}");
            }
            _ => e.coffre.arreter().await,
        }
        let (v, code) = suite(&mut l).await;
        assert_eq!(code, Some(1), "{cas}");
        assert!(voulu.is_empty() || v["code"] == voulu, "{cas} : {v}");
        assert_eq!(e.lu("page").as_deref(), Some("apres"));
        assert!(e.sans_trace(), "{cas}");
    }
    assert!(e.hote.arrets.lock().unwrap().is_empty(), "jamais arrêté");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failing_probe_rolls_back() {
    let e = Essais::new().await;
    e.site().await;
    e.ecrire("schema", "neuf");
    let neuf = std::fs::metadata(e.volume_de("site")).unwrap();
    *e.hote.exige.lock().unwrap() = Some("schema");
    let mut l = e.restaurer(demande("site"));
    suite(&mut l).await;
    let (v, code) = accepter(&mut l).await;
    assert_eq!((v["code"].as_str(), code), (Some("R1732"), 1), "{v}");
    assert_eq!(e.lu("schema").as_deref(), Some("neuf"));
    use std::os::unix::fs::MetadataExt;
    let apres = std::fs::metadata(e.volume_de("site")).unwrap();
    assert_eq!(apres.ino(), neuf.ino(), "le même volume");
    assert!(e.sans_trace());
    let r = Restauration {
        annuler: true,
        ..demande("site")
    };
    let (v, _) = suite(&mut e.restaurer(r)).await;
    assert_eq!(v["code"], "R1731", "rien à annuler : {v}");
    let cycle = ["arrêté", "relancé"].repeat(2);
    assert_eq!(*e.hote.arrets.lock().unwrap(), cycle);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn damaged_copy_falls_back_to_the_other_disk() {
    let e = Essais::new().await;
    e.site().await;
    let usb = e.second_disque().await;
    let faits = e.coffre.copier(&cle_de("site")).await.unwrap();
    assert!(faits.iter().all(|f| f.resultat.is_ok()), "{faits:?}");
    abimer(&e.depot());
    let mut l = e.restaurer(demande("site"));
    let (p, _) = suite(&mut l).await;
    assert_eq!(
        (&p["disque"], &p["complet"]),
        (&json!("usb"), &json!(true)),
        "{p}"
    );
    assert!(p["avertissements"].to_string().contains("coffre"), "{p}");
    assert_eq!(accepter(&mut l).await.1, 0);
    assert_eq!(e.lu("sous/dossier/page").as_deref(), Some("salut"));

    // Les deux abîmées : rien d'entier à remettre, et le service continue.
    abimer(&usb.path().join("machine-1-1"));
    e.ecrire("page", "apres");
    let (v, code) = suite(&mut e.restaurer(demande("site"))).await;
    if code.is_none() {
        assert_eq!(v["complet"], false, "{v}");
        assert!(v["manquants_total"].as_u64() > Some(0), "{v}");
    }
    assert_eq!(e.lu("page").as_deref(), Some("apres"));
}

/// Un seul disque, un fichier perdu : l'accord dit lequel, et le reste revient.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn what_is_missing_is_named_before_the_agreement() {
    let e = Essais::new().await;
    e.site().await;
    let mot = e.mot().await;
    // Les paquets de contenu seulement : les dossiers se lisent encore.
    let index = e.restic(&e.depot(), &mot, &["list", "index"]);
    for id in String::from_utf8(index).unwrap().split_whitespace() {
        let v = e.restic(&e.depot(), &mot, &["cat", "index", id]);
        let v: Value = serde_json::from_slice(&v).unwrap();
        for p in v["packs"].as_array().unwrap() {
            if p["blobs"][0]["type"] == "data" {
                let id = p["id"].as_str().unwrap();
                abimer_paquet(&e.depot().join("data").join(&id[..2]).join(id));
            }
        }
    }
    let mut l = e.restaurer(demande("site"));
    let (v, code) = suite(&mut l).await;
    assert_eq!((code, &v["complet"]), (None, &json!(false)), "{v}");
    assert!(v["manquants"].to_string().contains("dossier/page"), "{v}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn not_enough_space_is_said_before_starting() {
    let e = Essais::new().await;
    e.site().await;
    e.hote.libre.store(10 << 20, SeqCst);
    let (v, code) = suite(&mut e.restaurer(demande("site"))).await;
    assert_eq!((v["code"].as_str(), code), (Some("R1727"), Some(1)), "{v}");
    assert!(
        v["erreur"].as_str().unwrap().contains("il reste 10 Mio"),
        "{v}"
    );
    assert!(e.sans_trace() && !e.hote.volumes.join("_neufs").exists());
}

/// Une base dont l'export est le contenu de `base`, dans son volume.
async fn base(e: &Essais, load: &str) {
    let v = e.volume_de("base");
    std::fs::create_dir_all(&v).unwrap();
    std::fs::write(v.join("base"), "\\restrict a\n1\n2\n\\unrestrict a\n").unwrap();
    let export = format!("cd {}; cat base", v.display());
    let s = |export: &str| {
        let (export, load) = (
            json!(["/bin/sh", "-c", export]),
            json!(["/bin/sh", "-c", load]),
        );
        format!("[sauvegarde]\nvers = [\"coffre\"]\nexport = {export}\n[load]\ncommand = {load}\n")
    };
    e.service("base", "exemple.org/postgres", &s(&export)).await;
    e.copier("base").await.unwrap();
    // La même commande, dans l'instance à part.
    e.service("base", "exemple.org/postgres", &s("cat base"))
        .await;
    std::fs::write(v.join("base"), "perdue\n").unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn export_is_reloaded_apart_and_compared() {
    let lue = |e: &Essais| std::fs::read_to_string(e.volume_de("base").join("base")).unwrap();
    // Un autre mot au hasard, comme `pg_dump` : c'est le même contenu.
    let e = Essais::new().await;
    base(&e, "sed 's/restrict a/restrict b/' > base").await;
    let mut l = e.restaurer(demande("base"));
    let (p, _) = suite(&mut l).await;
    assert_eq!(p["avertissements"], json!([]), "{p}");
    assert_eq!(lue(&e), "perdue\n");
    assert_eq!(accepter(&mut l).await.1, 0);
    assert_eq!(lue(&e), "\\restrict b\n1\n2\n\\unrestrict b\n");

    // Rechargée de travers : dit avant l'accord.
    let e = Essais::new().await;
    base(&e, "sed s/2/3/ > base").await;
    let (p, _) = suite(&mut e.restaurer(demande("base"))).await;
    assert!(
        p["avertissements"].to_string().contains("pas identique"),
        "{p}"
    );

    // Refusée par la base, ou lue à moitié : rien ne change.
    for load in ["cat > /dev/null; exit 3", "head -c 1 > base"] {
        let e = Essais::new().await;
        base(&e, load).await;
        let (v, code) = suite(&mut e.restaurer(demande("base"))).await;
        let peu = load.starts_with("head") && code.is_none();
        // Un petit export tient dans le tube : la commande a tout reçu, et c'est
        // le contrôle qui parle.
        assert!(
            v["code"] == "R1729"
                || peu && v["avertissements"].to_string().contains("pas identique"),
            "{load} : {v}"
        );
        assert_eq!(lue(&e), "perdue\n");
    }
}

/// Dossier remonté sur lui-même en lecture seule, le temps d'un test.
struct Fige(PathBuf);

impl Fige {
    fn new(d: &Path) -> Fige {
        let monter = |args: &[&str]| {
            let mut c = std::process::Command::new("mount");
            assert!(c.args(args).arg(d).status().unwrap().success(), "{args:?}");
        };
        monter(&["--bind", d.to_str().unwrap()]);
        let f = Fige(d.to_owned());
        monter(&["-o", "remount,bind,ro"]);
        f
    }
}

impl Drop for Fige {
    fn drop(&mut self) {
        let _ = std::process::Command::new("umount")
            .arg("-l")
            .arg(&self.0)
            .status();
    }
}

/// Une base aussi se recharge d'un disque en lecture seule, et c'est dit.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn read_only_disk_reloads_an_export_and_says_so() {
    if !rustix::process::geteuid().is_root() {
        eprintln!("sauté : il faut être root");
        return;
    }
    let e = Essais::new().await;
    base(&e, "cat > base").await;
    let _fige = Fige::new(e.disque.path());
    let mut l = e.restaurer(demande("base"));
    let (p, _) = suite(&mut l).await;
    assert!(
        p["avertissements"].to_string().contains("sans verrou"),
        "{p}"
    );
    assert_eq!(accepter(&mut l).await.1, 0);
}

/// Clé renouvelée, pas encore de copie sous la neuve : l'ancien dépôt s'ouvre
/// avec la clé qu'il garde.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn copies_of_a_renewed_key_still_restore() {
    let e = Essais::new().await;
    e.site().await;
    e.coffre.renouveler().await.unwrap();
    e.ecrire("page", "apres");
    let mut l = e.restaurer(demande("site"));
    let (p, _) = suite(&mut l).await;
    assert_eq!(p["proposition"], "restaurer", "{p}");
    assert_eq!(accepter(&mut l).await.1, 0);
    assert_eq!(e.lu("page").as_deref(), Some("bonjour"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_older_copy_is_chosen_by_its_number() {
    let e = Essais::new().await;
    let vieille = e.site().await.id.to_string();
    e.ecrire("page", "deuxieme");
    e.copier("site").await.unwrap();
    let l = e.coffre.lister(&cle_de("site")).await;
    let copies = l[0]["copies"].as_array().unwrap();
    assert_eq!(copies.len(), 2, "{l:?}");
    assert_eq!(copies[1]["copie"], vieille, "la plus récente d'abord");
    let avec = |copie: &str| Restauration {
        copie: Some(copie.to_owned()),
        ..demande("site")
    };
    let (v, _) = suite(&mut e.restaurer(avec("zz"))).await;
    assert_eq!(v["code"], "R1726", "{v}");
    let mut l = e.restaurer(avec(&vieille[..10]));
    assert_eq!(suite(&mut l).await.0["copie"], vieille);
    assert_eq!(accepter(&mut l).await.1, 0);
    assert_eq!(e.lu("page").as_deref(), Some("bonjour"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn table_shows_each_disk_and_who_has_no_copy() {
    let e = Essais::new().await;
    e.site().await;
    let usb = e.second_disque().await;
    e.service("nu", "exemple.org/redis", "").await;
    let t = e.coffre.tableau();
    assert_eq!(t.len(), 2, "{t:?}");
    assert_eq!(
        (&t[0]["service"], &t[0]["sans_copie"]),
        (&json!("m/nu"), &json!(true))
    );
    let c = &t[1]["copies"];
    assert_eq!(
        (&c[0]["disque"], &c[0]["etat"]),
        (&json!("coffre"), &json!("bonne"))
    );
    assert_eq!(
        (&c[1]["disque"], &c[1]["etat"]),
        (&json!("usb"), &json!("jamais"))
    );
    drop(usb);
}
