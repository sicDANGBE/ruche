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
/// pour une valeur) et nouveauté qu'il emploie.
const NOUVEAUTES: &[(&str, Nouveaute)] = &[
    ("Service.node", neuf("node", 2)),
    ("Service.ailleurs", neuf("ailleurs", 2)),
    ("Personne.node", neuf("node", 2)),
    ("Config", neuf("config", 2)),
    ("Service.configs", neuf("configs", 2)),
    ("Service.env_from", neuf("env_de", 2)),
    // Sans `uid`, une personne a toujours des `cles`.
    ("Personne.cles", neuf("cles", 2)),
    ("Service.copies", neuf("copies", 2)),
    ("Service.containers", neuf("containers", 2)),
    ("Service.start", neuf("demarrage", 2)),
    (
        "Service.probe_timing.restart_after",
        neuf("relance_apres", 2),
    ),
    ("Personne.robot", neuf("robot", 2)),
];

const fn neuf(champ: &'static str, niveau: u32) -> Nouveaute {
    Nouveaute { champ, niveau }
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
    let employees = table.iter().filter(|(c, _)| chemins.contains(*c));
    employees.map(|(_, n)| *n).max_by_key(|n| n.niveau)
}

/// Vrai si ce chemin est une nouveauté, ou en fait partie.
pub fn connue(chemin: &str) -> bool {
    NOUVEAUTES.iter().any(|(c, _)| {
        chemin
            .strip_prefix(c)
            .is_some_and(|r| r.is_empty() || r.starts_with(['.', '=']))
    })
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
}
