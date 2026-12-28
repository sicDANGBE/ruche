//! Réglages de Ruche : les options de `ruche server`, dans l'unité systemd.

use std::path::Path;

use ruche_cli::{EcouteAdmin, InstallArgs};

use crate::coffre::machine::Reglages;

use crate::entree::VARIABLE;

/// Unité livrée avec le binaire.
pub const SERVICE: &str = include_str!("../../../../packaging/ruche.service");
/// Unité de l'entrée, elle aussi livrée avec le binaire.
pub const ENTREE: &str = include_str!("../../../../packaging/ruche-entree.service");
/// Où `ruche` attend l'entrée.
const SOCKET: &str = "/run/ruche/entree.sock";
pub const UNITS: &str = "/etc/systemd/system";
/// Où `ruche install` écrit les réglages.
pub const SETTINGS: &str = "ruche.service.d/reglages.conf";
/// Où le playbook Ansible les écrit ; repris puis retiré.
pub const ANSIBLE: &str = "ruche.service.d/ansible.conf";
pub const MOUNT: &str = "var-lib-ruche.mount";
pub const BIN: &str = "/usr/local/bin/ruche";

/// Options de `ruche server`, dans l'ordre.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Settings(Vec<(String, String)>);

impl Default for Settings {
    fn default() -> Self {
        let own = |(k, v): (&str, &str)| (k.to_owned(), v.to_owned());
        Settings(
            [
                ("--data", super::DATA),
                ("--https", "0.0.0.0:443"),
                ("--http", "0.0.0.0:80"),
            ]
            .map(own)
            .to_vec(),
        )
    }
}

/// Dernier `ExecStart` non vide d'une unité.
fn exec(unit: &str) -> Option<String> {
    let unit = unit.replace("\\\n", " ");
    let mut lines = unit.lines().filter_map(|l| {
        let (k, v) = l.split_once('=')?;
        (k.trim() == "ExecStart" && !v.trim().is_empty()).then(|| v.trim().to_owned())
    });
    lines.next_back()
}

/// Vrai si passer d'une unité à l'autre baisse `FileDescriptorStoreMax`. Il faut
/// alors arrêter Ruche avant `daemon-reload` : avec une réserve trop pleine pour
/// la nouvelle limite, systemd plante, et la machine ne se pilote plus (vu en
/// 255 en revenant à la 0.3.0).
pub fn reserve_baisse(avant: &str, apres: &str) -> bool {
    let max = |unit: &str| {
        let v = unit.lines().rev().find_map(|l| {
            let (k, v) = l.split_once('=')?;
            (k.trim() == "FileDescriptorStoreMax").then(|| v.trim().parse().ok())?
        });
        v.unwrap_or(0u32)
    };
    max(apres) < max(avant)
}

impl Settings {
    /// Réglages en service, d'après l'unité et ses compléments ; `None` si
    /// Ruche n'est pas installé.
    pub fn read(units: &Path) -> Result<Option<Self>, String> {
        let Ok(main) = std::fs::read_to_string(units.join("ruche.service")) else {
            return Ok(None);
        };
        let mut texts = vec![main];
        let mut extra: Vec<_> = std::fs::read_dir(units.join("ruche.service.d"))
            .map(|d| d.flatten().map(|e| e.path()).collect())
            .unwrap_or_default();
        extra.sort();
        for p in extra {
            if p.extension().is_some_and(|e| e == "conf") {
                texts.push(
                    std::fs::read_to_string(&p).map_err(|e| format!("{} : {e}", p.display()))?,
                );
            }
        }
        let last = texts.iter().rev().find_map(|t| exec(t));
        let line = last.ok_or("ruche.service n'a pas d'ExecStart")?;
        Self::parse(&line).map(Some)
    }

    fn parse(exec: &str) -> Result<Self, String> {
        let odd = || format!("réglages de ruche.service non reconnus : {exec}");
        let mut words = exec.split_whitespace();
        if !words.any(|w| w == "server") {
            return Err(odd());
        }
        let mut out = Vec::new();
        while let Some(w) = words.next() {
            if !w.starts_with("--") {
                return Err(odd());
            }
            let (k, v) = match w.split_once('=') {
                Some((k, v)) => (k, v),
                None => (w, words.next().ok_or_else(odd)?),
            };
            if v.starts_with("--") || !plain(v) {
                return Err(odd());
            }
            out.push((k.to_owned(), v.to_owned()));
        }
        Ok(Settings(out))
    }

