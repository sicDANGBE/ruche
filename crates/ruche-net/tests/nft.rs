use ruche_net::nft::{self, Chain, FirewallSpec, Match, Verdict, rules};

fn spec(open: &[u16]) -> FirewallSpec {
    FirewallSpec {
        bridge_prefix: "rb-".into(),
        bridges: vec![],
        bridge_tcp_ports: vec![3128],
        daemon_uid: 0,
        range: (30000, 30299),
        open_ports: open.to_vec(),
    }
}

fn text(s: &FirewallSpec, chain: Chain) -> Vec<String> {
    rules(s)
        .iter()
        .filter(|r| r.chain == chain)
        .map(|r| r.render())
        .collect()
}

#[test]
fn range_closed_by_default() {
    let r = rules(&spec(&[]));
    let accepts_in_range = r.iter().any(|r| {
        r.verdict == Verdict::Accept
            && r.matches
                .iter()
                .any(|m| matches!(m, Match::Dport(_, p) if (30000..=30299).contains(p)))
    });
    assert!(!accepts_in_range, "aucun port de la plage sans attribution");
    let input = text(&spec(&[]), Chain::Input);
    assert!(
        input.contains(&"tcp dport 30000-30299 drop".to_string()),
        "{input:?}"
    );
    assert!(input.contains(&"udp dport 30000-30299 drop".to_string()));
}

#[test]
fn assigned_port_opened_before_range_drop() {
    let input = text(&spec(&[30010, 30010, 22]), Chain::Input);
    let open = input
        .iter()
        .position(|l| l == "tcp dport 30010 accept")
        .expect("30010 ouvert");
    let drop = input
        .iter()
        .position(|l| l == "tcp dport 30000-30299 drop")
        .unwrap();
    assert!(open < drop);
    assert_eq!(
        input.iter().filter(|l| l.contains("30010")).count(),
        1,
        "sans doublon"
    );
    assert!(
        !input.iter().any(|l| l.contains("dport 22")),
        "hors plage : pas géré ici"
    );
}

#[test]
fn containers_reach_only_dns_and_proxy_on_host() {
    let input = text(&spec(&[]), Chain::Input);
    assert_eq!(
        input[..5],
        [
            "iifname \"rb-*\" ct state established,related accept",
            "iifname \"rb-*\" udp dport 53 accept",
            "iifname \"rb-*\" tcp dport 53 accept",
            "iifname \"rb-*\" tcp dport 3128 accept",
            "iifname \"rb-*\" drop",
        ]
    );
    assert_eq!(
        text(&spec(&[]), Chain::Forward),
        ["iifname \"rb-*\" drop", "oifname \"rb-*\" drop"]
    );
}

#[test]
fn a_bridge_reaches_itself_and_nothing_else() {
    let mut s = spec(&[]);
    s.bridges = vec!["rb-aaaaaaaa".into(), "rb-bbbbbbbb".into()];
    assert_eq!(
        text(&s, Chain::Forward),
        [
            "iifname \"rb-aaaaaaaa\" oifname \"rb-aaaaaaaa\" accept",
            "iifname \"rb-bbbbbbbb\" oifname \"rb-bbbbbbbb\" accept",
            "iifname \"rb-*\" drop",
            "oifname \"rb-*\" drop"
        ]
    );
}

#[test]
fn host_reaches_containers_only_from_the_daemon_account() {
    let mut s = spec(&[]);
    s.daemon_uid = 990;
    assert_eq!(
        text(&s, Chain::Output),
        [
            "oifname \"rb-*\" ct state established,related accept",
            "oifname \"rb-*\" meta skuid 990 accept",
            "oifname \"rb-*\" drop",
        ]
    );
}

#[test]
fn nft_messages_golden() {
    let bytes = nft::batch_bytes(&spec(&[30010]), 1);
    let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    let golden = include_str!("golden/ruleset.hex").trim();
    assert_eq!(
        hex, golden,
        "encodage modifié : revérifier avec `nft list table inet ruche` dans la VM puis régénérer"
    );
}

/// Applique le lot puis relit la table avec l'outil `nft` officiel.
#[test]
#[ignore = "root + nf_tables : lancé dans la VM (RUCHE_IT=1)"]
fn applied_ruleset_matches_nft_listing() {
    let mut s = spec(&[30010]);
    s.bridges = vec!["rb-aaaaaaaa".into()];
    nft::apply(&s).unwrap();
    nft::apply(&s).unwrap(); // idempotent : la table est remplacée
    let out = std::process::Command::new("nft")
        .args(["list", "table", "inet", "ruche"])
        .output()
        .unwrap();
    let listing = String::from_utf8(out.stdout).unwrap();
    for r in rules(&s) {
        assert!(
            listing.contains(&r.render()),
            "absent : {}\n{listing}",
            r.render()
        );
    }
    assert!(
        listing.contains("type filter hook input priority filter; policy accept;"),
        "{listing}"
    );
    assert!(
        listing.contains("type filter hook forward priority filter; policy accept;"),
        "{listing}"
    );
    assert!(
        listing.contains("type filter hook output priority filter; policy accept;"),
        "{listing}"
    );
}
