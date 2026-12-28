//! Ce qu'un namespace `durci` accepte, règle par règle.

use std::collections::BTreeSet;

use ruche_api::Admitted;
use ruche_config::{Diagnostic, ServiceSpec};
use ruche_core::Name;
use ruche_image::{
    Detail, ImageConfig, ImageError, LABEL_VOLUMES, Rule, Status, Verdict, declared,
};

/// Détails cités dans un refus ; `ruche image check` les donne tous.
const SHOWN: usize = 5;

/// Décide d'après les avis du profil et les exceptions du service. `added` :
/// `s` est ce conteneur ajouté, vu comme un service.
pub fn judge(
    s: &ServiceSpec,
    added: Option<&Name>,
    config: &ImageConfig,
    verdicts: &[Verdict],
) -> Result<Admitted, Vec<Diagnostic>> {
    let mut refused = Vec::new();
    let mut used = BTreeSet::new();
    for v in verdicts.iter().filter(|v| v.status == Status::Manque) {
        let excused = |d: &&Detail| s.image_exceptions.contains(&exception(v, d));
        let (excused, left): (Vec<_>, Vec<_>) = v.details.iter().partition(excused);
        used.extend(excused.into_iter().map(|d| exception(v, d)));
        if left.is_empty() {
            continue;
        }
        let mut d = refusal(v, &left);
        d.help = Some(help(s, added, v, &left[0].sujet));
        refused.push(d);
    }
    if !refused.is_empty() {
        return Err(refused);
    }
    let mut warnings: Vec<Diagnostic> = s
        .image_exceptions
        .iter()
        .filter(|e| !used.contains(*e))
        .map(|e| {
            let mut d = Diagnostic::warning("W0822", format!("exception `{e}` sans effet"));
            d.help = Some("cette image n'en a pas besoin : retirez-la du fichier".into());
            d
        })
        .collect();
    warnings.extend(missing_volumes(s, added, config));
    Ok(Admitted {
        exceptions: used.into_iter().collect(),
        warnings,
    })
}

/// Exception qui désigne exactement ce détail.
fn exception(v: &Verdict, d: &Detail) -> String {
    format!("{}:{}", v.rule, d.sujet)
}

fn refusal(v: &Verdict, left: &[&Detail]) -> Diagnostic {
    let mut list: Vec<String> = left
        .iter()
        .take(SHOWN)
        .map(|d| match &d.note {
            Some(n) => format!("{} ({n})", d.sujet),
            None => d.sujet.clone(),
        })
        .collect();
    if left.len() > SHOWN {
        list.push(format!("et {} autres", left.len() - SHOWN));
    }
    let text = format!(
        "image refusée, {} : {} ; {}",
        v.rule,
        v.rule.title(),
        list.join(", ")
    );
    Diagnostic::error(v.rule.code(), text)
}

/// Retire des avis ce que ces exceptions excusent.
pub fn excuse(verdicts: &mut [Verdict], exceptions: &[String]) {
    for v in verdicts.iter_mut().filter(|v| v.status == Status::Manque) {
        let left = v
            .details
            .iter()
            .filter(|d| !exceptions.contains(&exception(v, d)));
        if left.count() == 0 {
            v.status = Status::Ok;
        }
    }
}

/// Secrets de l'image, qu'aucun durcissement n'efface.
pub fn secrets(verdicts: &[Verdict], exceptions: &[String]) -> Option<Diagnostic> {
    let v = verdicts.iter().find(|v| v.rule == Rule::P10)?;
    let left: Vec<&Detail> = v
        .details
        .iter()
        .filter(|d| !exceptions.contains(&exception(v, d)))
        .collect();
    let first = left.first()?;
    let mut d = refusal(v, &left);
    let fix = v.fix.as_deref().unwrap_or("voir `ruche image check`");
    d.help = Some(match pasteable(&first.sujet) {
        true => format!(
            "{fix} ; si c'est sans danger : `--exception '{}'`",
            exception(v, first)
        ),
        false => fix.to_owned(),
    });
    Some(d)
}

/// Un nom de fichier vient de l'image : il n'entre dans une commande à recopier
/// que s'il ne contient rien qu'un shell ou TOML interprète.
fn pasteable(subject: &str) -> bool {
    let plain = |c: char| c.is_alphanumeric() || "/._-@+:=,~".contains(c);
    subject.chars().all(plain)
}

fn help(s: &ServiceSpec, added: Option<&Name>, v: &Verdict, subject: &str) -> String {
    let (table, key) = match added {
        None => ("[image]".to_owned(), "`[image] ref`".to_owned()),
        Some(n) => {
            let t = format!("[containers.{n}]");
            let key = format!("`image`, sous `{t}`");
            (t, key)
        }
    };
    match v.rule {
        Rule::P1 | Rule::P2 | Rule::P3 | Rule::P9 => format!(
            "`ruche harden {} -t {} -n {}` corrige l'image ; mettez la référence obtenue dans {key}",
            s.image.reference,
            added.unwrap_or(&s.name),
            s.namespace
        ),
        _ => {
            let fix = v.fix.as_deref().unwrap_or("voir `ruche image check`");
            match pasteable(subject) {
                true => format!(
                    "{fix} ; si c'est sans danger : `exceptions = [\"{}:{subject}\"]` dans `{table}`",
                    v.rule
                ),
                false => fix.to_owned(),
            }
        }
    }
}

/// L'image garde des données dans un dossier que le service ne monte pas :
/// la racine étant en lecture seule, l'application échouera.
fn missing_volumes(s: &ServiceSpec, added: Option<&Name>, config: &ImageConfig) -> Vec<Diagnostic> {
    let mounted = |p: &str| {
        let volumes = s.volumes.values().map(|v| v.path.as_str());
        let all = volumes.chain(s.tmpfs.iter().map(String::as_str));
        all.into_iter()
            .any(|m| std::path::Path::new(p).starts_with(m))
    };
    declared(config, LABEL_VOLUMES)
        .into_iter()
        .filter(|p| !mounted(p))
        .map(|p| {
            let mut d = Diagnostic::warning(
                "W0823",
                format!("l'image garde ses données dans `{p}`, que le service ne monte pas"),
            );
            d.help = Some(match added {
                None => format!("ajoutez `[volumes.donnees]` avec `path = \"{p}\"`"),
                Some(n) => format!(
                    "ajoutez `tmpfs = [\"{p}\"]` sous `[containers.{n}]`, ou montez-y un volume du service"
                ),
            });
            d
        })
        .collect()
}

/// L'image n'a pas pu être lue : le service n'entre pas sans contrôle.
pub fn unreadable(e: &ImageError) -> Diagnostic {
    let mut d = Diagnostic::error(e.code(), format!("image non contrôlée, donc refusée : {e}"));
    d.help = Some(match e {
        ImageError::Registry { .. } => {
            "au niveau `durci`, Ruche lit l'image avant de l'accepter : réessayez quand le registre répond".into()
        }
        e => e
            .help()
            .unwrap_or("vérifiez la référence avec `ruche image check`")
            .into(),
    });
    d
}