    pub fn get(&self, name: &str) -> Option<&str> {
        let mut all = self.0.iter().filter(|(k, _)| k == name);
        all.next_back().map(|(_, v)| v.as_str())
    }

    /// Un réglage répété, comme `--miroir`.
    pub fn tous(&self, name: &str) -> Vec<&str> {
        let all = self.0.iter().filter(|(k, _)| k == name);
        all.map(|(_, v)| v.as_str()).collect()
    }

    fn set(&mut self, name: &str, values: &[String]) -> Result<(), String> {
        if values.is_empty() {
            return Ok(());
        }
        if let Some(v) = values.iter().find(|v| !plain(v)) {
            return Err(format!("{name} : caractère non permis dans `{v}`"));
        }
        self.0.retain(|(k, _)| k != name);
        let new = values.iter().map(|v| (name.to_owned(), v.clone()));
        self.0.extend(new);
        Ok(())
    }

    /// Applique les options données à `ruche install`.
    pub fn change(&mut self, a: &InstallArgs) -> Result<(), String> {
        let one = |v: Option<String>| v.into_iter().collect::<Vec<_>>();
        self.set("--https", &one(a.https.map(|v| v.to_string())))?;
        self.set("--http", &one(a.http.map(|v| v.to_string())))?;
        self.set("--acme-contact", &one(a.acme_contact.clone()))?;
        self.set("--miroir", &a.miroirs)
    }

    /// Reprend les options d'un autre serveur, sauf une adresse qui n'est pas d'ici.
    /// Rend ce qui n'est pas repris.
    pub fn reprendre(
        &mut self,
        r: &Reglages,
        racine: Option<String>,
    ) -> Result<Vec<String>, String> {
        let mut dits = vec![];
        for (option, voulue) in [("--https", &r.https), ("--http", &r.http)] {
            match voulue.parse().is_ok_and(d_ici) {
                true => self.set(option, std::slice::from_ref(voulue))?,
                false => dits.push(format!(
                    "l'ancien serveur écoutait sur `{option} {voulue}`, une adresse que celui-ci n'a pas : `ruche install {option} …` en donne une autre"
                )),
            }
        }
        // Jamais plus ouvert qu'avant : une adresse perdue ferme l'administration.
        let admin = match r.admin.parse() {
            Ok(EcouteAdmin::Fixe(a)) if !d_ici(a) => None,
            Ok(a) => Some(a),
            Err(_) => None,
        };
        if admin.is_none() {
            dits.push(format!(
                "l'administration à distance (`--admin {}`) est fermée : cette adresse n'est pas d'ici ; docs/guide-acces-distant.md dit comment la rouvrir",
                r.admin
            ));
        }
        let admin = admin.unwrap_or(EcouteAdmin::Non).to_string();
        self.set("--admin", &[admin])?;
        let un = |v: &Option<String>| v.iter().cloned().collect::<Vec<_>>();
        self.set("--acme-contact", &un(&r.acme_contact))?;
        self.set("--acme-annuaire", std::slice::from_ref(&r.acme_annuaire))?;
        self.set("--acme-racine", &un(&racine))?;
        self.set("--miroir", &r.miroirs)?;
        Ok(dits)
    }

    /// Le complément d'unité qui porte ces réglages, avec l'entrée dans son service.
    pub fn render(&self) -> String {
        self.rendre(true)
    }

    /// `entree` : les visiteurs sont servis par `ruche-entree.service`. Faux, `ruche`
    /// les sert lui-même : une installation sans ce service ne démarrerait pas.
    pub fn rendre(&self, entree: bool) -> String {
        let args = self.0.iter().map(|(k, v)| format!(" {k} {v}"));
        let entree = match entree {
            true => format!(
                "# Les visiteurs sont servis par ruche-entree.service, qui lit cette ligne.
Environment={VARIABLE}={SOCKET}
"
            ),
            false => String::new(),
        };
        format!(
            "# Écrit par `ruche install`, qui garde ces réglages. Pour en changer un :
# `ruche install --https …`, par exemple.
[Unit]
RequiresMountsFor={data}
# Pas de démarrage en boucle avant la création de la clé maître, sauf si elle
# est attendue à distance.
ConditionPathExists=|{data}/master.check
ConditionPathExists=|{data}/premier-admin

[Service]
{entree}ExecStart=
ExecStart={BIN} server{args}
",
            data = super::DATA,
            args = args.collect::<String>(),
        )
    }
}

