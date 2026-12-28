//! Enregistrements CAA : quelle autorité peut certifier un nom, et pour quel
//! compte (RFC 8659 et 8657).

use std::net::SocketAddr;

use hickory_proto::op::{Message, MessageType, OpCode, Query, ResponseCode};
use hickory_proto::rr::{Name, RData, RecordType};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

use crate::{UPSTREAM_TIMEOUT, forward};

/// Ce que le DNS d'un nom laisse faire.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    /// Seul ce compte obtient un certificat pour ce nom.
    Protege,
    /// Aucun enregistrement : tout compte de toute autorité en obtient un.
    Absent,
    /// Il y en a, mais d'autres comptes passent.
    Ouvert,
    /// Ce compte-ci est refusé.
    Bloque,
}

/// Enregistrement qui réserve `nom` à un compte de l'autorité.
pub fn ligne(nom: &str, autorite: &str, compte: &str) -> String {
    format!("{nom}. CAA 0 issue \"{autorite}; accounturi={compte}; validationmethods=tls-alpn-01\"")
}

/// Juge les valeurs `issue` qui s'appliquent à un nom.
fn juger(valeurs: &[String], autorite: &str, compte: &str) -> Verdict {
    if valeurs.is_empty() {
        return Verdict::Absent;
    }
    let (mut admis, mut ouvert) = (false, false);
    for v in valeurs {
        let mut morceaux = v.split(';').map(str::trim);
        let qui = morceaux.next().unwrap_or_default();
        let options: Vec<(&str, &str)> = morceaux
            .filter_map(|m| m.split_once('='))
            .map(|(c, v)| (c.trim(), v.trim()))
            .collect();
        let option = |nom: &str| {
            let mut o = options.iter().filter(|(c, _)| c.eq_ignore_ascii_case(nom));
            o.next().map(|(_, v)| *v)
        };
        let par_nous = option("validationmethods")
            .is_none_or(|m| m.split(',').any(|m| m.trim() == "tls-alpn-01"));
        let uri = option("accounturi");
        admis |= qui.eq_ignore_ascii_case(autorite) && par_nous && uri.is_none_or(|u| u == compte);
        // Un nom d'autorité vide n'en admet aucune.
        ouvert |= !qui.is_empty() && uri.is_none();
    }
    match (admis, ouvert) {
        (false, _) => Verdict::Bloque,
        (true, true) => Verdict::Ouvert,
        (true, false) => Verdict::Protege,
    }
}

/// Demande au serveur DNS `amont` ce que le nom, ou à défaut le plus proche de
/// ses parents, laisse faire.
pub async fn verifier(
    nom: &str,
    autorite: &str,
    compte: &str,
    amont: SocketAddr,
) -> Result<Verdict, String> {
    let mut reste = nom.trim_end_matches('.');
    loop {
        if let Some(valeurs) = demander(reste, amont).await? {
            return Ok(juger(&valeurs, autorite, compte));
        }
        match reste.split_once('.') {
            Some((_, parent)) => reste = parent,
            None => return Ok(Verdict::Absent),
        }
    }
}

/// Valeurs `issue` de ce nom précis ; `None` : il n'a aucun CAA.
async fn demander(nom: &str, amont: SocketAddr) -> Result<Option<Vec<String>>, String> {
    let texte = |e: &dyn std::fmt::Display| format!("{nom} : {e}");
    let fqdn = Name::from_ascii(format!("{nom}.")).map_err(|e| texte(&e))?;
    // Identifiant peu prévisible, sans dépendance de plus.
    let id = std::hash::BuildHasher::hash_one(&std::hash::RandomState::new(), nom) as u16;
    let mut q = Message::new(id, MessageType::Query, OpCode::Query);
    q.metadata.recursion_desired = true;
    q.add_query(Query::query(fqdn, RecordType::CAA));
    let q = q.to_vec().map_err(|e| texte(&e))?;
    let muet = || format!("{nom} : pas de réponse de {amont}");
    let lire = |r: &[u8]| Message::from_vec(r).map_err(|e| texte(&e));
    let mut r = lire(&forward(amont, &q).await.ok_or_else(muet)?)?;
    if r.metadata.truncation {
        r = lire(&par_tcp(amont, &q).await.ok_or_else(muet)?)?;
    }
    match r.metadata.response_code {
        ResponseCode::NoError => {}
        ResponseCode::NXDomain => return Ok(None),
        autre => return Err(texte(&autre)),
    }
    // Les réponses suivent les alias : seul le type compte.
    let caa = r.answers.iter().filter_map(|a| match &a.data {
        RData::CAA(c) => Some(c),
        _ => None,
    });
    let caa: Vec<_> = caa.collect();
    let issue = caa.iter().filter(|c| c.tag.eq_ignore_ascii_case("issue"));
    let valeurs = issue.map(|c| String::from_utf8_lossy(&c.value).into_owned());
    Ok((!caa.is_empty()).then(|| valeurs.collect()))
}

