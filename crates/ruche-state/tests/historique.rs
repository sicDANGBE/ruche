//! Dernières versions d'un service.

use std::path::Path;
use std::time::{Duration, SystemTime};

use ruche_config::{Object, ServiceSpec};
use ruche_state::{Bus, Command, Store, historique};

fn service(tag: u8) -> ServiceSpec {
    let t = format!(
        "api = \"ruche/v1\"\nkind = \"service\"\nname = \"web\"\nnamespace = \"a/x\"\n[image]\nref = \"r.test/a@sha256:{:064}\"\n[resources]\ncpu = \"1\"\nmemory = \"64Mi\"\n[probe]\ntcp = true\nport = 80\n",
        tag
    );
    match ruche_config::load(Path::new("t.toml"), &t).unwrap().object {
        Object::Service(s) => s,
        o => panic!("{o:?}"),
    }
}

fn at(s: u64) -> SystemTime {
    SystemTime::UNIX_EPOCH + Duration::from_secs(s)
}

/// Comme l'API : l'objet, puis son historique.
fn put(s: &mut Store, new: &ServiceSpec, by: &str, when: u64) {
    let blob = historique::noter(s, new, by, at(when));
    s.apply(Command::Put(Box::new(Object::Service(new.clone()))));
    if let Some((key, value)) = blob {
        s.apply(Command::PutBlob { key, value });
    }
}

fn numbers(s: &Store) -> Vec<u64> {
    let k = Object::Service(service(0)).key();
    historique::lire(s, &k).iter().map(|v| v.numero).collect()
}

#[test]
fn the_last_five_versions_are_kept_newest_first() {
    let mut s = Store::new(Bus::new(16));
    assert_eq!(numbers(&s), [0u64; 0]);
    for t in 1..=7 {
        put(&mut s, &service(t), "alice", u64::from(t));
        // Redéclaré à l'identique : rien de neuf.
        put(&mut s, &service(t), "bob", 100);
    }
    assert_eq!(numbers(&s), [7, 6, 5, 4, 3]);
    let v = historique::lire(&s, &Object::Service(service(0)).key());
    assert_eq!(v[1].service, service(6));
    assert_eq!(
        (v[1].par.as_deref(), v[1].quand),
        (Some("alice"), Some(at(6)))
    );
}

/// Un service d'avant l'historique, ou changé sans lui, n'est pas perdu.
#[test]
fn a_version_never_noted_is_found_again() {
    let mut s = Store::new(Bus::new(16));
    s.apply(Command::Put(Box::new(Object::Service(service(1)))));
    put(&mut s, &service(2), "alice", 5);
    let v = historique::lire(&s, &Object::Service(service(0)).key());
    assert_eq!(numbers(&s), [2, 1]);
    assert_eq!(
        (v[1].service.clone(), v[1].par.clone(), v[1].quand),
        (service(1), None, None)
    );
    s.apply(Command::Put(Box::new(Object::Service(service(3)))));
    put(&mut s, &service(4), "alice", 9);
    assert_eq!(numbers(&s), [4, 3, 2, 1]);
}

#[test]
fn a_deleted_service_has_no_history() {
    let mut s = Store::new(Bus::new(16));
    put(&mut s, &service(1), "alice", 1);
    let (key, value) = historique::oublier(&Object::Service(service(1)).key());
    s.apply(Command::PutBlob { key, value });
    assert_eq!(numbers(&s), [0u64; 0]);
}
