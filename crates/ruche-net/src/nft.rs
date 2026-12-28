//! Pare-feu nf_tables, encodé directement en netlink (sans libnftnl, GPL).
//!
//! Toute la table `inet ruche` est remplacée en un seul lot atomique :
//! création (si absente), suppression, recréation, chaînes, règles.

use std::io::ErrorKind;

use crate::NetError;
use crate::netlink::{
    F_ACK, F_APPEND, F_CREATE, F_DUMP, F_REQUEST, Msg, NETLINK_NETFILTER, Socket,
};

/// Table gérée par Ruche.
pub const TABLE: &str = "ruche";

const NFNL_SUBSYS_NFTABLES: u16 = 10;
const NFNL_MSG_BATCH_BEGIN: u16 = 0x10;
const NFNL_MSG_BATCH_END: u16 = 0x11;
const NFT_MSG_NEWTABLE: u16 = 0;
const NFT_MSG_GETTABLE: u16 = 1;
const NFT_MSG_DELTABLE: u16 = 2;
const NFT_MSG_NEWCHAIN: u16 = 3;
const NFT_MSG_GETCHAIN: u16 = 4;
const NFT_MSG_NEWRULE: u16 = 6;
const NFT_MSG_GETRULE: u16 = 7;
const NFPROTO_INET: u8 = 1;
const NFPROTO_UNSPEC: u8 = 0;

const NFT_REG_VERDICT: u32 = 0;
const NFT_REG_1: u32 = 1;
const NFT_META_L4PROTO: u32 = 16;
const NFT_META_IIFNAME: u32 = 6;
const NFT_META_OIFNAME: u32 = 7;
const NFT_META_SKUID: u32 = 10;
const NFT_PAYLOAD_TRANSPORT: u32 = 2;
const NFT_CT_STATE: u32 = 0;
const NFT_CMP_EQ: u32 = 0;
const NFT_CMP_NEQ: u32 = 1;
const NFT_RANGE_EQ: u32 = 0;
const CT_ESTABLISHED: u32 = 1 << 1;
const CT_RELATED: u32 = 1 << 2;
const NF_DROP: u32 = 0;
const NF_ACCEPT: u32 = 1;
const NF_INET_LOCAL_IN: u32 = 1;
const NF_INET_FORWARD: u32 = 2;
const NF_INET_LOCAL_OUT: u32 = 3;
const IPPROTO_TCP: u8 = 6;
const IPPROTO_UDP: u8 = 17;

/// Chaîne de la table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Chain {
    /// Vers l'hôte.
    Input,
    /// Traversant l'hôte.
    Forward,
    /// Émis par l'hôte.
    Output,
}

impl Chain {
    fn name(self) -> &'static str {
        match self {
            Self::Input => "input",
            Self::Forward => "forward",
            Self::Output => "output",
        }
    }
    fn hook(self) -> u32 {
        match self {
            Self::Input => NF_INET_LOCAL_IN,
            Self::Forward => NF_INET_FORWARD,
            Self::Output => NF_INET_LOCAL_OUT,
        }
    }
}

/// Protocole de transport.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum L4 {
    /// TCP.
    Tcp,
    /// UDP.
    Udp,
}

impl L4 {
    fn num(self) -> u8 {
        match self {
            Self::Tcp => IPPROTO_TCP,
            Self::Udp => IPPROTO_UDP,
        }
    }
    fn name(self) -> &'static str {
        match self {
            Self::Tcp => "tcp",
            Self::Udp => "udp",
        }
    }
}

/// Condition d'une règle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Match {
    /// Interface d'entrée commençant par ce préfixe.
    IifPrefix(String),
    /// Interface de sortie commençant par ce préfixe.
    OifPrefix(String),
    /// Interface d'entrée portant exactement ce nom.
    Iif(String),
    /// Interface de sortie portant exactement ce nom.
    Oif(String),
    /// Connexion établie ou liée.
    CtEstablished,
    /// Socket ouvert par ce compte de l'hôte.
    SkUid(u32),
    /// Port de destination.
    Dport(L4, u16),
    /// Plage de ports de destination.
    DportRange(L4, u16, u16),
}

/// Décision.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    /// Accepter.
    Accept,
    /// Rejeter silencieusement.
    Drop,
}

