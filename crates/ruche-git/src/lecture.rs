//! Lit la branche, sans rien garder d'une fois sur l'autre.

use std::collections::BTreeSet;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::AtomicBool;

use gix::objs::tree::EntryKind;
use gix::remote::fetch::{Shallow, Tags};
use gix::remote::ref_map;
use gix::{ObjectId, Repository, Tree, create, open};
use gix_transport::Protocol;
use gix_transport::client::blocking_io::http::Transport;
use ruche_config::{CONFIG_MAX, SourceMap, inline_with};

use crate::https::Https;
use crate::signature::controler;
use crate::{Contenu, Demande, Fichier, Lecture, Signature};

/// Commits demandés d'abord : de quoi retrouver celui qui est en service sans
/// tout l'historique.
const PROFONDEUR: u32 = 50;
/// Comme une requête à Ruche, avec de la place pour son enveloppe.
const TOTAL: usize = 1 << 20;
const FICHIERS: usize = 1000;
/// Sous-dossiers les uns dans les autres.
const NIVEAUX: usize = 32;

type Resultat<T> = Result<T, String>;

struct Distant<'a> {
    d: &'a Demande,
    https: Https,
}

/// Lit le dernier commit de la branche demandée.
pub fn lire(d: &Demande) -> Resultat<Lecture> {
    let distant = Distant {
        d,
        https: Https::new(d.acces.as_deref())?,
    };
    let (genre, tete) = distant.tete()?;
    if d.connu == Some(tete.to_string()) {
        return Ok(Lecture::Inchange);
    }
    let repo = depot(&d.travail.join("depot"), genre)?;
    let base = match &d.base {
        Some(b) => ObjectId::from_hex(b.as_bytes()).ok(),
        None => None,
    };
    let (profondeur, descend) = match base {
        Some(_) => (PROFONDEUR, false),
        None => (1, d.base.is_none()),
    };
    let tete = distant.tirer(
        &repo,
        Shallow::DepthAtRemote(profondeur.try_into().map_err(dire)?),
    )?;
    let mut suit = descend;
    if let Some(base) = base {
        suit = descend_de(&repo, tete, base)?;
        if !suit && repo.is_shallow().map_err(dire)? {
            distant.tirer(&repo, Shallow::undo())?;
            suit = descend_de(&repo, tete, base)?;
        }
    }
    contenu(&repo, tete, d, suit).map(|c| Lecture::Neuf(Box::new(c)))
}

fn dire(e: impl std::fmt::Display) -> String {
    e.to_string()
}

/// Sans aucune configuration de la machine : ni alias d'adresse, ni programme.
fn depot(ou: &Path, genre: gix::hash::Kind) -> Resultat<Repository> {
    let options = create::Options {
        object_hash: Some(genre),
        ..Default::default()
    };
    let r = gix::ThreadSafeRepository::init_opts(
        ou,
        create::Kind::Bare,
        options,
        open::Options::isolated(),
    );
    r.map(Into::into).map_err(dire)
}

impl Distant<'_> {
    /// L'erreur du serveur, plutôt que ce que `gix` en a compris.
    fn echec(&self, e: impl std::fmt::Display) -> String {
        self.https.raison().unwrap_or_else(|| dire(e))
    }

    fn preparer<'r>(&self, repo: &'r Repository) -> Resultat<gix::Remote<'r>> {
        let spec = format!("+refs/heads/{}:refs/heads/suivi", self.d.branche);
        repo.remote_at(self.d.url.as_str())
            .and_then(|r| r.with_refspecs([spec.as_str()], gix::remote::Direction::Fetch))
            .map(|r| r.with_fetch_tags(Tags::None))
            .map_err(dire)
    }

    fn transport(&self) -> Resultat<Transport<Https>> {
        let url = gix::url::parse(self.d.url.as_str()).map_err(dire)?;
        Ok(Transport::new_http(
            self.https.clone(),
            url,
            Protocol::V2,
            false,
        ))
    }

    /// Forme des numéros du dépôt, et dernier commit de la branche.
    fn tete(&self) -> Resultat<(gix::hash::Kind, ObjectId)> {
        let repo = depot(&self.d.travail.join("tete"), gix::hash::Kind::Sha1)?;
        let remote = self.preparer(&repo)?;
        let c = remote.to_connection_with_transport(self.transport()?);
        let vues = c.ref_map(gix::progress::Discard, ref_map::Options::default());
        let (vues, _) = vues.map_err(|e| self.echec(e))?;
        let voulue = format!("refs/heads/{}", self.d.branche);
        for r in &vues.remote_refs {
            let (nom, cible, _) = r.unpack();
            if nom == voulue.as_str()
                && let Some(id) = cible
            {
                return Ok((vues.object_hash, id.to_owned()));
            }
        }
        Err(format!(
            "la branche `{}` n'existe pas dans ce dépôt, ou il est vide",
            self.d.branche
        ))
    }

    /// Reçoit la branche, et rend son dernier commit.
    fn tirer(&self, repo: &Repository, profondeur: Shallow) -> Resultat<ObjectId> {
        let remote = self.preparer(repo)?;
        let c = remote.to_connection_with_transport(self.transport()?);
        c.prepare_fetch(gix::progress::Discard, ref_map::Options::default())
            .and_then(|p| {
                p.with_shallow(profondeur)
                    .receive(gix::progress::Discard, &AtomicBool::new(false))
            })
            .map_err(|e| self.echec(e))?;
        let r = repo.find_reference("refs/heads/suivi").map_err(dire)?;
        Ok(r.id().detach())
    }
}

