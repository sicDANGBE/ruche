use std::path::Path;

use ruche_authz::{
    Decision, Grant, Identity, Right, Role, RoleBinding, Verb, authorize, can_reach,
    effective_level, effective_registries, may_debug, may_grant,
};
use ruche_config::{DroitSpec, Kind, Level, NamespaceSpec, Object, RightName, ServiceSpec, load};
use ruche_core::NamespacePath;

fn ns(s: &str) -> NamespacePath {
    s.parse().unwrap()
}

fn id(role: Role, scope: &str) -> Identity {
    Identity {
        name: "t".into(),
        roles: vec![RoleBinding {
            role,
            scope: ns(scope),
        }],
        ..Identity::default()
    }
}

fn droit(scope: &str, rights: &[RightName]) -> DroitSpec {
    DroitSpec {
        name: "d".parse().unwrap(),
        namespace: ns(scope),
        person: "alice".parse().unwrap(),
        rights: rights.to_vec(),
        granted_by: None,
        granted_at: None,
    }
}

fn debugger(right: Right, scope: &str) -> Identity {
    Identity {
        name: "alice".into(),
        person: Some("alice".parse().unwrap()),
        grants: vec![Grant {
            right,
            scope: ns(scope),
            by: "bob".into(),
            at: std::time::SystemTime::UNIX_EPOCH,
        }],
        ..Identity::default()
    }
}

fn allowed(i: &Identity, v: Verb, k: Kind, n: &str) -> bool {
    authorize(i, v, k, &ns(n)) == Decision::Allow
}

fn service(namespace: &str, export: bool) -> ServiceSpec {
    let src = format!(
        "api = \"ruche/v1\"\nkind = \"service\"\nname = \"mq\"\nnamespace = \"{namespace}\"\nexport = {export}\n[image]\nref = \"docker.io/x/y@sha256:{}\"\n[resources]\ncpu = \"1\"\nmemory = \"64Mi\"\n[probe]\ntcp = true\nport = 5672\n",
        "0".repeat(64)
    );
    match load(Path::new("s.toml"), &src).unwrap().object {
        Object::Service(s) => s,
        _ => unreachable!(),
    }
}

#[test]
fn image_level_is_the_strictest_of_the_chain() {
    let ns = |parent: &str, l: Option<Level>| NamespaceSpec {
        image_level: l,
        ..namespace("a", parent, &[])
    };
    let (c, d) = (Some(Level::Compat), Some(Level::Durci));
    for (top, child, expected) in [
        // Un namespace du jalon 1 n'a pas de niveau.
        (None, None, Level::Compat),
        (d, None, Level::Durci),
        (d, c, Level::Durci),
        (c, d, Level::Durci),
        (None, d, Level::Durci),
        (c, None, Level::Compat),
    ] {
        let chain = [ns("plateforme", top), ns("b", child)];
        let refs: Vec<_> = chain.iter().collect();
        assert_eq!(effective_level(&refs), expected, "{top:?} {child:?}");
    }
}

fn namespace(name: &str, parent: &str, registries: &[&str]) -> NamespaceSpec {
    let list = registries
        .iter()
        .map(|r| format!("\"{r}\""))
        .collect::<Vec<_>>()
        .join(", ");
    let src = format!(
        "api = \"ruche/v1\"\nkind = \"namespace\"\nname = \"{name}\"\nnamespace = \"{parent}\"\nregistres = [{list}]\n"
    );
    match load(Path::new("n.toml"), &src).unwrap().object {
        Object::Namespace(n) => n,
        _ => unreachable!(),
    }
}

#[test]
fn default_is_deny() {
    let nobody = Identity {
        name: "x".into(),
        ..Identity::default()
    };
    for k in Kind::ALL {
        assert!(!allowed(&nobody, Verb::Read, k, "a/x"));
        assert!(!allowed(&nobody, Verb::Write, k, "a/x"));
    }
}

#[test]
fn matrix_row_create_level2_namespace() {
    assert!(allowed(
        &id(Role::PlatformAdmin, "plateforme"),
        Verb::Write,
        Kind::Namespace,
        "plateforme"
    ));
    assert!(!allowed(
        &id(Role::ProjectAdmin, "a"),
        Verb::Write,
        Kind::Namespace,
        "plateforme"
    ));
    assert!(!allowed(
        &id(Role::Member, "a/x"),
        Verb::Write,
        Kind::Namespace,
        "plateforme"
    ));
}