/// Règle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rule {
    /// Chaîne.
    pub chain: Chain,
    /// Conditions (toutes vraies).
    pub matches: Vec<Match>,
    /// Décision.
    pub verdict: Verdict,
}

impl Rule {
    /// Syntaxe `nft`, telle que `nft list table inet ruche` l'affiche.
    pub fn render(&self) -> String {
        let mut parts: Vec<String> = Vec::new();
        for m in &self.matches {
            parts.push(match m {
                Match::IifPrefix(p) => format!("iifname \"{p}*\""),
                Match::OifPrefix(p) => format!("oifname \"{p}*\""),
                Match::Iif(n) => format!("iifname \"{n}\""),
                Match::Oif(n) => format!("oifname \"{n}\""),
                Match::CtEstablished => "ct state established,related".into(),
                Match::SkUid(u) => format!("meta skuid {u}"),
                Match::Dport(l, p) => format!("{} dport {p}", l.name()),
                Match::DportRange(l, a, b) => format!("{} dport {a}-{b}", l.name()),
            });
        }
        parts.push(match self.verdict {
            Verdict::Accept => "accept".into(),
            Verdict::Drop => "drop".into(),
        });
        parts.join(" ")
    }
}

/// Ce que le pare-feu doit permettre.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FirewallSpec {
    /// Préfixe des ponts des projets.
    pub bridge_prefix: String,
    /// Ponts des projets. Le trafic d'un pont vers lui-même (deux instances du
    /// même projet) passe : il ne traverse cette table que si `br_netfilter`
    /// est chargé, ce que fait Kubernetes.
    pub bridges: Vec<String>,
    /// Ports TCP de l'hôte joignables depuis les conteneurs (proxy de sortie) ; DNS toujours permis.
    pub bridge_tcp_ports: Vec<u16>,
    /// Seuls comptes de l'hôte qui peuvent ouvrir une connexion vers les
    /// conteneurs : ceux du démon (sondes) et de l'entrée (visiteurs).
    pub uids: Vec<u32>,
    /// Plage du cluster (fermée par défaut).
    pub range: (u16, u16),
    /// Ports de la plage ouverts (attribués à une porte `tls`).
    pub open_ports: Vec<u16>,
}

/// Règles, dans l'ordre d'évaluation.
pub fn rules(spec: &FirewallSpec) -> Vec<Rule> {
    use Match::*;
    let br = || IifPrefix(spec.bridge_prefix.clone());
    let r = |chain, matches, verdict| Rule {
        chain,
        matches,
        verdict,
    };
    let mut out = vec![
        r(Chain::Input, vec![br(), CtEstablished], Verdict::Accept),
        r(
            Chain::Input,
            vec![br(), Dport(L4::Udp, 53)],
            Verdict::Accept,
        ),
        r(
            Chain::Input,
            vec![br(), Dport(L4::Tcp, 53)],
            Verdict::Accept,
        ),
    ];
    for p in &spec.bridge_tcp_ports {
        out.push(r(
            Chain::Input,
            vec![br(), Dport(L4::Tcp, *p)],
            Verdict::Accept,
        ));
    }
    out.push(r(Chain::Input, vec![br()], Verdict::Drop));
    let mut open = spec.open_ports.clone();
    open.sort_unstable();
    open.dedup();
    for p in open {
        if (spec.range.0..=spec.range.1).contains(&p) {
            out.push(r(Chain::Input, vec![Dport(L4::Tcp, p)], Verdict::Accept));
        }
    }
    out.push(r(
        Chain::Input,
        vec![DportRange(L4::Tcp, spec.range.0, spec.range.1)],
        Verdict::Drop,
    ));
    out.push(r(
        Chain::Input,
        vec![DportRange(L4::Udp, spec.range.0, spec.range.1)],
        Verdict::Drop,
    ));
    for b in &spec.bridges {
        out.push(r(
            Chain::Forward,
            vec![Iif(b.clone()), Oif(b.clone())],
            Verdict::Accept,
        ));
    }
    out.push(r(Chain::Forward, vec![br()], Verdict::Drop));
    out.push(r(
        Chain::Forward,
        vec![OifPrefix(spec.bridge_prefix.clone())],
        Verdict::Drop,
    ));
    // Depuis l'hôte : les réponses (DNS, proxy de sortie) et les deux
    // programmes de Ruche.
    let to_br = || OifPrefix(spec.bridge_prefix.clone());
    out.push(r(
        Chain::Output,
        vec![to_br(), CtEstablished],
        Verdict::Accept,
    ));
    for uid in &spec.uids {
        out.push(r(
            Chain::Output,
            vec![to_br(), SkUid(*uid)],
            Verdict::Accept,
        ));
    }
    out.push(r(Chain::Output, vec![to_br()], Verdict::Drop));
    out
}

