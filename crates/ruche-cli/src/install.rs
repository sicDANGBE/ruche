//! Options de `ruche install`, `ruche update` et `ruche uninstall`.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::str::FromStr;

use ruche_core::CleAdmin;

/// Taille en octets, écrite `20G`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Taille(pub u64);

impl FromStr for Taille {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, String> {
        let unit = |c| match c {
            'M' => Some(1u64 << 20),
            'G' => Some(1 << 30),
            'T' => Some(1 << 40),
            _ => None,
        };
        let parsed = s.char_indices().next_back().and_then(|(i, c)| {
            let n: u64 = s[..i].parse().ok()?;
            n.checked_mul(unit(c)?).filter(|n| *n > 0)
        });
        parsed
            .map(Taille)
            .ok_or_else(|| "attendu : un nombre suivi de M, G ou T, comme 20G".into())
    }
}

/// Options de `ruche install`.
#[derive(Debug, Default, clap::Args)]
pub struct InstallArgs {
    /// Contrôle la machine et s'arrête là, sans rien modifier.
    #[arg(long)]
    pub verifier: bool,
    /// Espace réservé à Ruche, qui ne pourra pas remplir le disque du système
    /// (20G, ou moins si la place manque). Sur un Ruche installé : l'agrandit.
    #[arg(long, value_name = "TAILLE")]
    pub taille: Option<Taille>,
    /// Où garder les données : un fichier, ou un disque ou volume LVM vierge
    /// (/var/lib/ruche.img par défaut).
    #[arg(long, value_name = "CHEMIN", value_hint = clap::ValueHint::AnyPath)]
    pub disque: Option<PathBuf>,
    /// Accepte un disque non chiffré (LUKS) sans poser la question.
    #[arg(long)]
    pub allow_unencrypted_disk: bool,
    /// Adresse HTTPS de l'entrée (0.0.0.0:443 par défaut).
    #[arg(long, value_name = "ADRESSE")]
    pub https: Option<SocketAddr>,
    /// Adresse HTTP, ouverte seulement si une porte l'autorise (0.0.0.0:80 par défaut).
    #[arg(long, value_name = "ADRESSE")]
    pub http: Option<SocketAddr>,
    /// Adresse prévenue par Let's Encrypt, par exemple `mailto:ops@example.org`.
    #[arg(long, value_name = "CONTACT")]
    pub acme_contact: Option<String>,
    /// Miroir de registre, `registre=https://adresse`. Répétable ; remplace les précédents.
    #[arg(long = "miroir", value_name = "REGISTRE=URL")]
    pub miroirs: Vec<String>,
    /// Machine neuve : sa clé maître se crée ensuite depuis votre poste, avec
    /// cette clé (`ruche cle` l'affiche) et `ruche --sur <machine> init`.
    #[arg(long, value_name = "CLÉ", conflicts_with = "rejoindre")]
    pub admin: Option<CleAdmin>,
    /// Relie la machine à un cluster, avec la carte de celle qui l'a créé
    /// (`ruche node carte`). Rien de secret n'est affiché ni demandé.
    #[arg(long, value_name = "CARTE")]
    pub rejoindre: Option<String>,
    /// Met à jour sans demander les parts : Ruche redémarre verrouillé, et ses
    /// sites ne répondent plus en HTTPS jusqu'à `ruche unlock`.
    #[arg(long)]
    pub rester_verrouille: bool,
}

/// Options de `ruche update`.
#[derive(Debug, clap::Args)]
pub struct UpdateArgs {
    /// Version voulue, comme 0.4.1 ; sinon, la dernière publiée.
    pub version: Option<String>,
    /// Cluster : garde les autres machines dans leur version, jusqu'à `--reprendre`.
    #[arg(long, conflicts_with_all = ["reprendre", "version", "verifier", "rester_verrouille"])]
    pub suspendre: bool,
    /// Cluster : le maître met à nouveau les autres à jour, même après un échec.
    #[arg(long, conflicts_with_all = ["version", "verifier", "rester_verrouille"])]
    pub reprendre: bool,
    /// Dit si une version plus récente existe, sans rien modifier.
    #[arg(long)]
    pub verifier: bool,
    /// Ne demande pas les parts : Ruche redémarre verrouillé, et ses sites ne
    /// répondent plus en HTTPS jusqu'à `ruche unlock`.
    #[arg(long)]
    pub rester_verrouille: bool,
}

/// Options de `ruche uninstall`.
#[derive(Debug, clap::Args)]
pub struct UninstallArgs {
    /// Supprime aussi les volumes, les secrets et l'état. Sans retour.
    #[arg(long)]
    pub effacer_donnees: bool,
    /// Ne demande pas de confirmation.
    #[arg(long)]
    pub oui: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes() {
        assert_eq!("20G".parse(), Ok(Taille(20 << 30)));
        assert_eq!("512M".parse(), Ok(Taille(512 << 20)));
        for bad in ["", "G", "20", "0G", "20g", "2é", "99999999999999T"] {
            assert!(bad.parse::<Taille>().is_err(), "{bad}");
        }
    }
}
