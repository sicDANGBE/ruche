//! Pare-feu et ports. Lit les règles ; ne fait passer aucun trafic.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};

use ruche_runtime::prereq::Finding;

use super::Theme::Reseau;
use super::machine::Machine;
use super::{Bilan, Constat};
use crate::install::{Settings, host};

pub const PLAGE: &str = "10.88.0.0/16";

/// Constat d'une installation, repris tel quel.
pub fn repris(f: Finding) -> Constat {
    let mut c = Constat::new(f.code, Reseau, f.message).detail(format!("{}.", f.note));
    c.remede = f
        .help
        .split(" ; ")
        .map(|h| match h.starts_with("ufw ") {
            true => format!("`sudo {h}`"),
            false => h.to_owned(),
        })
        .collect();
    c
}

/// `demon` : Ruche tourne. `regles` : sa table nftables est en place.
pub fn examiner(m: &Machine, demon: bool, regles: Option<bool>, b: &mut Bilan) {
    if !m.root {
        return b.non_vu(Reseau, "pare-feu : réservé à root");
    }
    let depart = b.constats.len();
    match regles {
        Some(false) if demon => b.constats.push(
            Constat::new("R1630", Reseau, "les règles de pare-feu de Ruche ont disparu")
                .detail("Un autre programme les a effacées (`nft flush ruleset`, redémarrage de nftables). Les projets ne sont plus isolés les uns des autres.")
                .detail("Ruche les remet d'habitude en une seconde : cette fois, il n'y arrive pas. `ruche logs` dit pourquoi.")
                .remede("`sudo systemctl restart ruche`, puis `sudo ruche unlock` s'il revient verrouillé ; les conteneurs continuent"),
        ),
        None => b.non_vu(Reseau, "règles de pare-feu de Ruche : nftables ne répond pas"),
        _ => {}
    }
    let unites = m.chemin("/etc/systemd/system");
    let reglages = Settings::read(&unites).ok().flatten().unwrap_or_default();
    if let Some(f) = host::firewall(&reglages, &m.chemin("/etc/ufw")) {
        match f.message.contains("firewalld") {
            // Ses règles ne sont pas lues : ne pas alerter à chaque fois.
            true => b.non_vu(
                Reseau,
                "firewalld est actif : ses règles ne sont pas relues",
            ),
            false => b.constats.push(repris(f)),
        }
    }
    if let Some(dev) = host::overlap(&m.lire("/proc/net/route").unwrap_or_default()) {
        b.constats.push(
            Constat::new(
                "R0013",
                Reseau,
                format!("le réseau {PLAGE} sert déjà à {dev}"),
            )
            .detail(
                "Ruche l'utilise pour ses conteneurs ; c'est aussi le réseau par défaut de Podman.",
            )
            .remede("retirez cette route, ou changez le réseau de cet autre programme"),
        );
    }
    docker(m, b);
    let https = reglages.get("--https").and_then(|a| a.parse().ok());
    let https = https.unwrap_or(SocketAddr::from((Ipv4Addr::UNSPECIFIED, 443)));
    let port = https.port();
    if let Some(p) = autre(m, https).filter(|_| demon) {
        b.constats.push(
            Constat::new("R0012", Reseau, format!("le port {port} est tenu par {p}"))
                .detail("Ruche doit y recevoir le HTTPS de tous les sites.")
                .remede(format!(
                    "arrêtez {p}, puis `sudo systemctl restart ruche`, et `sudo ruche unlock` s'il revient verrouillé"
                )),
        );
    }
    if b.constats.len() == depart {
        b.bien(Reseau, "règles de pare-feu en place");
    }
}

/// Un autre programme tient l'adresse de Ruche, et Ruche non. Le même port à
/// une autre adresse, par exemple 127.0.0.2, ne gêne pas.
fn autre(m: &Machine, https: SocketAddr) -> Option<String> {
    let s = m.lancer("ss", &["-Htlnp", &format!("sport = :{}", https.port())]);
    let texte = s.ok()?.texte;
    // `users:(("ruche",pid=7,fd=9),("systemd",pid=1,fd=40))` : systemd garde
    // une copie des ports de Ruche.
    if texte.contains("(\"ruche\",") {
        return None;
    }
    texte.lines().filter(|l| gene(l, https.ip())).find_map(|l| {
        let (_, r) = l.split_once("users:((\"")?;
        Some(r.split_once('"')?.0.to_owned())
    })
}

/// Cette ligne de `ss` tient l'adresse voulue, ou toutes (`0.0.0.0`, `*`,
/// `[::]`), ou bien Ruche les veut toutes.
fn gene(ligne: &str, voulue: IpAddr) -> bool {
    let locale = ligne.split_whitespace().nth(3).unwrap_or_default();
    let ip = locale.rsplit_once(':').map_or("", |(ip, _)| ip);
    let ip = ip.split('%').next().unwrap_or_default();
    match ip.trim_matches(['[', ']']).parse::<IpAddr>() {
        Ok(ip) => voulue.is_unspecified() || ip.is_unspecified() || ip == voulue,
        Err(_) => true,
    }
}

