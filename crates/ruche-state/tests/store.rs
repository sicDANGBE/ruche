use std::path::Path;

use ruche_config::{Kind, Object, ObjectKey, load};
use ruche_state::{Applied, Bus, Command, Event, NamespaceFilter, Store, VolumeKey};

fn web(ns: &str, name: &str) -> Object {
    let src = format!(
        "api = \"ruche/v1\"\nkind = \"service\"\nname = \"{name}\"\nnamespace = \"{ns}\"\n[image]\nref = \"docker.io/x/y@sha256:{}\"\n[resources]\ncpu = \"1\"\nmemory = \"64Mi\"\n[probe]\ntcp = true\nport = 80\n",
        "0".repeat(64)
    );
    load(Path::new("t.toml"), &src).unwrap().object
}

#[tokio::test]
async fn put_then_get_increments_revision() {
    let mut s = Store::new(Bus::new(1024));
    assert_eq!(s.revision(), 0);
    let o = web("a/x", "web");
    assert_eq!(
        s.apply(Command::Put(Box::new(o.clone()))),
        Applied::Put { revision: 1 }
    );
    assert_eq!(
        s.apply(Command::Put(Box::new(web("a/x", "api")))),
        Applied::Put { revision: 2 }
    );
    let got = s.get(&o.key()).unwrap();
    assert_eq!(got.revision, 1);
    assert_eq!(got.value, o);
    assert_eq!(s.list(Kind::Service, None).len(), 2);
    assert_eq!(
        s.list(Kind::Service, Some(&"b/y".parse().unwrap())).len(),
        0
    );
}

#[tokio::test]
async fn delete_emits_event() {
    let bus = Bus::new(1024);
    let mut sub = bus.subscribe(NamespaceFilter::All);
    let mut s = Store::new(bus);
    let o = web("a/x", "web");
    s.apply(Command::Put(Box::new(o.clone())));
    assert_eq!(
        s.apply(Command::Delete(o.key())),
        Applied::Deleted { revision: 2 }
    );
    assert_eq!(s.apply(Command::Delete(o.key())), Applied::NotFound);
    assert_eq!(
        sub.recv().await,
        Event::Changed {
            key: o.key(),
            revision: 1
        }
    );
    assert_eq!(
        sub.recv().await,
        Event::Deleted {
            key: o.key(),
            revision: 2
        }
    );
}

#[tokio::test]
async fn filter_hides_other_namespaces() {
    let bus = Bus::new(1024);
    let mut sub = bus.subscribe(NamespaceFilter::Within("a/x".parse().unwrap()));
    let mut s = Store::new(bus);
    s.apply(Command::Put(Box::new(web("b/y", "web"))));
    let mine = web("a/x", "web");
    s.apply(Command::Put(Box::new(mine.clone())));
    assert_eq!(
        sub.recv().await,
        Event::Changed {
            key: mine.key(),
            revision: 2
        }
    );
}

#[tokio::test]
async fn slow_subscriber_gets_resync() {
    let bus = Bus::new(1024);
    let mut sub = bus.subscribe(NamespaceFilter::All);
    let mut s = Store::new(bus);
    for i in 0..1100 {
        s.apply(Command::Put(Box::new(web("a/x", &format!("s{i}")))));
    }
    assert_eq!(sub.recv().await, Event::Resync);
}

#[tokio::test]
async fn fence_is_monotonic() {
    let mut s = Store::new(Bus::new(16));
    let v = VolumeKey {
        namespace: "a/x".parse().unwrap(),
        service: "pg".parse().unwrap(),
        volume: "data".parse().unwrap(),
    };
    assert_eq!(s.fence(&v), 0);
    assert_eq!(
        s.apply(Command::BumpFence { volume: v.clone() }),
        Applied::Fence { epoch: 1 }
    );
    assert_eq!(
        s.apply(Command::BumpFence { volume: v.clone() }),
        Applied::Fence { epoch: 2 }
    );
    assert_eq!(s.fence(&v), 2);
}

#[tokio::test]
async fn object_key_roundtrips_postcard() {
    let o = web("a/x", "web");
    let bytes = postcard::to_stdvec(&Command::Put(Box::new(o.clone()))).unwrap();
    let back: Command = postcard::from_bytes(&bytes).unwrap();
    assert_eq!(back, Command::Put(Box::new(o)));
    let _ = ObjectKey {
        kind: Kind::Service,
        namespace: "a".parse().unwrap(),
        name: "n".parse().unwrap(),
    };
}

/// Un objet écrit par une version qui ne connaissait pas un champ ajouté
/// depuis (ici `tmpfs`) se relit : les objets sont stockés en JSON.
#[test]
fn object_written_before_new_field_still_decodes() {
    #[derive(serde::Serialize)]
    enum OldCommand {
        Put(Vec<u8>),
    }
    let mut v = serde_json::to_value(web("a/x", "web")).unwrap();
    v["Service"]
        .as_object_mut()
        .unwrap()
        .remove("tmpfs")
        .unwrap();
    let old = postcard::to_stdvec(&OldCommand::Put(serde_json::to_vec(&v).unwrap())).unwrap();
    let cmd: Command = postcard::from_bytes(&old).unwrap();
    assert_eq!(cmd, Command::Put(Box::new(web("a/x", "web"))));
    // Et dans l'autre sens, un aller-retour garde l'objet.
    let back: Command = postcard::from_bytes(&postcard::to_stdvec(&cmd).unwrap()).unwrap();
    assert_eq!(back, cmd);
}

#[test]
fn snapshot_roundtrips_objects() {
    let mut s = Store::new(Bus::new(16));
    s.apply(Command::Put(Box::new(web("a/x", "web"))));
    let snap = s.snapshot();
    let bytes = postcard::to_stdvec(&snap).unwrap();
    let back: ruche_state::Snapshot = postcard::from_bytes(&bytes).unwrap();
    assert_eq!(back, snap);
}

/// L'arrêt demandé survit à une nouvelle déclaration et aux instantanés, pas
/// à la suppression : un service recréé sous le même nom démarre.
#[tokio::test]
async fn stop_outlives_apply_but_not_delete() {
    let mut s = Store::new(Bus::new(1024));
    let o = web("a/x", "web");
    let (ns, name) = ("a/x".parse().unwrap(), "web".parse().unwrap());
    let put = || Command::Put(Box::new(o.clone()));
    s.apply(put());
    assert_eq!(s.stopped(&ns, &name), None);
    s.apply(Command::stop(&ns, &name, "alice"));
    assert_eq!(s.stopped(&ns, &name), Some("alice"));
    s.apply(put());
    assert_eq!(s.stopped(&ns, &name), Some("alice"));
    let mut copy = Store::new(Bus::new(1024));
    copy.restore(s.snapshot());
    assert_eq!(copy.stopped(&ns, &name), Some("alice"));
    copy.apply(Command::start(&ns, &name));
    assert_eq!(copy.stopped(&ns, &name), None);

    s.apply(Command::Delete(o.key()));
    // Arrêt arrivé en même temps que la suppression.
    s.apply(Command::stop(&ns, &name, "alice"));
    s.apply(put());
    assert_eq!(s.stopped(&ns, &name), None);
}
