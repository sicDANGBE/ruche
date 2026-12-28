use std::collections::BTreeMap;
use std::str::FromStr;
use std::time::Duration;

use ruche_config::{
    EnvolSpec, HttpMode, ImageRef, Listen, NamespaceSpec, PolicySpec, PorteSpec, Probe,
    ProbeTiming, Resources, ServiceSpec, Target, TlsVersion,
};
use ruche_core::{Cpu, Memory, Name, NamespacePath};
use ruche_proxy::validate::{PorteContext, effective_domains, validate_envol, validate_porte};

fn name(s: &str) -> Name {
    Name::from_str(s).unwrap()
}
fn ns(s: &str) -> NamespacePath {
    NamespacePath::from_str(s).unwrap()
}

fn namespace(path: &str, domains: &[&str]) -> NamespaceSpec {
    let p = ns(path);
    NamespaceSpec {
        name: name(path.rsplit('/').next().unwrap()),
        parent: p.parent().unwrap_or_else(|| ns("plateforme")),
        path: p,
        registries: vec![],
        domains: domains.iter().map(|s| s.to_string()).collect(),
        tcp_port_quota: 1,
        trace: None,
        image_level: None,
    }
}

fn policy() -> PolicySpec {
    PolicySpec {
        name: name("socle"),
        namespace: ns("plateforme"),
        tls_min: TlsVersion::V1_2,
        hsts: true,
        rate_limit_per_ip: 100,
        tcp_sources: vec!["203.0.113.0/24".into()],
        debug: ruche_config::DebugPolicy::default(),
    }
}

fn service(namespace: &str, n: &str, port: u16) -> ServiceSpec {
    ServiceSpec {
        name: name(n),
        namespace: ns(namespace),
        image: ImageRef {
            reference: "acme/app@sha256:00".into(),
            registry: "docker.io".into(),
            repository: "acme/app".into(),
            digest: "sha256:00".into(),
        },
        resources: Resources {
            cpu: Cpu(100),
            memory: Memory(64 << 20),
        },
        probe: Probe::Tcp { port },
        probe_timing: ProbeTiming {
            interval: Duration::from_secs(10),
            ..ProbeTiming::default()
        },
        env: BTreeMap::new(),
        volumes: BTreeMap::new(),
        tmpfs: vec![],
        tmpfs_sizes: Default::default(),
        ports: vec![port],
        export: false,
        secret_files: BTreeMap::new(),
        trace: false,
        image_exceptions: vec![],
        command: None,
        args: None,
        load: None,
        genre: None,
        sauvegarde: None,
        node: None,
        ailleurs: false,
        configs: BTreeMap::new(),
        env_from: vec![],
        start: None,
        copies: 1,
        containers: BTreeMap::new(),
        config_files: BTreeMap::new(),
    }
}

fn https(namespace: &str, host: &str, http: HttpMode) -> PorteSpec {
    PorteSpec {
        name: name("web"),
        namespace: ns(namespace),
        listen: Listen::Https {
            host: host.into(),
            path: "/".into(),
            http,
        },
        target: Target {
            service: name("n8n"),
            port: 5678,
        },
    }
}

fn tls(namespace: &str, sources: &[&str]) -> PorteSpec {
    PorteSpec {
        name: name("pg"),
        namespace: ns(namespace),
        listen: Listen::Tls {
            host: "pg.example.org".into(),
            sources: sources.iter().map(|s| s.to_string()).collect(),
            client_cert: true,
        },
        target: Target {
            service: name("n8n"),
            port: 5678,
        },
    }
}

fn codes(r: Result<(), Vec<ruche_proxy::ProxyError>>) -> Vec<&'static str> {
    r.err()
        .unwrap_or_default()
        .iter()
        .map(|e| e.code())
        .collect()
}

fn cx<'a>(
    domains: &'a [String],
    policy: &'a PolicySpec,
    services: &'a [ServiceSpec],
    used: usize,
) -> PorteContext<'a> {
    PorteContext {
        domains,
        tcp_quota: 1,
        tls_portes_in_use: used,
        policy,
        services,
    }
}

#[test]
fn porte_outside_assigned_domain_refused() {
    let (p, svcs) = (policy(), [service("maison", "n8n", 5678)]);
    let d = vec!["example.org".to_string()];
    assert_eq!(
        codes(validate_porte(
            &https("maison", "n8n.example.org", HttpMode::Refuse),
            &cx(&d, &p, &svcs, 0)
        )),
        Vec::<&str>::new()
    );
    let e = validate_porte(
        &https("maison", "n8n.autre.org", HttpMode::Refuse),
        &cx(&d, &p, &svcs, 0),
    )
    .unwrap_err();
    assert_eq!(e[0].code(), "R0701");
    assert!(e[0].to_string().contains("n8n.autre.org"));
    // Un suffixe textuel n'est pas un sous-domaine.
    assert_eq!(
        codes(validate_porte(
            &https("maison", "evilexample.org", HttpMode::Refuse),
            &cx(&d, &p, &svcs, 0)
        )),
        vec!["R0701"]
    );
}

