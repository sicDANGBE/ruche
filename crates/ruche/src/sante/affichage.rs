//! Ce que `ruche doctor` écrit : pour un humain, un script, ou à joindre à une
//! demande d'aide.

use std::fmt::Write;

use super::{Bilan, Constat, Gravite, Theme, nombre};

/// Largeur des lignes au plus, même sur un écran plus large.
const LARGEUR: usize = 100;

fn nom(t: Theme) -> &'static str {
    match t {
        Theme::Disque => "disque",
        Theme::Demon => "démon",
        Theme::Systeme => "système",
        Theme::Reseau => "réseau",
        Theme::Services => "services",
        Theme::Certificats => "certificats",
        Theme::Machines => "machines",
    }
}

/// Un message peut citer une application, un disque ou une autre machine : pas
/// de séquence de contrôle vers le terminal.
fn sur(s: &str) -> String {
    ruche_cli::printable(s)
}

#[derive(Debug, Clone, Copy)]
pub struct Ecran {
    pub couleur: bool,
    /// Colonnes ; `None` hors d'un terminal, où rien n'est coupé.
    pub largeur: Option<usize>,
}

impl Ecran {
    fn teinte(self, code: &str, s: &str) -> String {
        match self.couleur {
            true => format!("\x1b[{code}m{s}\x1b[0m"),
            false => s.to_owned(),
        }
    }

    /// Écrit `s` après `debut`, la suite alignée dessous. Une commande entre
    /// accents graves n'est jamais coupée : elle se copie.
    fn ligne(self, out: &mut String, debut: &str, s: &str) {
        let s = sur(s);
        let retrait = debut.chars().count();
        let max = self.largeur.map_or(usize::MAX, |l| l.min(LARGEUR));
        let mut mots: Vec<String> = Vec::new();
        let mut dedans = false;
        for m in s.split(' ') {
            match mots.last_mut().filter(|_| dedans) {
                Some(d) => {
                    d.push(' ');
                    d.push_str(m);
                }
                None => mots.push(m.to_owned()),
            }
            dedans ^= m.matches('`').count() % 2 == 1;
        }
        out.push_str(debut);
        let mut col = retrait;
        for (i, m) in mots.iter().enumerate() {
            let n = m.chars().count();
            if i > 0 && col + 1 + n > max {
                out.push('\n');
                out.push_str(&" ".repeat(retrait));
                col = retrait;
            } else if i > 0 {
                out.push(' ');
                col += 1;
            }
            col += n;
            match (m.find('`'), m.rfind('`')) {
                (Some(a), Some(z)) if a < z => {
                    out.push_str(&m[..a]);
                    out.push_str(&self.teinte("36", &m[a..=z]));
                    out.push_str(&m[z + 1..]);
                }
                _ => out.push_str(m),
            }
        }
        out.push('\n');
    }

    /// Nom d'une autre machine, avant son bilan.
    pub fn titre(self, nom: &str) -> String {
        self.teinte("1", &format!("── {}", sur(nom)))
    }

    fn constat(self, out: &mut String, c: &Constat) {
        let (signe, teinte) = match c.gravite {
            Gravite::Probleme => ("✗", "1;31"),
            Gravite::Avertissement => ("⚠", "1;33"),
        };
        let titre = format!(
            "{signe} {} : {}",
            nom(c.theme).to_uppercase(),
            sur(&c.titre)
        );
        let _ = writeln!(out, "{}  {}", self.teinte(teinte, &titre), c.code);
        for d in &c.details {
            self.ligne(out, "    ", d);
        }
        if !c.suites.is_empty() {
            self.ligne(
                out,
                "    Conséquences : ",
                &format!("{}.", c.suites.join(", ")),
            );
        }
        match c.remede.as_slice() {
            [] => {}
            [un] => self.ligne(out, "    À faire : ", un),
            tous => {
                out.push_str("    À faire, dans cet ordre :\n");
                for (i, r) in tous.iter().enumerate() {
                    self.ligne(out, &format!("      {}. ", i + 1), r);
                }
            }
        }
        out.push('\n');
    }

