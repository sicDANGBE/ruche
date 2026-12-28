//! État exporté pour une sauvegarde : du JSON sur une ligne, numéroté.
//!
//! Il se relit des années plus tard, peut-être par une autre version, et un
//! serveur neuf repart de lui : tout écart est refusé.

use std::collections::BTreeMap;

use ruche_config::Object;
use ruche_core::{Name, NamespacePath};
use serde::{Deserialize, Serialize};

use crate::niveau::{self, NIVEAU, PLANCHER};
use crate::noeud::{StateError, StateNode, cle_audit};
use crate::store::{Snapshot, Versioned, VolumeKey};

/// Format écrit, et le plus récent lu. Tout changement de `Contenu` en crée un.
const FORMAT: u32 = 1;

/// Lue d'abord, seule : le reste d'un format futur a le droit d'être autre.
#[derive(Deserialize)]
struct Entete {
    format: u32,
    #[serde(default)]
    niveau: u32,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Contenu {
    format: u32,
    /// Ce que l'état peut contenir (`niveau.rs`).
    niveau: u32,
    revision: u64,
    /// Celle de l'état relu : elle ne dépend pas de la version de Ruche.
    empreinte: String,
    objets: Vec<Objet>,
    jetons: Vec<Jeton>,
    audit: Option<Tete>,
    donnees: Vec<Donnee>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Objet {
    revision: u64,
    objet: Object,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Jeton {
    namespace: NamespacePath,
    service: Name,
    volume: Name,
    epoque: u64,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Tete {
    numero: u64,
    hachage: String,
}

/// Donnée opaque, en hexadécimal.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Donnee {
    cle: String,
    valeur: String,
}

fn hexa(b: &[u8]) -> String {
    let chiffre = |n: u8| char::from(b"0123456789abcdef"[usize::from(n)]);
    b.iter()
        .flat_map(|o| [chiffre(o >> 4), chiffre(o & 15)])
        .collect()
}

fn octets(h: &str) -> Option<Vec<u8>> {
    let chiffre = |c: u8| match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        _ => None,
    };
    if !h.len().is_multiple_of(2) {
        return None;
    }
    let paires = h.as_bytes().chunks_exact(2);
    paires
        .map(|p| Some(chiffre(p[0])? << 4 | chiffre(p[1])?))
        .collect()
}

fn incoherent(quoi: impl Into<String>) -> StateError {
    StateError::Export(quoi.into())
}

/// Range `v` sous `k`, une seule fois.
fn ranger<K: Ord, V>(m: &mut BTreeMap<K, V>, k: K, v: V, quoi: &str) -> Result<(), StateError> {
    match m.insert(k, v) {
        None => Ok(()),
        Some(_) => Err(incoherent(format!("{quoi} en double"))),
    }
}

impl StateNode {
    /// L'état de ce nœud, à relire avec [`Snapshot::importer`].
    pub fn exporter(&self) -> Vec<u8> {
        let etat = self.read().snapshot();
        etat.exporter()
    }
}

impl Snapshot {
    /// Contenu complet, sur une ligne.
    pub fn exporter(&self) -> Vec<u8> {
        let objets = self.objects.values().map(|v| Objet {
            revision: v.revision,
            objet: v.value.clone(),
        });
        let jetons = self.fences.iter().map(|(v, n)| Jeton {
            namespace: v.namespace.clone(),
            service: v.service.clone(),
            volume: v.volume.clone(),
            epoque: *n,
        });
        let donnees = self.blobs.iter().map(|(k, v)| Donnee {
            cle: k.clone(),
            valeur: hexa(v),
        });
        let contenu = Contenu {
            format: FORMAT,
            niveau: self.niveau(),
            revision: self.revision,
            empreinte: hexa(&self.empreinte()),
            objets: objets.collect(),
            jetons: jetons.collect(),
            audit: self.audit_head.map(|(numero, h)| Tete {
                numero,
                hachage: hexa(&h),
            }),
            donnees: donnees.collect(),
        };
        serde_json::to_vec(&contenu).expect("sérialisation sans échec")
    }

    /// Relit un état exporté, entier et cohérent, ou le refuse.
    pub fn importer(octets_lus: &[u8]) -> Result<Snapshot, StateError> {
        let illisible = |e: serde_json::Error| incoherent(e.to_string());
        let e: Entete = serde_json::from_slice(octets_lus).map_err(illisible)?;
        if e.format > FORMAT {
            return Err(StateError::FormatRecent(e.format));
        }
        if e.format != FORMAT {
            return Err(incoherent(format!("format {} inconnu", e.format)));
        }
        if !(PLANCHER..=NIVEAU).contains(&e.niveau) {
            return Err(StateError::TropRecent(e.niveau));
        }
        let c: Contenu = serde_json::from_slice(octets_lus).map_err(illisible)?;
        let mut etat = Snapshot {
            revision: c.revision,
            ..Snapshot::default()
        };
        for o in c.objets {
            let cle = o.objet.key();
            if o.revision == 0 || o.revision > c.revision {
                return Err(incoherent(format!("{cle} : révision impossible")));
            }
            let quoi = cle.to_string();
            let v = Versioned {
                revision: o.revision,
                value: o.objet,
            };
            ranger(&mut etat.objects, cle, v, &quoi)?;
        }
        for j in c.jetons {
            let quoi = format!("jeton de {}/{}/{}", j.namespace, j.service, j.volume);
            let v = VolumeKey {
                namespace: j.namespace,
                service: j.service,
                volume: j.volume,
            };
            ranger(&mut etat.fences, v, j.epoque, &quoi)?;
        }
        if let Some(t) = c.audit {
            let h = octets(&t.hachage).and_then(|h| h.try_into().ok());
            let h = h.ok_or_else(|| incoherent("tête de l'audit illisible"))?;
            etat.audit_head = Some((t.numero, h));
        }
        for d in c.donnees {
            let quoi = format!("`{}`", d.cle);
            let v = octets(&d.valeur).ok_or_else(|| incoherent(format!("{quoi} illisible")))?;
            ranger(&mut etat.blobs, d.cle, v, &quoi)?;
        }
        if etat.niveau() != c.niveau {
            return Err(incoherent("deux niveaux différents"));
        }
        if hexa(&etat.empreinte()) != c.empreinte {
            return Err(incoherent("son empreinte n'est pas celle de son contenu"));
        }
        Ok(etat)
    }

    fn niveau(&self) -> u32 {
        niveau::lire(self.blob(niveau::BLOB))
    }

    /// Tous les objets.
    pub fn objets(&self) -> impl Iterator<Item = &Object> {
        self.objects.values().map(|v| &v.value)
    }

    /// Donnée opaque.
    pub fn blob(&self, cle: &str) -> Option<&[u8]> {
        self.blobs.get(cle).map(Vec::as_slice)
    }

    /// Clés des données opaques commençant par `prefixe`.
    pub fn cles(&self, prefixe: &str) -> Vec<String> {
        let suite = self.blobs.range(prefixe.to_owned()..);
        let cles = suite.map(|(k, _)| k);
        cles.take_while(|k| k.starts_with(prefixe))
            .cloned()
            .collect()
    }

    /// Remplace une donnée opaque, ou la retire.
    pub fn poser(&mut self, cle: &str, valeur: Option<Vec<u8>>) {
        match valeur {
            Some(v) => self.blobs.insert(cle.to_owned(), v),
            None => self.blobs.remove(cle),
        };
    }

    /// Nomme `machine` dans chaque programme qui y tient et ne la nomme pas.
    pub fn nommer_machine(&mut self, machine: &Name) {
        for v in self.objects.values_mut() {
            if let Some(s) = v.value.programme_mut()
                && s.attache()
            {
                s.node.get_or_insert_with(|| machine.clone());
            }
        }
    }

    /// Oublie où en était le journal d'audit de la machine `id` : un serveur neuf
    /// n'a pas ce journal, et le croirait tronqué.
    pub fn oublier_audit(&mut self, id: u64) {
        self.audit_head = None;
        self.blobs.remove(&cle_audit(id));
    }
}
