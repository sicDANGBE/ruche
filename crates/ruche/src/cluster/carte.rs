//! Adresses où cette machine est sans doute joignable, pour sa carte.

use std::path::Path;

use ruche_state::{Placement, Store};

/// Adresses où cette machine est sans doute joignable : les noms de ses
/// portes, publics, puis les adresses de ses cartes réseau. En cluster, le nom
/// d'un site mène à n'importe quelle entrée : seuls restent les noms sous
/// lesquels les autres la connaissent déjà.
pub fn devinees(
    store: &Store,
    connue: Option<&[String]>,
    locales: &[std::net::Ipv4Addr],
    port: u16,
) -> Vec<String> {
    let noms: Vec<String> = match connue {
        Some(adresses) => {
            let ip = |a: &str| a.parse::<std::net::SocketAddr>().is_ok();
            adresses.iter().filter(|a| !ip(a)).cloned().collect()
        }
        None => crate::edge::hosts(store, &Placement::Seule)
            .into_keys()
            .filter(|n| !n.starts_with("*."))
            .take(4)
            .map(|n| format!("{n}:443"))
            .collect(),
    };
    noms.into_iter()
        .chain(locales.iter().map(|a| format!("{a}:{port}")))
        .collect()
}

/// Vrai pour une carte réseau de conteneurs ou de machines virtuelles.
pub fn pont(carte: &str) -> bool {
    const PONTS: [&str; 18] = [
        "rb-", "rv-", "docker", "br-", "veth", "virbr", "cni", "flannel", "lxc", "lxdbr", "podman",
        "nerdctl", "incus", "kube", "cbr", "cali", "cilium", "vnet",
    ];
    let net = Path::new("/sys/class/net");
    PONTS.iter().any(|p| carte.starts_with(p))
        || (net.join(carte).join("bridge").exists() && !materielle(net, carte, 4))
}

/// Vrai si la carte, ou une de celles sur lesquelles elle repose, est un vrai
/// matériel : le pont d'un réseau local en a un, celui de conteneurs non.
fn materielle(net: &Path, carte: &str, profondeur: u8) -> bool {
    let d = net.join(carte);
    if d.join("device").exists() {
        return true;
    }
    let dessous = std::fs::read_dir(&d).into_iter().flatten().flatten();
    profondeur > 0
        && dessous
            .filter_map(|e| Some(e.file_name().to_str()?.strip_prefix("lower_")?.to_owned()))
            .any(|c| materielle(net, &c, profondeur - 1))
}

/// Adresses IPv4 des cartes réseau, sans celles des conteneurs.
pub fn cartes() -> Vec<std::net::Ipv4Addr> {
    let mut out: Vec<std::net::Ipv4Addr> = nix::ifaddrs::getifaddrs()
        .into_iter()
        .flatten()
        .filter(|i| !pont(&i.interface_name))
        .filter_map(|i| Some(i.address?.as_sockaddr_in()?.ip()))
        .filter(|a| !a.is_loopback() && !a.is_link_local() && !a.is_unspecified())
        .collect();
    out.sort();
    out.dedup();
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invite_default_addresses() {
        let mut s = Store::new(ruche_state::Bus::new(4));
        for (n, h) in [("a", "Site.test"), ("b", "blog.test")] {
            let src = format!(
                "api = \"ruche/v1\"\nkind = \"porte\"\nname = \"{n}\"\nnamespace = \"a/x\"\n[ecoute]\ntype = \"https\"\nhote = \"{h}\"\n[vers]\nservice = \"web\"\nport = 80\n"
            );
            let o = ruche_config::load(std::path::Path::new("t.toml"), &src).unwrap();
            s.apply(ruche_state::Command::Put(Box::new(o.object)));
        }
        let locales = ["192.168.1.4".parse().unwrap()];
        assert_eq!(
            devinees(&s, None, &locales, 443),
            ["blog.test:443", "site.test:443", "192.168.1.4:443"]
        );
        // Reliée, un nouveau site ne change pas sa carte ; une nouvelle
        // adresse de carte réseau, si.
        let connue = ["maison.test:443".into(), "192.168.1.9:443".into()];
        assert_eq!(
            devinees(&s, Some(&connue), &locales, 443),
            ["maison.test:443", "192.168.1.4:443"]
        );
    }
}