    /// Le bilan entier. `detail` : chaque contrôle réussi sur sa ligne.
    pub fn rendre(self, b: &Bilan, detail: bool) -> String {
        let mut out = String::new();
        for c in &b.constats {
            self.constat(&mut out, c);
        }
        let mut themes: Vec<Theme> = b.bien.iter().map(|(t, _)| *t).collect();
        themes.sort();
        themes.dedup();
        for t in themes {
            // Un thème qui a un problème n'est pas « bon » en résumé.
            if !detail && b.constats.iter().any(|c| c.theme == t) {
                continue;
            }
            let vus = b
                .bien
                .iter()
                .filter(|(u, _)| *u == t)
                .map(|(_, s)| s.as_str());
            let vus: Vec<&str> = vus.collect();
            let vus = match detail {
                true => vus,
                false => vec![vus[0]],
            };
            for v in vus {
                self.ligne(&mut out, &format!("✓ {:<12} ", nom(t)), v);
            }
        }
        for (t, s) in &b.non_vus {
            self.ligne(&mut out, &format!("? {:<12} ", nom(*t)), s);
        }
        let n = |g| b.constats.iter().filter(|c| c.gravite == g).count();
        let (p, a, v) = (
            n(Gravite::Probleme),
            n(Gravite::Avertissement),
            b.non_vus.len(),
        );
        let mut fin = Vec::new();
        if p > 0 {
            fin.push(nombre(p, "problème", "problèmes"));
        }
        if a > 0 {
            fin.push(nombre(a, "avertissement", "avertissements"));
        }
        if p + a == 0 {
            fin.push(match v {
                0 => "Aucun problème".into(),
                _ => "Aucun problème dans ce qui a été examiné".into(),
            });
        }
        if v > 0 {
            fin.push(nombre(v, "point non examiné", "points non examinés"));
        }
        let _ = writeln!(out, "\n{}.", fin.join(", "));
        out
    }
}

/// Retire les noms de domaine et les adresses IP. Dans le doute, retire.
pub fn masquer(texte: &str) -> String {
    let mot = |c: char| c.is_alphanumeric() || ".-_:".contains(c);
    let mut noms: Vec<String> = Vec::new();
    let mut out = String::new();
    let mut reste = texte;
    while !reste.is_empty() {
        let fin = reste.find(|c| !mot(c)).unwrap_or(reste.len());
        let (m, suite) = reste.split_at(fin);
        let nu = m.trim_end_matches(['.', ':']);
        // `hote.example:443`
        let (hote, port) = match nu.rsplit_once(':') {
            Some((h, p)) if !h.contains(':') && p.bytes().all(|b| b.is_ascii_digit()) => (h, p),
            _ => (nu, ""),
        };
        if hote.parse::<std::net::IpAddr>().is_ok() && !hote.starts_with("10.88.") {
            out.push_str("<adresse>");
        } else if domaine(hote) {
            let bas = hote.to_lowercase();
            let i = noms.iter().position(|n| *n == bas).unwrap_or_else(|| {
                noms.push(bas);
                noms.len() - 1
            });
            let _ = write!(out, "<nom {}>", i + 1);
        } else {
            out.push_str(&m[..hote.len()]);
        }
        if !port.is_empty() {
            let _ = write!(out, ":{port}");
        }
        out.push_str(&m[nu.len()..]);
        let mut c = suite.chars();
        out.extend(c.next());
        reste = c.as_str();
    }
    out
}