/// Docker règle le passage de tout l'hôte à « refuser ». Avec `br_netfilter`,
/// même deux conteneurs d'un même pont y sont soumis.
fn docker(m: &Machine, b: &mut Bilan) {
    let actif = m.lire("/proc/sys/net/bridge/bridge-nf-call-iptables");
    if actif.as_deref() != Some("1") {
        return;
    }
    let s = match m.lancer("iptables", &["-S"]) {
        Ok(s) if s.code == 0 => s,
        _ => return b.non_vu(Reseau, "règles de Docker : `iptables` n'a pas répondu"),
    };
    let l = |f: &dyn Fn(&str) -> bool| s.texte.lines().any(f);
    let refuse = l(&|l| l == "-P FORWARD DROP") && l(&|l| l == "-N DOCKER-USER");
    let passe = l(&|l| {
        let chaine = ["DOCKER-USER", "FORWARD", "ufw-user-forward"];
        chaine.iter().any(|c| l.starts_with(&format!("-A {c} ")))
            && l.contains(PLAGE)
            && l.ends_with("-j ACCEPT")
    });
    if refuse && !passe {
        b.constats.push(
            Constat::new("W1631", Reseau, "Docker coupe les liaisons entre services d'un même projet")
                .detail("Docker refuse le trafic qu'il ne connaît pas, et le module `br_netfilter` lui soumet celui de Ruche.")
                .remede(format!("`sudo iptables -I DOCKER-USER -s {PLAGE} -d {PLAGE} -j ACCEPT`"))
                .remede("à refaire après chaque redémarrage de la machine ou de Docker"),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bilan(br: &str, iptables: &str, ss: &str, regles: Option<bool>) -> Vec<&'static str> {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("proc/sys/net/bridge");
        std::fs::create_dir_all(&p).unwrap();
        std::fs::write(p.join("bridge-nf-call-iptables"), br).unwrap();
        let mut m = Machine::fausse(d.path());
        m.repond("iptables -S", Ok(iptables));
        m.repond("ss -Htlnp sport = :443", Ok(ss));
        let mut b = Bilan::default();
        examiner(&m, true, regles, &mut b);
        b.constats.iter().map(|c| c.code).collect()
    }

    const DOCKER: &str = "-P INPUT ACCEPT\n-P FORWARD DROP\n-N DOCKER-USER\n";
    const RUCHE: &str = r#"LISTEN 0 1 0.0.0.0:443 0.0.0.0:* users:(("ruche",pid=1,fd=9))"#;

    #[test]
    fn docker_with_br_netfilter_drops() {
        assert_eq!(bilan("1\n", DOCKER, RUCHE, Some(true)), ["W1631"]);
    }

    #[test]
    fn docker_is_fine_without_br_netfilter_or_with_the_rule() {
        assert!(bilan("0\n", DOCKER, RUCHE, Some(true)).is_empty());
        let regle = "-A DOCKER-USER -s 10.88.0.0/16 -d 10.88.0.0/16 -j ACCEPT\n";
        assert!(bilan("1\n", &format!("{DOCKER}{regle}"), RUCHE, Some(true)).is_empty());
        assert!(bilan("1\n", "-P FORWARD ACCEPT\n", RUCHE, Some(true)).is_empty());
    }

    #[test]
    fn flushed_rules_and_busy_port() {
        assert_eq!(bilan("0", "", RUCHE, Some(false)), ["R1630"]);
        let nginx = RUCHE.replace("ruche", "nginx");
        assert_eq!(bilan("0", "", &nginx, Some(true)), ["R0012"]);
        let garde = RUCHE.replace("((", r#"(("systemd",pid=1,fd=40),("#);
        assert!(bilan("0", "", &garde, Some(true)).is_empty());
        // Chacun son adresse.
        let deux = format!("{}\n{RUCHE}", nginx.replace("0.0.0.0:443", "127.0.0.2:443"));
        assert!(bilan("0", "", &deux, Some(true)).is_empty());
    }

    #[test]
    fn same_port_on_another_address_is_not_in_the_way() {
        let ligne = |a: &str| format!("LISTEN 0 1 {a}:443 0.0.0.0:*");
        let ici = IpAddr::from([127, 0, 0, 1]);
        for a in ["127.0.0.2", "192.168.1.2%eth0", "[::1]"] {
            assert!(!gene(&ligne(a), ici), "{a}");
            assert!(gene(&ligne(a), Ipv4Addr::UNSPECIFIED.into()), "{a}");
        }
        for a in ["127.0.0.1", "0.0.0.0", "*", "[::]"] {
            assert!(gene(&ligne(a), ici), "{a}");
        }
    }

    #[test]
    fn missing_ufw_rules_are_commands_to_copy() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("etc/ufw");
        std::fs::create_dir_all(&p).unwrap();
        std::fs::write(p.join("ufw.conf"), "ENABLED=yes\n").unwrap();
        let mut b = Bilan::default();
        examiner(&Machine::fausse(d.path()), true, Some(true), &mut b);
        assert_eq!(b.constats[0].code, "W0014");
        assert!(
            b.constats[0]
                .remede
                .contains(&"`sudo ufw allow 443/tcp`".into()),
            "{b:?}"
        );
    }
}