fn nfgen(ty: u16, flags: u16, family: u8, res_id: u16) -> Msg {
    let mut m = Msg::new(ty, flags);
    let rid = res_id.to_be_bytes();
    m.raw(&[family, 0, rid[0], rid[1]]);
    m
}

fn nft(ty: u16, flags: u16) -> Msg {
    nfgen(
        (NFNL_SUBSYS_NFTABLES << 8) | ty,
        F_REQUEST | F_ACK | flags,
        NFPROTO_INET,
        0,
    )
}

fn expr(m: &mut Msg, name: &str, body: impl FnOnce(&mut Msg)) {
    m.nest(1); // NFTA_LIST_ELEM
    m.attr_str(1, name); // NFTA_EXPR_NAME
    m.nest(2); // NFTA_EXPR_DATA
    body(m);
    m.end();
    m.end();
}

fn data(m: &mut Msg, ty: u16, bytes: &[u8]) {
    m.nest(ty);
    m.attr(1, bytes); // NFTA_DATA_VALUE
    m.end();
}

fn cmp(m: &mut Msg, op: u32, bytes: &[u8]) {
    expr(m, "cmp", |m| {
        m.attr_be32(1, NFT_REG_1);
        m.attr_be32(2, op);
        data(m, 3, bytes);
    });
}

fn meta(m: &mut Msg, key: u32) {
    expr(m, "meta", |m| {
        m.attr_be32(2, key); // NFTA_META_KEY
        m.attr_be32(1, NFT_REG_1); // NFTA_META_DREG
    });
}

fn dport(m: &mut Msg, l4: L4) {
    meta(m, NFT_META_L4PROTO);
    cmp(m, NFT_CMP_EQ, &[l4.num()]);
    expr(m, "payload", |m| {
        m.attr_be32(1, NFT_REG_1);
        m.attr_be32(2, NFT_PAYLOAD_TRANSPORT);
        m.attr_be32(3, 2);
        m.attr_be32(4, 2);
    });
}

fn encode_rule(rule: &Rule) -> Msg {
    let mut m = nft(NFT_MSG_NEWRULE, F_CREATE | F_APPEND);
    m.attr_str(1, TABLE); // NFTA_RULE_TABLE
    m.attr_str(2, rule.chain.name()); // NFTA_RULE_CHAIN
    m.nest(4); // NFTA_RULE_EXPRESSIONS
    for x in &rule.matches {
        match x {
            Match::IifPrefix(p) | Match::OifPrefix(p) => {
                let key = if matches!(x, Match::IifPrefix(_)) {
                    NFT_META_IIFNAME
                } else {
                    NFT_META_OIFNAME
                };
                meta(&mut m, key);
                cmp(&mut m, NFT_CMP_EQ, p.as_bytes());
            }
            Match::Iif(n) | Match::Oif(n) => {
                let key = if matches!(x, Match::Iif(_)) {
                    NFT_META_IIFNAME
                } else {
                    NFT_META_OIFNAME
                };
                // Nom complet : comparé sur IFNAMSIZ octets, zéros compris.
                let mut name = [0u8; 16];
                name[..n.len()].copy_from_slice(n.as_bytes());
                meta(&mut m, key);
                cmp(&mut m, NFT_CMP_EQ, &name);
            }
            Match::CtEstablished => {
                expr(&mut m, "ct", |m| {
                    m.attr_be32(2, NFT_CT_STATE); // NFTA_CT_KEY
                    m.attr_be32(1, NFT_REG_1); // NFTA_CT_DREG
                });
                expr(&mut m, "bitwise", |m| {
                    m.attr_be32(1, NFT_REG_1);
                    m.attr_be32(2, NFT_REG_1);
                    m.attr_be32(3, 4);
                    data(m, 4, &(CT_ESTABLISHED | CT_RELATED).to_ne_bytes());
                    data(m, 5, &0u32.to_ne_bytes());
                });
                cmp(&mut m, NFT_CMP_NEQ, &0u32.to_ne_bytes());
            }
            Match::SkUid(u) => {
                meta(&mut m, NFT_META_SKUID);
                cmp(&mut m, NFT_CMP_EQ, &u.to_ne_bytes());
            }
            Match::Dport(l4, p) => {
                dport(&mut m, *l4);
                cmp(&mut m, NFT_CMP_EQ, &p.to_be_bytes());
            }
            Match::DportRange(l4, a, b) => {
                dport(&mut m, *l4);
                expr(&mut m, "range", |m| {
                    m.attr_be32(1, NFT_REG_1);
                    m.attr_be32(2, NFT_RANGE_EQ);
                    data(m, 3, &a.to_be_bytes());
                    data(m, 4, &b.to_be_bytes());
                });
            }
        }
    }
    let code = match rule.verdict {
        Verdict::Accept => NF_ACCEPT,
        Verdict::Drop => NF_DROP,
    };
    expr(&mut m, "immediate", |m| {
        m.attr_be32(1, NFT_REG_VERDICT);
        m.nest(2); // NFTA_IMMEDIATE_DATA
        m.nest(2); // NFTA_DATA_VERDICT
        m.attr_be32(1, code); // NFTA_VERDICT_CODE
        m.end();
        m.end();
    });
    m.end();
    m
}