/// Vrai si l'installation faite ici sert les visiteurs par `ruche-entree.service`.
pub fn entree_a_part(units: &Path) -> bool {
    let conf = std::fs::read_to_string(units.join(SETTINGS)).unwrap_or_default();
    conf.contains(&format!("\nEnvironment={VARIABLE}="))
}

/// Vrai si cette machine a l'adresse.
fn d_ici(a: std::net::SocketAddr) -> bool {
    std::net::TcpListener::bind((a.ip(), 0)).is_ok()
}

/// Sans rien que systemd interpréterait (espaces, guillemets, `%`, `$`).
fn plain(v: &str) -> bool {
    !v.is_empty()
        && v.chars()
            .all(|c| c.is_ascii_graphic() && !"\"'\\%$;".contains(c))
}

/// Chemin que l'unité de montage peut citer tel quel.
pub fn plain_path(p: &Path) -> bool {
    p.is_absolute() && p.to_str().is_some_and(plain)
}

/// Unité qui monte `disk` sur le dossier de données.
pub fn mount(disk: &Path) -> String {
    let opt = if super::disk::is_device(disk) {
        ""
    } else {
        "loop,"
    };
    format!(
        "# Écrit par `ruche install`.
[Unit]
Description=Disque de Ruche

[Mount]
What={}
Where={}
Type=ext4
Options={opt}nodev,nosuid

[Install]
WantedBy=multi-user.target
",
        disk.display(),
        super::DATA,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn units(files: &[(&str, &str)]) -> tempfile::TempDir {
        let d = tempfile::tempdir().unwrap();
        std::fs::create_dir(d.path().join("ruche.service.d")).unwrap();
        for (p, t) in files {
            std::fs::write(d.path().join(p), t).unwrap();
        }
        d
    }

    #[test]
    fn a_smaller_reserve_needs_a_stop_first() {
        let avec = |n: &str| format!("# FileDescriptorStoreMax=9\n[Service]\n{n}\nType=simple\n");
        let (plein, sans) = (avec("FileDescriptorStoreMax=512"), avec(""));
        assert!(reserve_baisse(SERVICE, &sans));
        assert!(reserve_baisse(&plein, &avec("FileDescriptorStoreMax=64")));
        assert!(!reserve_baisse(&plein, SERVICE));
        assert!(!reserve_baisse(&sans, SERVICE));
    }

    #[test]
    fn nothing_installed() {
        assert_eq!(Settings::read(units(&[]).path()), Ok(None));
    }

    /// Installation à la main du guide : l'unité livrée, sans complément.
    #[test]
    fn hand_made_install_keeps_its_defaults() {
        let d = units(&[("ruche.service", SERVICE)]);
        let s = Settings::read(d.path()).unwrap().unwrap();
        assert_eq!(s.get("--data"), Some("/var/lib/ruche"));
        assert_eq!(s.get("--https"), None);
    }

    /// Le vrai modèle du playbook, avec tous ses réglages.
    #[test]
    fn playbook_settings_survive() {
        let line = "ExecStart=/usr/local/bin/ruche server --data /var/lib/ruche --https 0.0.0.0:8443 --http 0.0.0.0:8880 --acme-contact mailto:a@b.org --miroir x=http://127.0.0.1:5000 --miroir y=https://z\n";
        let ansible = format!("[Service]\nExecStart=\n{line}");
        let d = units(&[("ruche.service", SERVICE), (ANSIBLE, &ansible)]);
        let mut s = Settings::read(d.path()).unwrap().unwrap();
        s.change(&InstallArgs::default()).unwrap();
        assert!(s.render().contains(line), "{}", s.render());

        // Relu depuis notre propre fichier, qui passe après celui d'Ansible.
        s.change(&InstallArgs {
            https: Some("0.0.0.0:443".parse().unwrap()),
            miroirs: vec!["n=https://m".into()],
            ..InstallArgs::default()
        })
        .unwrap();
        std::fs::write(d.path().join(SETTINGS), s.render()).unwrap();
        let again = Settings::read(d.path()).unwrap().unwrap();
        assert_eq!(again, s);
        assert_eq!(again.get("--https"), Some("0.0.0.0:443"));
        assert_eq!(again.get("--http"), Some("0.0.0.0:8880"));
        let text = again.render();
        assert!(text.contains("--miroir n=https://m") && !text.contains("5000"));
    }

    /// L'entrée et `ruche` se retrouvent au même endroit.
    #[test]
    fn both_units_name_the_same_socket() {
        let conf = format!("{UNITS}/{SETTINGS}");
        assert!(ENTREE.contains(&format!("{BIN} __entree {SOCKET} {conf}\n")));
        assert!(ENTREE.contains(&format!("grep -q ^Environment={VARIABLE}= {conf}\n")));
        assert!(ENTREE.contains(&format!("User={}\n", crate::entree::COMPTE)));
        let r = Settings::default().render();
        assert!(r.contains(&format!("\nEnvironment={VARIABLE}={SOCKET}\n")));
    }

    #[test]
    fn settings_of_a_lost_server_come_back() {
        let r = Reglages {
            https: "0.0.0.0:8443".into(),
            http: "192.0.2.7:80".into(),
            miroirs: vec!["x=https://m".into()],
            acme_annuaire: "https://ca/dir".into(),
            acme_contact: None,
            acme_racine: Some("PEM".into()),
            cgroup: "/ailleurs".into(),
            admin: "30005".into(),
        };
        let mut s = Settings::default();
        let dits = s.reprendre(&r, Some("/var/lib/ruche/acme-racine.pem".into()));
        let dits = dits.unwrap();
        assert!(
            dits.len() == 1 && dits[0].contains("192.0.2.7:80"),
            "{dits:?}"
        );
        assert_eq!(s.get("--https"), Some("0.0.0.0:8443"));
        assert_eq!(s.get("--http"), Some("0.0.0.0:80"));
        assert_eq!(s.get("--miroir"), Some("x=https://m"));
        assert_eq!(
            s.get("--acme-racine"),
            Some("/var/lib/ruche/acme-racine.pem")
        );
        assert_eq!(s.get("--data"), Some("/var/lib/ruche"));
        assert_eq!(s.get("--admin"), Some("30005"));
        assert!(!s.render().contains("ailleurs"));

        // Fermé reste fermé. Une adresse d'ailleurs ferme, au lieu d'ouvrir partout.
        let avec = |admin: &str| {
            let r = Reglages {
                http: "0.0.0.0:80".into(),
                admin: admin.into(),
                ..r.clone()
            };
            let mut s = Settings::default();
            let dits = s.reprendre(&r, None).unwrap();
            (s.get("--admin").map(ToOwned::to_owned), dits)
        };
        assert_eq!(avec("non"), (Some("non".into()), vec![]));
        assert_eq!(
            avec("127.0.0.1:30000"),
            (Some("127.0.0.1:30000".into()), vec![])
        );
        for a in ["10.255.255.254:30000", "0.0.0.0:30000", "n'importe quoi"] {
            let (s, dits) = avec(a);
            assert_eq!(s.as_deref(), Some("non"), "{a}");
            assert!(dits.len() == 1 && dits[0].contains("--admin"), "{dits:?}");
        }
    }

    /// Le playbook n'installe que `ruche` : lui dire d'attendre l'entrée l'empêcherait
    /// de démarrer.
    #[test]
    fn the_entry_is_asked_only_where_it_is_installed() {
        let d = tempfile::tempdir().unwrap();
        let conf = d.path().join(SETTINGS);
        std::fs::create_dir_all(conf.parent().unwrap()).unwrap();
        assert!(!entree_a_part(d.path()));
        let s = Settings::default();
        for entree in [true, false] {
            std::fs::write(&conf, s.rendre(entree)).unwrap();
            assert_eq!(entree_a_part(d.path()), entree);
            assert_eq!(
                Settings::parse(&exec(&s.rendre(entree)).unwrap())
                    .unwrap()
                    .0,
                s.0
            );
        }
        assert!(
            s.rendre(false)
                .contains("[Service]\nExecStart=\nExecStart=")
        );
    }

    #[test]
    fn unknown_lines_are_refused() {
        for l in [
            "/bin/sh -c 'ruche run'",
            "ruche server --data",
            "ruche server --data \"/a b\"",
            "ruche server --data --https",
        ] {
            assert!(Settings::parse(l).is_err(), "{l}");
        }
        let mut s = Settings::default();
        let a = InstallArgs {
            acme_contact: Some("mailto:a b\nExecStart=x".into()),
            ..InstallArgs::default()
        };
        assert!(s.change(&a).is_err());
    }
}