/// Les numéros viennent du contenu : le serveur ne peut pas inventer un parent.
fn descend_de(repo: &Repository, tete: ObjectId, base: ObjectId) -> Resultat<bool> {
    for c in repo.rev_walk([tete]).all().map_err(dire)? {
        if c.map_err(dire)?.id == base {
            return Ok(true);
        }
    }
    Ok(false)
}

fn contenu(repo: &Repository, id: ObjectId, d: &Demande, suit: bool) -> Resultat<Contenu> {
    let commit = repo.find_commit(id).map_err(dire)?;
    let signature = match commit.signature().map_err(dire)? {
        Some((s, donnees)) => controler(&s.to_string(), &donnees.to_bstring(), &d.signatures),
        None => Signature::Absente,
    };
    let auteur = commit.author().map_err(dire)?;
    let titre = commit.message().map_err(dire)?.title.to_string();
    let court = |t: &str| t.trim().chars().take(200).collect::<String>();
    Ok(Contenu {
        commit: id.to_string(),
        titre: court(&titre),
        auteur: court(&auteur.name.to_string()),
        date: commit.time().map_err(dire)?.seconds,
        signature,
        suit,
        fichiers: commit
            .tree()
            .map_err(dire)
            .and_then(|a| fichiers(&a, &d.dossier)),
    })
}

/// Fichiers `*.toml` du dossier, comme `ruche apply -f` les enverrait.
fn fichiers(racine: &Tree<'_>, dossier: &str) -> Resultat<Vec<Fichier>> {
    let mut chemins = vec![];
    match dossier {
        "" => parcourir(racine, "", 0, &mut chemins)?,
        _ => {
            let e = racine.lookup_entry_by_path(dossier).map_err(dire)?;
            let e = e.filter(|e| e.mode().is_tree());
            let e = e.ok_or_else(|| format!("le dossier `{dossier}` n'est pas dans le dépôt"))?;
            let a = e.object().map_err(dire)?.into_tree();
            parcourir(&a, &format!("{dossier}/"), 0, &mut chemins)?;
        }
    }
    chemins.sort();
    let (mut lus, mut pris) = (vec![], BTreeSet::new());
    let (mut total, mut erreurs) = (0, vec![]);
    for nom in chemins {
        let texte = texte(racine, Path::new(&nom), TOTAL)?;
        let ici = Path::new(&nom).parent().unwrap_or(Path::new(""));
        let depuis = |vers: &Path| {
            let vers: PathBuf = ici
                .join(vers)
                .components()
                .filter(|c| *c != Component::CurDir)
                .collect();
            let t = self::texte(racine, &vers, CONFIG_MAX)?;
            Ok((vers, t))
        };
        match inline_with(Path::new(&nom), &texte, depuis) {
            Ok((texte, sources)) => {
                pris.extend(sources);
                total += texte.len();
                if total > TOTAL {
                    return Err("plus de 1 Mio de fichiers dans ce dossier".into());
                }
                lus.push(Fichier { nom, texte });
            }
            Err(diags) => {
                let map = SourceMap::new(Path::new(&nom), &texte);
                erreurs.extend(diags.iter().map(|d| d.render(&map)));
            }
        }
    }
    if !erreurs.is_empty() {
        return Err(erreurs.join("\n"));
    }
    // Un réglage pris par `depuis` peut finir par `.toml` : ce n'est pas un objet.
    lus.retain(|f| !pris.contains(Path::new(&f.nom)));
    Ok(lus)
}

fn parcourir(a: &Tree<'_>, prefixe: &str, niveau: usize, out: &mut Vec<String>) -> Resultat<()> {
    if niveau > NIVEAUX {
        return Err(format!("trop de sous-dossiers dans `{prefixe}`"));
    }
    for e in a.iter() {
        let e = e.map_err(dire)?;
        let nom = std::str::from_utf8(e.filename())
            .map_err(|_| format!("un nom de `{prefixe}` n'est pas en UTF-8"))?;
        let nom = format!("{prefixe}{nom}");
        if e.mode().is_tree() {
            let a = e.object().map_err(dire)?.into_tree();
            parcourir(&a, &format!("{nom}/"), niveau + 1, out)?;
        } else if nom.ends_with(".toml") {
            if !e.mode().is_blob() {
                return Err(format!("`{nom}` est un lien : écrivez le fichier lui-même"));
            }
            out.push(nom);
        }
        if out.len() > FICHIERS {
            return Err(format!("plus de {FICHIERS} fichiers dans ce dossier"));
        }
    }
    Ok(())
}

/// Un fichier texte du dépôt. Un lien n'est pas suivi.
fn texte(racine: &Tree<'_>, ou: &Path, max: usize) -> Resultat<String> {
    let nom = ou.display();
    let e = racine.lookup_entry_by_path(ou).map_err(dire)?;
    let e = e.ok_or_else(|| format!("{nom} n'est pas dans le dépôt"))?;
    match e.mode().kind() {
        EntryKind::Blob | EntryKind::BlobExecutable => {}
        _ => return Err(format!("{nom} n'est pas un fichier")),
    }
    let mut o = e.object().map_err(dire)?;
    if o.data.len() > max {
        return Err(format!("{nom} : plus de {} Kio", max >> 10));
    }
    String::from_utf8(std::mem::take(&mut o.data))
        .map_err(|_| format!("{nom} n'est pas du texte UTF-8"))
}