async fn par_tcp(amont: SocketAddr, q: &[u8]) -> Option<Vec<u8>> {
    let echange = async {
        let mut s = TcpStream::connect(amont).await.ok()?;
        s.write_all(&u16::try_from(q.len()).ok()?.to_be_bytes())
            .await
            .ok()?;
        s.write_all(q).await.ok()?;
        let mut r = vec![0u8; usize::from(s.read_u16().await.ok()?)];
        s.read_exact(&mut r).await.ok()?;
        (r.get(..2) == q.get(..2)).then_some(r)
    };
    tokio::time::timeout(UPSTREAM_TIMEOUT, echange).await.ok()?
}

#[cfg(test)]
mod tests {
    use super::*;
    use hickory_proto::rr::Record;
    use hickory_proto::rr::rdata::CAA;
    use tokio::net::UdpSocket;

    const COMPTE: &str = "https://acme-v02.api.letsencrypt.org/acme/acct/42";

    fn vu(valeurs: &[&str]) -> Verdict {
        let v: Vec<String> = valeurs.iter().map(|v| v.to_string()).collect();
        juger(&v, "letsencrypt.org", COMPTE)
    }

    #[test]
    fn only_a_record_bound_to_our_account_protects() {
        let ligne = ligne("site.test", "letsencrypt.org", COMPTE);
        let valeur = ligne.split('"').nth(1).unwrap();
        assert_eq!(vu(&[valeur]), Verdict::Protege);
        assert_eq!(vu(&[valeur, ";"]), Verdict::Protege);
        assert_eq!(vu(&[]), Verdict::Absent);
        assert_eq!(vu(&["letsencrypt.org"]), Verdict::Ouvert);
        assert_eq!(vu(&[valeur, "autre.test"]), Verdict::Ouvert);
        let autre_compte = valeur.replace("/42", "/7");
        assert_eq!(vu(&[valeur, &autre_compte]), Verdict::Protege);
        for bloque in [
            ";",
            "autre.test",
            &autre_compte,
            "letsencrypt.org; validationmethods=dns-01",
        ] {
            assert_eq!(vu(&[bloque]), Verdict::Bloque, "{bloque}");
        }
    }

    /// Un DNS où seul `example.org` a un CAA, et où `panne.test` échoue.
    async fn dns(valeur: &'static str) -> SocketAddr {
        let s = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let adresse = s.local_addr().unwrap();
        tokio::spawn(async move {
            let mut b = [0u8; 1500];
            loop {
                let (n, de) = s.recv_from(&mut b).await.unwrap();
                let q = Message::from_vec(&b[..n]).unwrap();
                let nom = q.queries[0].name().clone();
                let mut r = Message::response(q.metadata.id, OpCode::Query);
                r.add_query(q.queries[0].clone());
                match nom.to_ascii().as_str() {
                    "example.org." => {
                        let mut c = CAA::new_issue(false, None, vec![]);
                        c.value = valeur.into();
                        r.add_answer(Record::from_rdata(nom, 60, RData::CAA(c)));
                    }
                    "panne.test." => r.metadata.response_code = ResponseCode::ServFail,
                    _ => r.metadata.response_code = ResponseCode::NXDomain,
                }
                s.send_to(&r.to_vec().unwrap(), de).await.unwrap();
            }
        });
        adresse
    }

    #[tokio::test]
    async fn the_closest_parent_decides() {
        let amont = dns("letsencrypt.org").await;
        let v = async |n| verifier(n, "letsencrypt.org", COMPTE, amont).await;
        assert_eq!(v("photos.example.org").await, Ok(Verdict::Ouvert));
        assert_eq!(v("a.b.example.org").await, Ok(Verdict::Ouvert));
        assert_eq!(v("photos.example.net").await, Ok(Verdict::Absent));
        assert!(v("panne.test").await.is_err(), "sans réponse, pas d'avis");
    }
}
