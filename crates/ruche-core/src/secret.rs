//! Reconnaître une valeur qui ressemble à un secret.

/// Mots qui, dans le nom d'une variable, annoncent un secret.
const NAMES: [&str; 9] = [
    "PASSWORD",
    "PASSWD",
    "PASSPHRASE",
    "SECRET",
    "TOKEN",
    "API_KEY",
    "APIKEY",
    "PRIVATE_KEY",
    "CREDENTIAL",
];

/// Débuts de jetons connus (GitHub, GitLab, AWS, Slack, Stripe, OpenAI, JWT).
const PREFIXES: [&str; 11] = [
    "ghp_",
    "gho_",
    "ghs_",
    "github_pat_",
    "glpat-",
    "AKIA",
    "xoxb-",
    "xoxp-",
    "sk_live_",
    "sk-",
    "eyJ",
];

/// Vrai si `value`, rangée sous `name`, ressemble à un secret écrit en clair.
/// Se trompe plutôt dans le sens de la prudence.
pub fn looks_secret(name: &str, value: &str) -> bool {
    let name = name.to_ascii_uppercase();
    // `X_FILE = "/run/secrets/x"` : un chemin, pas une valeur.
    if name.ends_with("_FILE") && value.starts_with('/') {
        return false;
    }
    NAMES.iter().any(|w| name.contains(w))
        || value.contains("PRIVATE KEY-----")
        || PREFIXES
            .iter()
            .any(|p| value.starts_with(p) && value.len() >= p.len() + 12)
        || url_with_password(value)
        || key_value_with_secret(value)
        || random_looking(value)
}

/// `schema://utilisateur:motdepasse@hôte`
fn url_with_password(v: &str) -> bool {
    let Some((_, rest)) = v.split_once("://") else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or(rest);
    // Un mot de passe mal encodé peut contenir `/` : on regarde aussi le reste.
    [authority, rest].iter().any(|a| {
        a.rsplit_once('@')
            .and_then(|(user, _)| user.split_once(':'))
            .is_some_and(|(_, p)| !p.is_empty())
    })
}

/// `Server=x;Password=y`, `?token=y`, `host=x password=y`
fn key_value_with_secret(v: &str) -> bool {
    v.split([';', '&', '?', ' ', ',', '\n']).any(|part| {
        part.split_once(['=', ':']).is_some_and(|(k, val)| {
            let k = k.trim_matches(|c: char| !c.is_ascii_alphanumeric());
            let k = k.to_ascii_uppercase();
            !val.is_empty() && (k == "PWD" || NAMES.iter().any(|w| k.contains(w)))
        })
    })
}

/// 32 caractères ou plus, sans espace ni ponctuation, lettres et chiffres mêlés.
fn random_looking(v: &str) -> bool {
    v.len() >= 32
        && !v.starts_with('/')
        && v.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"+/=_-".contains(&b))
        && v.bytes().any(|b| b.is_ascii_digit())
        && v.bytes().any(|b| b.is_ascii_alphabetic())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secrets_are_recognised_by_name_or_value() {
        for (k, v) in [
            ("DB_PASSWORD", "x"),
            ("stripe_api_key", "x"),
            ("DATABASE_URL", "postgres://u:p@h/db"),
            ("DATABASE_URL", "postgres://u:a/b@h/db"),
            ("DSN", "Server=x;User=y;Password=z"),
            ("DSN", "host=x user=y password=z"),
            ("HOOK", "https://x.org/h?token=abc"),
            ("X", "ghp_0123456789abcdef"),
            ("X", "-----BEGIN RSA PRIVATE KEY-----\nMII"),
            ("X", "0123456789abcdef0123456789abcdef"),
        ] {
            assert!(looks_secret(k, v), "{k}={v}");
        }
        for (k, v) in [
            ("NODE_ENV", "production"),
            ("PORT", "8080"),
            ("URL", "https://x.org:8443/a?b=c"),
            ("URL", "postgres://u@h/db"),
            ("DB_PASSWORD_FILE", "/run/secrets/db"),
            ("PATH", "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin"),
            ("HOTE", "base-de-donnees-du-projet-principal"),
        ] {
            assert!(!looks_secret(k, v), "{k}={v}");
        }
    }
}
