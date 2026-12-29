//! À partir de quel niveau de l'état chaque champ d'un objet peut s'écrire.
//!
//! Un Ruche plus ancien refuse un objet où il trouve un champ inconnu : il ne
//! faut donc pas le lui envoyer. Un champ neuf porte
//! `#[serde(default, skip_serializing_if = "…")]`, pour ne s'écrire que s'il
//! est utilisé, et sa ligne dans [`NOUVEAUTES`].

use std::collections::BTreeSet;

use serde_json::Value;

use crate::Object;

/// Un champ ou une valeur arrivés après le premier niveau.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Nouveaute {
    /// Son nom, comme dans le fichier TOML.
    pub champ: &'static str,
    /// Premier niveau qui l'admet.
    pub niveau: u32,
}

/// Chemin dans l'objet (`Service.probe.Http.port`, `Service.trace=Autorise`
/// pour une valeur, `Service.volumes.*.ephemere` sous un nom libre, `Disque`
/// pour l'objet entier) et nouveauté qu'il emploie.
const NOUVEAUTES: &[(&str, Nouveaute)] = &[
    ("Service.node", nouveau("node", 2)),
    ("Service.ailleurs", nouveau("ailleurs", 2)),
    ("Personne.node", nouveau("node", 2)),
    ("Config", nouveau("config", 2)),
    ("Tache", nouveau("tache", 2)),
    ("Service.configs", nouveau("configs", 2)),
    ("Service.env_from", nouveau("env_de", 2)),
    // Sans `uid`, une personne a toujours des `cles`.
    ("Personne.cles", nouveau("cles", 2)),
    ("Personne.robot", nouveau("robot", 2)),
    ("Disque", nouveau("disque", 2)),
    ("Service.genre", nouveau("type", 2)),
    ("Service.sauvegarde", nouveau("sauvegarde", 2)),
    ("Service.sauvegarde.quand", nouveau("heure", 3)),
    (
        "Service.sauvegarde.demarrer_apres",
        nouveau("demarrer_apres", 3),
    ),
    ("Disque.quand", nouveau("heure", 3)),
    ("Disque.debit_max", nouveau("debit_max", 3)),
    ("Disque.part_max", nouveau("part_max", 3)),
    ("Disque.lieu.S3", nouveau("type = \"s3\"", 3)),
    ("Disque.lieu.Nfs", nouveau("type = \"nfs\"", 3)),
    ("Service.volumes.*.ephemere", nouveau("ephemere", 2)),
    ("Service.start", nouveau("demarrage", 2)),
    ("Service.copies", nouveau("copies", 2)),
    ("Service.containers", nouveau("containers", 2)),
    (
        "Service.probe_timing.restart_after",
        nouveau("relance_apres", 2),
    ),
    ("Depot", nouveau("depot", 2)),
    ("Namespace.quota", nouveau("quota", 3)),
];

const fn nouveau(champ: &'static str, niveau: u32) -> Nouveaute {
    Nouveaute { champ, niveau }
}

/// Ce qui suit `motif` dans ce chemin ; `*` y vaut un nom.
fn apres<'a>(motif: &str, chemin: &'a str) -> Option<&'a str> {
    let mut morceaux = motif.split('*');
    let mut reste = chemin.strip_prefix(morceaux.next()?)?;
    for m in morceaux {
        let nom = reste.find('.').unwrap_or(reste.len());
        reste = reste[nom..].strip_prefix(m)?;
    }
    Some(reste)
}

/// La nouveauté la plus récente employée par cet objet.
pub fn requis(o: &Object) -> Option<Nouveaute> {
    requis_selon(o, NOUVEAUTES)
}

fn requis_selon(o: &Object, table: &[(&str, Nouveaute)]) -> Option<Nouveaute> {
    if table.is_empty() {
        return None;
    }
    let chemins = chemins(o);
    let employe = |motif: &str| chemins.iter().any(|c| apres(motif, c) == Some(""));
    let employees = table.iter().filter(|(motif, _)| employe(motif));
    employees.map(|(_, n)| *n).max_by_key(|n| n.niveau)
}

/// Niveau de ce chemin, s'il est une nouveauté ou en fait partie.
pub fn niveau_de(chemin: &str) -> Option<u32> {
    let dedans =
        |motif| apres(motif, chemin).is_some_and(|r| r.is_empty() || r.starts_with(['.', '=']));
    let trouvees = NOUVEAUTES.iter().filter(|(motif, _)| dedans(motif));
    trouvees.map(|(_, n)| n.niveau).max()
}

/// Tous les chemins écrits par cet objet, et ses textes sous la forme
/// `chemin=texte`.
pub fn chemins(o: &Object) -> BTreeSet<String> {
    fn suivre(v: &Value, ici: &str, out: &mut BTreeSet<String>) {
        match v {
            Value::Object(m) => {
                for (k, v) in m {
                    let c = match ici {
                        "" => k.clone(),
                        _ => format!("{ici}.{k}"),
                    };
                    suivre(v, &c, out);
                    out.insert(c);
                }
            }
            Value::Array(a) => a.iter().for_each(|v| suivre(v, ici, out)),
            Value::String(t) => {
                out.insert(format!("{ici}={t}"));
            }
            _ => {}
        }
    }
    let mut out = BTreeSet::new();
    suivre(&serde_json::to_value(o).unwrap_or_default(), "", &mut out);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_new_field_or_value_is_seen_only_when_used() {
        let porte = |http: &str| {
            let toml = format!(
                "api = \"ruche/v1\"\nkind = \"porte\"\nname = \"a\"\nnamespace = \"a/x\"\n[ecoute]\ntype = \"https\"\nhote = \"un.test\"\n{http}\n[vers]\nservice = \"web\"\nport = 80\n"
            );
            let f = std::path::Path::new("t.toml");
            crate::load(f, &toml).unwrap().object
        };
        let clair = Nouveaute {
            champ: "http",
            niveau: 3,
        };
        let table = [("Porte.listen.Https.http=Clear", clair)];
        assert_eq!(requis_selon(&porte(""), &table), None);
        assert_eq!(
            requis_selon(&porte("http = \"clair\""), &table),
            Some(clair)
        );
        let table = [("Porte.target.port", clair)];
        assert_eq!(requis_selon(&porte(""), &table), Some(clair));
        assert_eq!(requis(&porte("http = \"clair\"")), None);
    }

    #[test]
    fn a_star_stands_for_one_name() {
        let motif = "Service.volumes.*.ephemere";
        assert_eq!(apres(motif, "Service.volumes.data.ephemere"), Some(""));
        for autre in [
            "Service.volumes.data",
            "Service.volumes.data.path",
            "Service.volumes.data.x.ephemere",
            "Service.env.ephemere",
        ] {
            assert_eq!(apres(motif, autre), None, "{autre}");
        }
        assert_eq!(niveau_de("Disque.lieu.Vm.machine=pc"), Some(2));
        assert_eq!(niveau_de("Disque.quand.Heure.fuseau=UTC"), Some(3));
        assert_eq!(niveau_de("Disques"), None);
        assert_eq!(niveau_de("Service.volumes.data"), None);
    }
}