fn domaine(s: &str) -> bool {
    const FICHIERS: [&str; 9] = [
        "md", "img", "toml", "service", "mount", "log", "sock", "yml", "conf",
    ];
    let Some((avant, fin)) = s.rsplit_once('.') else {
        return false;
    };
    !avant.is_empty()
        && fin.len() >= 2
        && fin.chars().any(char::is_alphabetic)
        && !FICHIERS.contains(&fin)
        // De Ruche, pas de la personne.
        && !["docs.docker.com", "github.com"].contains(&s)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn exemple() -> Bilan {
        let mut c = Constat::new(
            "R1601",
            Theme::Disque,
            "le disque USB sdb renvoie des erreurs",
        )
        .detail("14 erreurs.")
        .remede("arrêtez : `sudo ruche uninstall`")
        .remede("copiez");
        c.suites = vec![
            "perso/db ne démarre pas".into(),
            "perso/web ne démarre pas".into(),
        ];
        Bilan {
            constats: vec![c],
            bien: vec![
                (Theme::Disque, "place".into()),
                (Theme::Systeme, "mémoire".into()),
            ],
            non_vus: vec![(Theme::Disque, "SMART de sdb".into())],
            ..Default::default()
        }
    }

    const NU: Ecran = Ecran {
        couleur: false,
        largeur: None,
    };

    #[test]
    fn layout() {
        let attendu = "\
✗ DISQUE : le disque USB sdb renvoie des erreurs  R1601
    14 erreurs.
    Conséquences : perso/db ne démarre pas, perso/web ne démarre pas.
    À faire, dans cet ordre :
      1. arrêtez : `sudo ruche uninstall`
      2. copiez

✓ système      mémoire
? disque       SMART de sdb

1 problème, 1 point non examiné.
";
        assert_eq!(NU.rendre(&exemple(), false), attendu);
        assert!(NU.rendre(&exemple(), true).contains("✓ disque       place"));
        let vide = NU.rendre(&Bilan::default(), false);
        assert_eq!(vide, "\nAucun problème.\n");
        // Rien vu n'est pas « tout va bien ».
        let mut b = exemple();
        b.constats.clear();
        assert!(NU.rendre(&b, false).contains("dans ce qui a été examiné"));
    }

    #[test]
    fn narrow_screen_keeps_commands_whole() {
        let e = Ecran {
            couleur: false,
            largeur: Some(30),
        };
        let mut out = String::new();
        e.ligne(
            &mut out,
            "    ",
            "un deux trois quatre cinq : `sudo iptables -I DOCKER-USER -j ACCEPT` puis fin",
        );
        assert!(
            out.contains("`sudo iptables -I DOCKER-USER -j ACCEPT`"),
            "{out}"
        );
        assert_eq!(out.lines().next(), Some("    un deux trois quatre cinq"));
        assert!(out.lines().all(|l| l.starts_with("    ")), "{out}");
    }

    #[test]
    fn control_characters_are_removed() {
        let mut b = exemple();
        b.constats[0].titre = "a\x1b[2Jb".into();
        b.constats[0].details = vec!["c\x07\r\nd".into()];
        b.non_vus[0].1 = "e\x1b]0;x".into();
        let t = NU.rendre(&b, true);
        assert!(!t.contains(|c: char| c.is_control() && c != '\n'), "{t:?}");
        assert!(!t.contains("\nd"), "{t:?}");
    }

    #[test]
    fn report_has_no_domain_nor_address() {
        let t = masquer(
            "✗ blog.example.org : refusé (192.0.2.7:443, 2001:db8::1), voir www.Example.org puis \
             blog.example.org. Lisez docs/guide-sante.md, /srv/ruche.img, 10.88.0.0/16, 0.3.0 : \
             registre registry.example.net:5000/x.",
        );
        for cache in ["example", "Example", "192.0", "2001"] {
            assert!(!t.contains(cache), "{t}");
        }
        assert_eq!(t.matches("<nom 1>").count(), 2, "{t}");
        for garde in [
            "guide-sante.md",
            "ruche.img",
            "10.88.0.0/16",
            "0.3.0",
            ":443",
            ":5000/x.",
        ] {
            assert!(t.contains(garde), "{garde} : {t}");
        }
    }
}