fn table(ty: u16, flags: u16) -> Msg {
    let mut m = nft(ty, flags);
    m.attr_str(1, TABLE);
    m
}

fn edge(ty: u16) -> Msg {
    nfgen(ty, F_REQUEST, NFPROTO_UNSPEC, NFNL_SUBSYS_NFTABLES)
}

/// Lot complet de messages (début de lot, table, chaînes, règles, fin de lot).
pub fn batch(spec: &FirewallSpec) -> Vec<Msg> {
    let mut msgs = vec![
        edge(NFNL_MSG_BATCH_BEGIN),
        table(NFT_MSG_NEWTABLE, F_CREATE),
        table(NFT_MSG_DELTABLE, 0),
        table(NFT_MSG_NEWTABLE, F_CREATE),
    ];
    for chain in [Chain::Input, Chain::Forward, Chain::Output] {
        let mut m = nft(NFT_MSG_NEWCHAIN, F_CREATE);
        m.attr_str(1, TABLE); // NFTA_CHAIN_TABLE
        m.attr_str(3, chain.name()); // NFTA_CHAIN_NAME
        m.nest(4); // NFTA_CHAIN_HOOK
        m.attr_be32(1, chain.hook()); // NFTA_HOOK_HOOKNUM
        m.attr_be32(2, 0); // NFTA_HOOK_PRIORITY
        m.end();
        m.attr_be32(5, NF_ACCEPT); // NFTA_CHAIN_POLICY
        m.attr_str(7, "filter"); // NFTA_CHAIN_TYPE
        msgs.push(m);
    }
    for r in rules(spec) {
        msgs.push(encode_rule(&r));
    }
    msgs.push(edge(NFNL_MSG_BATCH_END));
    msgs
}

/// Octets du lot, numérotés à partir de `seq` (pour les tests de non-régression).
pub fn batch_bytes(spec: &FirewallSpec, seq: u32) -> Vec<u8> {
    batch(spec)
        .iter()
        .enumerate()
        .flat_map(|(i, m)| m.finish(seq + i as u32))
        .collect()
}

/// Remplace atomiquement la table `inet ruche`.
pub fn apply(spec: &FirewallSpec) -> Result<(), NetError> {
    send(&batch(spec), "application du pare-feu")
}

/// Vrai si la table `inet ruche` est en place. Un `nft flush ruleset` l'enlève
/// sans que Ruche en soit prévenu.
pub fn present() -> Result<bool, NetError> {
    let what = "lecture du pare-feu";
    let sock = Socket::open(NETLINK_NETFILTER).map_err(|e| NetError::netlink(what, e))?;
    match sock.transact(&[(1, &table(NFT_MSG_GETTABLE, 0))]) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(NetError::netlink(what, e)),
    }
}

