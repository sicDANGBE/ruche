//! Sauvegardes : clé, processus de copie, copie des services et de l'état.

pub mod banc;
mod bilan;
pub mod cle;
mod debit;
mod essai;
mod estimation;
mod etat;
pub mod generation;
pub mod horaire;
pub mod hote;
mod jetons;
mod lecture;
pub mod loin;
pub mod machine;
mod menage;
pub mod mesure;
pub mod nfs;
pub mod processus;
mod projet;
pub mod recevoir;
mod relecture;
pub mod rendre;
pub mod reprise;
mod restaurer;
pub mod reste;
pub mod s3;
pub mod serveur;
pub mod service;
#[cfg(test)]
mod tests;
mod veille;

use serde::{Deserialize, Serialize};

/// Pourquoi une copie n'a pas été faite. Tous les champs s'écrivent toujours : ils passent
/// en postcard entre les processus.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Echec {
    /// Code `R17xx`.
    pub code: String,
    /// En clair, sans secret ni donnée.
    pub texte: String,
    /// Suite qui peut contenir une donnée ou un nom de fichier : montrée à celui
    /// qui lance la copie, jamais gardée ni écrite dans un journal.
    #[serde(default)]
    pub detail: Option<String>,
    /// Le disque de sauvegarde n'a plus de place.
    #[serde(default)]
    pub plein: bool,
    /// Attendre n'y changera rien : un droit refusé, un disque qui n'est plus déclaré.
    #[serde(default)]
    pub fixe: bool,
    /// Le service était arrêté pour cette copie.
    #[serde(default)]
    pub arrete: bool,
}

impl Echec {
    /// Une cause et son code.
    pub fn new(code: &str, texte: impl Into<String>) -> Self {
        Echec {
            code: code.into(),
            texte: texte.into(),
            detail: None,
            plein: false,
            fixe: false,
            arrete: false,
        }
    }

    /// Une cause qui ne passera pas seule, si `oui`.
    fn fixe(mut self, oui: bool) -> Self {
        self.fixe = oui;
        self
    }

    /// Vrai si la même copie peut réussir plus tard, sans que personne ne change un
    /// réglage : dépôt pris, disque débranché, machine ou serveur absent.
    pub(crate) fn passager(&self) -> bool {
        let codes = ["R1400", "R1703", "R1720", "R1721", "R1740", "R1742"];
        !self.fixe && codes.contains(&self.code.as_str())
    }

    /// Ajoute de quoi comprendre, pour celui qui a lancé la copie.
    fn avec(mut self, detail: impl Into<String>) -> Self {
        self.detail = Some(detail.into()).filter(|d| !d.is_empty());
        self
    }

    /// Ce qui peut se garder.
    fn sans_detail(&self) -> Self {
        Echec {
            detail: None,
            plein: false,
            ..self.clone()
        }
    }

    /// Tout, pour celui qui a lancé la copie.
    fn complet(&self) -> String {
        match &self.detail {
            Some(d) => format!("{} : {d}", self.texte),
            None => self.texte.clone(),
        }
    }