#[test]
fn matrix_row_create_project() {
    assert!(allowed(
        &id(Role::PlatformAdmin, "plateforme"),
        Verb::Write,
        Kind::Namespace,
        "a"
    ));
    assert!(allowed(
        &id(Role::ProjectAdmin, "a"),
        Verb::Write,
        Kind::Namespace,
        "a"
    ));
    assert!(!allowed(
        &id(Role::ProjectAdmin, "b"),
        Verb::Write,
        Kind::Namespace,
        "a"
    ));
    assert!(!allowed(
        &id(Role::Member, "a/x"),
        Verb::Write,
        Kind::Namespace,
        "a"
    ));
}

#[test]
fn matrix_row_policy() {
    assert!(allowed(
        &id(Role::PlatformAdmin, "plateforme"),
        Verb::Write,
        Kind::Policy,
        "plateforme"
    ));
    assert!(!allowed(
        &id(Role::ProjectAdmin, "a"),
        Verb::Write,
        Kind::Policy,
        "plateforme"
    ));
    assert!(!allowed(
        &id(Role::ProjectAdmin, "a"),
        Verb::Write,
        Kind::Policy,
        "a"
    ));
}

/// Un dépôt donne des droits sur les namespaces qu'il nomme.
#[test]
fn matrix_row_git_repositories() {
    let k = Kind::Depot;
    let admin = id(Role::PlatformAdmin, "plateforme");
    assert!(allowed(&admin, Verb::Write, k, "plateforme"));
    for ns in ["plateforme", "a", "a/x"] {
        assert!(!allowed(&id(Role::ProjectAdmin, "a"), Verb::Write, k, ns));
        assert!(!allowed(&id(Role::Member, "a"), Verb::Write, k, ns));
        assert!(!allowed(&id(Role::Member, "a"), Verb::Delete, k, ns));
    }
}

#[test]
fn matrix_row_disks() {
    let ecrire = |i: &Identity, v: Verb, ns: &str| allowed(i, v, Kind::Disque, ns);
    for v in [Verb::Write, Verb::Delete] {
        let p = id(Role::PlatformAdmin, "plateforme");
        assert!(ecrire(&p, v, "plateforme"));
        for i in [id(Role::ProjectAdmin, "a"), id(Role::Member, "a/x")] {
            for ns in ["plateforme", "a", "a/x"] {
                assert!(!ecrire(&i, v, ns), "{ns}");
            }
        }
    }
}

#[test]
fn matrix_row_workloads() {
    for k in [
        Kind::Service,
        Kind::Porte,
        Kind::Envol,
        Kind::Secret,
        Kind::Config,
    ] {
        assert!(allowed(
            &id(Role::PlatformAdmin, "plateforme"),
            Verb::Write,
            k,
            "a/x"
        ));
        assert!(allowed(&id(Role::ProjectAdmin, "a"), Verb::Write, k, "a"));
        assert!(allowed(&id(Role::ProjectAdmin, "a"), Verb::Write, k, "a/x"));
        assert!(allowed(&id(Role::Member, "a/x"), Verb::Write, k, "a/x"));
        assert!(allowed(&id(Role::Member, "a/x"), Verb::Delete, k, "a/x"));
        assert!(!allowed(&id(Role::Member, "a/x"), Verb::Write, k, "a/y"));
        assert!(!allowed(&id(Role::Member, "a/x"), Verb::Write, k, "a"));
        assert!(!allowed(
            &id(Role::ProjectAdmin, "a"),
            Verb::Write,
            k,
            "b/x"
        ));
    }
}

#[test]
fn secret_values_never_readable() {
    for i in [
        id(Role::PlatformAdmin, "plateforme"),
        id(Role::ProjectAdmin, "a"),
        id(Role::Member, "a/x"),
    ] {
        assert!(!allowed(&i, Verb::ReadSecretValue, Kind::Secret, "a/x"));
    }
}

#[test]
fn matrix_row_export() {
    assert!(allowed(
        &id(Role::ProjectAdmin, "a"),
        Verb::Export,
        Kind::Service,
        "a"
    ));
    assert!(allowed(
        &id(Role::PlatformAdmin, "plateforme"),
        Verb::Export,
        Kind::Service,
        "a"
    ));
    assert!(!allowed(
        &id(Role::Member, "a/x"),
        Verb::Export,
        Kind::Service,
        "a/x"
    ));
    // un service de projet n'a pas d'enfants à qui s'exporter
    assert!(!allowed(
        &id(Role::ProjectAdmin, "a"),
        Verb::Export,
        Kind::Service,
        "a/x"
    ));
}

#[test]
fn deny_explains_why() {
    let Decision::Deny(reason) = authorize(
        &id(Role::Member, "a/x"),
        Verb::Write,
        Kind::Service,
        &ns("a/y"),
    ) else {
        panic!()
    };
    assert!(reason.contains("a/y"), "{reason}");
}