/// Retire la table `inet ruche`. Sans effet si elle n'existe pas.
pub fn remove() -> Result<(), NetError> {
    // La créer d'abord évite une erreur si elle manque ; le lot est atomique.
    let msgs = [
        edge(NFNL_MSG_BATCH_BEGIN),
        table(NFT_MSG_NEWTABLE, F_CREATE),
        table(NFT_MSG_DELTABLE, 0),
        edge(NFNL_MSG_BATCH_END),
    ];
    send(&msgs, "retrait du pare-feu")
}

fn send(msgs: &[Msg], what: &str) -> Result<(), NetError> {
    let sock =
        Socket::open(NETLINK_NETFILTER).map_err(|e| NetError::netlink("socket nf_tables", e))?;
    let numbered: Vec<(u32, &Msg)> = msgs
        .iter()
        .enumerate()
        .map(|(i, m)| (i as u32 + 1, m))
        .collect();
    sock.transact(&numbered)
        .map_err(|e| NetError::netlink(what, e))
}

/// Ce qu'a fait [`Guard::ensure`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Check {
    /// Rien : les règles voulues sont en place.
    Kept,
    /// Règles posées : premières, ou changées.
    Applied,
    /// Règles effacées ou modifiées par un autre programme, remises.
    Restored,
}

/// La table telle que le noyau la rend : elle-même, ses chaînes, ses règles.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Installed {
    table: Vec<Vec<u8>>,
    chains: Vec<Vec<u8>>,
    rules: Vec<Vec<u8>>,
}

impl Installed {
    fn read() -> Result<Self, NetError> {
        let fail = |e| NetError::netlink("relecture du pare-feu", e);
        let sock = Socket::open(NETLINK_NETFILTER).map_err(fail)?;
        let list = |ty| {
            let mut m = nfgen(
                (NFNL_SUBSYS_NFTABLES << 8) | ty,
                F_REQUEST | F_DUMP,
                NFPROTO_INET,
                0,
            );
            m.attr_str(1, TABLE); // suivi pour les règles, ignoré sinon
            // N'importe quel programme qui change ses propres règles interrompt
            // la lecture : la reprendre, sans boucler sans fin.
            let mut left = 20;
            let all = loop {
                match sock.dump(&m) {
                    Err(e) if e.kind() == ErrorKind::Interrupted && left > 0 => left -= 1,
                    r => break r.map_err(fail)?,
                }
            };
            // L'en-tête nfgenmsg porte un numéro qui change avec n'importe
            // quelle table de la machine.
            let all = all.into_iter();
            let bodies = all.filter_map(|b| b.get(4..).map(<[u8]>::to_vec));
            Ok(bodies.filter(|b| of_ruche(b)).collect::<Vec<_>>())
        };
        Ok(Installed {
            table: list(NFT_MSG_GETTABLE)?,
            chains: list(NFT_MSG_GETCHAIN)?,
            rules: list(NFT_MSG_GETRULE)?,
        })
    }
}

/// Le premier attribut de type 1 est la table, pour les trois sortes d'objets.
fn of_ruche(mut attrs: &[u8]) -> bool {
    while let [a, b, c, d, ..] = *attrs {
        let len = usize::from(u16::from_ne_bytes([a, b]));
        if u16::from_ne_bytes([c, d]) == 1 {
            let name = attrs.get(4..len).unwrap_or_default();
            return name.strip_suffix(&[0]) == Some(TABLE.as_bytes());
        }
        attrs = attrs.get(len.next_multiple_of(4).max(4)..).unwrap_or(&[]);
    }
    false
}

/// Tient la table `inet ruche` conforme à ce qui est voulu.
#[derive(Debug, Default)]
pub struct Guard {
    applied: Option<(FirewallSpec, Installed)>,
}

impl Guard {
    /// Pose les règles si elles manquent, ont changé ou ont été touchées.
    pub fn ensure(&mut self, spec: &FirewallSpec) -> Result<Check, NetError> {
        let mut done = Check::Applied;
        if let Some((s, seen)) = &self.applied
            && s == spec
        {
            if Installed::read()? == *seen {
                return Ok(Check::Kept);
            }
            done = Check::Restored;
        }
        // En échec, tout est à refaire au prochain appel.
        self.applied = None;
        apply(spec)?;
        let now = Installed::read()?;
        // Effacées entre la pose et la relecture : ne pas prendre ce vide pour bon.
        if now.table.len() == 1 && now.chains.len() == 3 && now.rules.len() == rules(spec).len() {
            self.applied = Some((spec.clone(), now));
        }
        Ok(done)
    }
}