    /// Quoi faire.
    pub fn aide(&self) -> &'static str {
        match self.code.as_str() {
            "R1400" => "déverrouillez avec `ruche unlock` (2 parts sur 3), puis relancez",
            "R1401" => {
                "donnez 2 parts différentes de l'ancien serveur, une par ligne ; après un `ruche rekey`, les nouvelles ; mais si le disque n'a reçu aucune copie depuis, il veut encore celles d'avant"
            }
            "R1703" => {
                "branchez et montez le bon disque ; si vous l'avez remplacé : `ruche disque accepter <nom>`"
            }
            "R1711" => {
                "remontez-le sur un Ruche neuf, sans service ; pour un seul service : `ruche restaurer <service> -n <namespace>`"
            }
            "R1712" => {
                "éteignez-le pour de bon, puis relancez : deux serveurs avec la même identité se disputeraient tout"
            }
            "R1713" => {
                "si un autre serveur les a reprises, n'y écrivez plus depuis celui-ci ; sinon, ce serveur a peut-être été piraté : `sudo ruche disque mettre-de-cote <dépôt>` sur la machine du disque garde ces copies et laisse la place à un dépôt neuf"
            }
            "R1720" => {
                "vérifiez que le disque est branché et monté, puis relancez ; un stockage S3 : son adresse, son seau, et sa clé, qui se change avec `ruche secret set <nom> -n plateforme` ; un NFS : son adresse, l'export et ses droits"
            }
            "R1721" => {
                "montez-y le disque ; si ce dossier est bien l'endroit voulu : `ruche disque accepter <nom>`"
            }
            "R1722" => {
                "rien n'a été gardé de cette copie ; essayez la commande d'export dans le service, et voyez `ruche logs`"
            }
            "R1723" => "les copies précédentes restent lisibles ; corrigez la cause et relancez",
            "R1724" => "voyez `ruche explain service` pour `[sauvegarde]`, et `ruche get disque`",
            "R1726" => "les copies : `ruche sauvegarde lister <service>`",
            "R1727" => {
                "rien n'a changé ; libérez de la place, ou augmentez `size` du volume, puis relancez"
            }
            "R1728" => {
                "rien de ce que le service avait n'est perdu ; essayez une autre copie (`--copie`) ou un autre disque (`--depuis`)"
            }
            "R1729" => {
                "l'ancien volume n'a pas été touché ; `[load]` doit recharger ce que `export` écrit : voir « Recharger une base » dans docs/reference-sauvegarde.md"
            }
            "R1730" => "rien n'a changé ; relancez quand vous voulez",
            "R1731" => "voyez `ruche sauvegarde`",
            "R1732" => {
                "le service a retrouvé ce qu'il avait avant ; voyez `ruche logs`, puis essayez une copie plus ancienne (`--copie`)"
            }
            "R1733" => {
                "si une autre machine de ce cluster marche encore : reliez celle-ci avec `ruche join`, puis relancez, et seuls les volumes reviendront ; si toutes sont perdues : ajoutez `--cluster-perdu`"
            }
            "R1734" => {
                "pour finir : corrigez la cause, puis relancez la même commande, sans `--abandonner` ; ce qui est déjà fait ne sera pas refait. `--abandonner` n'est possible que tant qu'aucun service n'est revenu"
            }
            "R1735" => {
                "rien n'est effacé ; `ruche restaurer <service> --annuler` réessaie, un redémarrage de Ruche aussi"
            }
            "R1736" => {
                "rien n'a changé pour ses données ; relancez : la restauration suivra les réglages d'aujourd'hui"
            }
            "R1737" => {
                "le fichier `ruche.generation`, à la racine du dépôt, tient en un nombre ; si ce serveur n'a jamais été remonté ailleurs, effacez-le : la copie suivante le refait"
            }
            "R1738" => {
                "ses volumes n'ont pas été touchés ; pour les remettre : `ruche stop <service>`, puis relancez la même commande ; ce qu'il a écrit depuis est gardé 7 jours"
            }
            "R1739" => {
                "pour resservir de cette machine : `sudo ruche uninstall --effacer-donnees`, puis `sudo ruche install`"
            }
            "R1740" => {
                "rien n'a changé ; quelque chose se sert du dépôt, ou une coupure y a laissé un verrou, qui compte 30 minutes ; Ruche réessaie seul une copie prévue ou un ménage, sinon relancez plus tard"
            }
            "R1741" => {
                "rien n'a été effacé, et rien ne le sera tant que cela dure ; si quelque chose ne se lit pas, `restic check` dit quoi : voir « Quand le ménage refuse » dans docs/reference-sauvegarde.md"
            }
            "R1742" => {
                "rien n'est perdu : ce qui est arrivé ne sera pas renvoyé ; voyez `ruche node`, puis relancez, ou attendez la prochaine copie"
            }
            "R1743" => {
                "le secret doit être dans `plateforme` et tenir en une ligne, `identifiant:clé` : `ruche secret set <nom> -n plateforme`"
            }
            "R1744" => {
                "rien n'y a été écrit ; un seul Ruche par endroit : donnez à ce disque un autre `prefixe` (S3) ou un autre export (NFS), puis `ruche apply`"
            }
            "R1745" => {
                "sur la machine qui a ce disque : vérifiez le dossier (`findmnt <dossier>`), puis `sudo ruche disque accepter <nom>`"
            }
            "R1750" => {
                "une copie prise maintenant n'aurait pas tout : elles reprendront seules, une fois ces fichiers arrivés ; si leur disque ne revient pas, `ruche restaurer <service> --renoncer` garde le service sans eux, pour de bon"
            }
            _ => "relancez : `ruche sauvegarde lancer`",
        }
    }
}

impl std::fmt::Display for Echec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} : {}", self.code, self.texte)
    }
}