#[test]
fn sibling_projects_cannot_reach() {
    assert!(can_reach(&ns("a/x"), &service("a/x", false)));
    assert!(!can_reach(&ns("a/y"), &service("a/x", true)));
}

#[test]
fn exported_parent_service_reachable() {
    assert!(can_reach(&ns("a/x"), &service("a", true)));
    assert!(!can_reach(&ns("a/x"), &service("a", false)));
    assert!(!can_reach(&ns("b/x"), &service("a", true)));
}

#[test]
fn child_cannot_widen_registries() {
    let parent = namespace("a", "plateforme", &["docker.io", "ghcr.io"]);
    let child = namespace("x", "a", &["ghcr.io", "quay.io"]);
    assert_eq!(
        effective_registries(&[&parent, &child]),
        vec!["ghcr.io".to_string()]
    );
    let inherit = namespace("y", "a", &[]);
    assert_eq!(
        effective_registries(&[&parent, &inherit]),
        vec!["docker.io".to_string(), "ghcr.io".to_string()]
    );
    assert!(effective_registries(&[]).is_empty());
}

#[test]
fn member_cannot_grant() {
    let m = id(Role::Member, "a/x");
    for r in [RightName::Membre, RightName::Debug, RightName::DebugTracer] {
        assert_ne!(may_grant(&m, &droit("a/x", &[r])), Decision::Allow);
    }
    assert!(!allowed(&m, Verb::Write, Kind::Droit, "a/x"));
    assert!(!allowed(&m, Verb::Delete, Kind::Droit, "a/x"));
}

#[test]
fn project_admin_grants_debug_in_own_scope_only() {
    let a = id(Role::ProjectAdmin, "a");
    let d = [RightName::Membre, RightName::Debug, RightName::DebugTracer];
    assert_eq!(may_grant(&a, &droit("a", &d)), Decision::Allow);
    assert_eq!(may_grant(&a, &droit("a/x", &d)), Decision::Allow);
    for other in ["b", "b/x", "plateforme"] {
        assert_ne!(may_grant(&a, &droit(other, &d)), Decision::Allow, "{other}");
    }
}

#[test]
fn only_platform_admin_grants_admin() {
    let d = droit("a", &[RightName::Debug, RightName::Admin]);
    assert_ne!(may_grant(&id(Role::ProjectAdmin, "a"), &d), Decision::Allow);
    let p = id(Role::PlatformAdmin, "plateforme");
    assert_eq!(may_grant(&p, &d), Decision::Allow);
}

#[test]
fn platform_admin_has_debug_but_not_tracer() {
    let p = id(Role::PlatformAdmin, "plateforme");
    assert_eq!(may_debug(&p, Right::Debug, &ns("a/x")), Ok(None));
    let e = may_debug(&p, Right::DebugTracer, &ns("a/x")).unwrap_err();
    assert!(e.contains("debug-tracer"), "{e}");
    let a = id(Role::ProjectAdmin, "a");
    assert!(
        may_debug(&a, Right::Debug, &ns("a/x")).is_err(),
        "à accorder"
    );
}

#[test]
fn tracer_implies_debug() {
    let t = debugger(Right::DebugTracer, "a/x");
    assert!(matches!(
        may_debug(&t, Right::Debug, &ns("a/x")),
        Ok(Some(_))
    ));
    let g = may_debug(&t, Right::DebugTracer, &ns("a/x"))
        .unwrap()
        .unwrap();
    assert_eq!(g.by, "bob");
    let d = debugger(Right::Debug, "a/x");
    assert!(may_debug(&d, Right::DebugTracer, &ns("a/x")).is_err());
}

#[test]
fn right_applies_to_child_projects() {
    let d = debugger(Right::Debug, "a");
    for (n, ok) in [("a", true), ("a/x", true), ("ab", false), ("b/x", false)] {
        assert_eq!(may_debug(&d, Right::Debug, &ns(n)).is_ok(), ok, "{n}");
    }
    let d = debugger(Right::Debug, "plateforme");
    assert!(may_debug(&d, Right::Debug, &ns("b/x")).is_ok());
    let d = debugger(Right::Debug, "a/x");
    assert!(may_debug(&d, Right::Debug, &ns("a")).is_err());
    let m = id(Role::Member, "a");
    assert!(allowed(&m, Verb::Write, Kind::Service, "a/x"));
    assert!(!allowed(&m, Verb::Write, Kind::Service, "b/x"));
    assert!(!allowed(&m, Verb::Write, Kind::Namespace, "a"));
}
