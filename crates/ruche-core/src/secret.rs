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

/// Mots entiers qui annoncent un secret, où qu'ils soient dans le nom
/// (`DB_PASS`, `smtp-pass2`), mais pas au milieu d'un autre (`COMPASS`).
const WORDS: [&str; 6] = ["PASS", "PWD", "PW", "CRED", "CREDS", "SALT"];

/// Mots qui n'annoncent un secret qu'en fin de nom : `APP_KEY`, pas
/// `KEY_PREFIX`.
const LAST_WORDS: [&str; 4] = ["KEY", "KEYS", "AUTH", "DSN"];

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
    declared_secret(name, value) || random_looking(value)
}

/// Vrai si le nom ou la forme de `value` l'annonce comme un secret. Une
/// longue suite de lettres et de chiffres ne suffit pas : c'est aussi
/// l'aspect d'une empreinte.
pub fn declared_secret(name: &str, value: &str) -> bool {
    let name = name.to_ascii_uppercase();
    // `X_FILE = "/run/secrets/x"` : un chemin, pas une valeur.
    if name.ends_with("_FILE") && value.starts_with('/') {
        return false;
    }
    NAMES.iter().any(|w| name.contains(w))
        || (secret_words(&name) && !matches!(value, "" | "true" | "false"))
        || value.contains("PRIVATE KEY-----")
        || PREFIXES
            .iter()
            .any(|p| value.starts_with(p) && value.len() >= p.len() + 12)
        || url_with_password(value)
        || key_value_with_secret(value)
}

fn secret_words(name: &str) -> bool {
    // Le dossier courant du shell.
    if name == "PWD" || name.ends_with("PUBLIC_KEY") {
        return false;
    }
    let words = name
        .split(|c: char| !c.is_ascii_alphanumeric())
        .map(|w| w.trim_end_matches(|c: char| c.is_ascii_digit()));
    let last = words.clone().next_back().unwrap_or_default();
    LAST_WORDS.contains(&last) || words.into_iter().any(|w| WORDS.contains(&w))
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
            ("DB_PASS", "x"),
            ("smtp-pass2", "x"),
            ("MYSQL_PWD", "x"),
            ("APP_KEY", "base64:x"),
            ("N8N_ENCRYPTION_KEY", "x"),
            ("COOKIE_KEYS", "a,b"),
            ("BASIC_AUTH", "u:x"),
            ("DB_CREDS", "u:x"),
            ("HASH_SALT", "x"),
            ("SENTRY_DSN", "https://x@h/1"),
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
            ("PWD", "/app"),
            ("COMPASS", "nord"),
            ("KEYBOARD", "fr"),
            ("KEY_PREFIX", "web"),
            ("JWT_PUBLIC_KEY", "x"),
            ("AUTH_MODE", "scram"),
            ("DB_AUTH", "false"),
        ] {
            assert!(!looks_secret(k, v), "{k}={v}");
        }
    }
}
