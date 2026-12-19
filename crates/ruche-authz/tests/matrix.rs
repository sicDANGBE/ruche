use std::path::Path;

use ruche_authz::{
    Decision, Identity, Role, RoleBinding, Verb, authorize, can_reach, effective_registries,
};
use ruche_config::{Kind, NamespaceSpec, Object, ServiceSpec, load};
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
        roles: vec![],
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

#[test]
fn matrix_row_workloads() {
    for k in [Kind::Service, Kind::Porte, Kind::Envol, Kind::Secret] {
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