#[test]
fn porte_to_missing_service_refused() {
    let p = policy();
    let d = vec!["example.org".to_string()];
    let none: [ServiceSpec; 0] = [];
    assert_eq!(
        codes(validate_porte(
            &https("maison", "a.example.org", HttpMode::Refuse),
            &cx(&d, &p, &none, 0)
        )),
        vec!["R0702"]
    );
    let wrong_port = [service("maison", "n8n", 80)];
    assert_eq!(
        codes(validate_porte(
            &https("maison", "a.example.org", HttpMode::Refuse),
            &cx(&d, &p, &wrong_port, 0)
        )),
        vec!["R0702"]
    );
    let other_ns = [service("autre", "n8n", 5678)];
    assert_eq!(
        codes(validate_porte(
            &https("maison", "a.example.org", HttpMode::Refuse),
            &cx(&d, &p, &other_ns, 0)
        )),
        vec!["R0702"]
    );
}

#[test]
fn porte_ok_inherited_policy() {
    let parent = namespace("maison", &["example.org"]);
    let child = namespace("maison/auto", &[]);
    let d = effective_domains(&[&parent, &child]);
    assert_eq!(d, vec!["example.org".to_string()]);
    let (p, svcs) = (policy(), [service("maison/auto", "n8n", 5678)]);
    assert!(
        validate_porte(
            &https("maison/auto", "n8n.example.org", HttpMode::Redirect),
            &cx(&d, &p, &svcs, 0)
        )
        .is_ok()
    );
    // Un enfant ne peut pas s'attribuer un domaine que le parent n'a pas.
    let greedy = namespace("maison/auto", &["autre.org", "auto.example.org"]);
    assert_eq!(
        effective_domains(&[&parent, &greedy]),
        vec!["auto.example.org".to_string()]
    );
}

#[test]
fn clear_http_contradicts_hsts_policy() {
    let (p, svcs) = (policy(), [service("maison", "n8n", 5678)]);
    let d = vec!["example.org".to_string()];
    assert_eq!(
        codes(validate_porte(
            &https("maison", "a.example.org", HttpMode::Clear),
            &cx(&d, &p, &svcs, 0)
        )),
        vec!["R0703"]
    );
}

#[test]
fn tls_porte_sources_and_quota() {
    let (p, svcs) = (policy(), [service("maison", "n8n", 5678)]);
    let d = vec!["example.org".to_string()];
    assert!(validate_porte(&tls("maison", &["203.0.113.7/32"]), &cx(&d, &p, &svcs, 0)).is_ok());
    assert!(
        validate_porte(&tls("maison", &[]), &cx(&d, &p, &svcs, 0)).is_ok(),
        "sans sources : celles du socle"
    );
    assert_eq!(
        codes(validate_porte(
            &tls("maison", &["0.0.0.0/0"]),
            &cx(&d, &p, &svcs, 0)
        )),
        vec!["R0703"]
    );
    assert_eq!(
        codes(validate_porte(
            &tls("maison", &["pas-un-réseau"]),
            &cx(&d, &p, &svcs, 0)
        )),
        vec!["R0705"]
    );
    assert_eq!(
        codes(validate_porte(&tls("maison", &[]), &cx(&d, &p, &svcs, 1))),
        vec!["R0704"]
    );
    let mut open = policy();
    open.tcp_sources.clear();
    assert_eq!(
        codes(validate_porte(
            &tls("maison", &[]),
            &cx(&d, &open, &svcs, 0)
        )),
        vec!["R0703"]
    );
}

fn envol(namespace: &str, domains: &[&str], ports: &[u16]) -> EnvolSpec {
    EnvolSpec {
        name: name("sortie"),
        namespace: ns(namespace),
        domains: domains.iter().map(|s| s.to_string()).collect(),
        ports: ports.to_vec(),
    }
}

#[test]
fn envol_cannot_widen_parent() {
    let parent = envol("maison", &["api.openai.com", "*.googleapis.com"], &[443]);
    let parents = [&parent];
    assert!(
        validate_envol(
            &envol("maison/auto", &["api.openai.com"], &[443]),
            Some(&parents)
        )
        .is_ok()
    );
    assert!(
        validate_envol(
            &envol(
                "maison/auto",
                &["storage.googleapis.com", "*.x.googleapis.com"],
                &[443]
            ),
            Some(&parents)
        )
        .is_ok()
    );
    let wider = [
        envol("maison/auto", &["openai.com"], &[443]),
        envol("maison/auto", &["*.openai.com"], &[443]),
        envol("maison/auto", &["api.openai.com"], &[80]),
        envol("maison/auto", &["*.com"], &[443]),
    ];
    for e in &wider {
        let r = validate_envol(e, Some(&parents));
        assert_eq!(codes(r), vec!["R0710"], "{:?}", e.domains);
    }
    assert_eq!(
        codes(validate_envol(
            &envol("maison/auto", &["a.com"], &[443]),
            Some(&[])
        )),
        vec!["R0710"],
        "parent sans envol"
    );
    assert!(validate_envol(&envol("maison", &["a.com"], &[443]), None).is_ok());
    assert_eq!(
        codes(validate_envol(&envol("maison", &["A B"], &[0]), None)),
        vec!["R0705", "R0705"]
    );
}
