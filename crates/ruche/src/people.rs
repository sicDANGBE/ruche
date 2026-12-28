//! Qui appelle l'API : uid Unix, personne déclarée, droits accordés.

use std::time::SystemTime;

use ruche_authz::{Distance, Grant, Identity, Right, Role, RoleBinding};
use ruche_config::{Kind, Object, PersonneSpec, RightName};
use ruche_core::CleAdmin;
use ruche_state::{Placement, Store};

use crate::keyring::PLATFORM;

fn person(store: &Store, matches: impl Fn(&PersonneSpec) -> bool) -> Option<PersonneSpec> {
    store
        .list(Kind::Personne, None)
        .into_iter()
        .find_map(|v| match &v.value {
            Object::Personne(p) if matches(p) => Some(p.clone()),
            _ => None,
        })
}

/// Identité d'un appelant de la socket locale, lue dans l'état à chaque
/// requête. Sont toujours administrateurs de la plateforme root et l'uid qui
/// fait tourner le démon : ils lisent déjà le dossier de données. Les autres
/// comptes n'ont que les droits de la `personne` qui porte leur uid.
///
/// Une fiche parle d'un compte d'une seule machine : ailleurs dans le cluster,
/// le même uid est quelqu'un d'autre.
pub fn identity(store: &Store, uid: u32, own_uid: u32, place: &Placement) -> Identity {
    let person =
        person(store, |p| p.uid == Some(uid) && place.ici(p.node.as_ref())).map(|p| p.name);
    let mut id = Identity {
        name: person
            .as_ref()
            .map_or_else(|| format!("uid:{uid}"), ToString::to_string),
        person,
        uid: Some(uid),
        ..Identity::default()
    };
    if uid == 0 || uid == own_uid {
        id.roles.push(RoleBinding {
            role: Role::PlatformAdmin,
            scope: PLATFORM.parse().expect("nom valide"),
        });
    }
    with_rights(store, id)
}

/// Identité d'un appelant à distance, lue dans l'état à chaque requête : la
/// `personne` qui a déclaré cette clé, avec ses droits et rien de plus. Clé
/// retirée : plus aucun droit.
pub fn remote_identity(store: &Store, cle: &CleAdmin, adresse: &str) -> Identity {
    let person = person(store, |p| p.cles.contains(cle));
    let robot = person.as_ref().is_some_and(|p| p.robot);
    let person = person.map(|p| p.name);
    let id = Identity {
        name: person
            .as_ref()
            .map_or_else(|| format!("clé:{}", cle.empreinte()), ToString::to_string),
        person,
        robot,
        distance: Some(Distance {
            cle: cle.empreinte(),
            adresse: adresse.to_owned(),
        }),
        ..Identity::default()
    };
    with_rights(store, id)
}

/// Ajoute les droits accordés à la personne.
fn with_rights(store: &Store, mut id: Identity) -> Identity {
    let Some(person) = id.person.clone() else {
        return id;
    };
    for v in store.list(Kind::Droit, None) {
        let Object::Droit(d) = &v.value else { continue };
        if d.person != person {
            continue;
        }
        for r in &d.rights {
            // Refusé dès l'écriture (R1106) ; ici aussi, quoi que dise l'état.
            if id.robot && *r != RightName::Membre {
                continue;
            }
            let role = match r {
                RightName::Membre => Some(Role::Member),
                RightName::Admin if d.namespace.is_platform() => Some(Role::PlatformAdmin),
                RightName::Admin => Some(Role::ProjectAdmin),
                RightName::Debug | RightName::DebugTracer => None,
            };
            match role {
                Some(role) => id.roles.push(RoleBinding {
                    role,
                    scope: d.namespace.clone(),
                }),
                None => id.grants.push(Grant {
                    right: if *r == RightName::Debug {
                        Right::Debug
                    } else {
                        Right::DebugTracer
                    },
                    scope: d.namespace.clone(),
                    by: d.granted_by.clone().unwrap_or_default(),
                    at: d.granted_at.unwrap_or(SystemTime::UNIX_EPOCH),
                }),
            }
        }
    }
    id
}

#[cfg(test)]
mod tests {
    use super::*;
    use ruche_authz::may_debug;
    use ruche_config::ObjectKey;
    use ruche_state::{Bus, Command};

    fn put(s: &mut Store, toml: &str) {
        let o = ruche_config::load(std::path::Path::new("t"), toml)
            .unwrap()
            .object;
        s.apply(Command::Put(Box::new(o)));
    }

    const ALICE: &str = "api = \"ruche/v1\"\nkind = \"personne\"\nname = \"alice\"\nnamespace = \"plateforme\"\nuid = 1001\n";

    fn droit(ns: &str, rights: &str) -> String {
        format!(
            "api = \"ruche/v1\"\nkind = \"droit\"\nname = \"d\"\nnamespace = \"{ns}\"\npersonne = \"alice\"\ndroits = [{rights}]\n"
        )
    }

    #[test]
    fn root_and_daemon_owner_are_platform_admins_others_are_not() {
        let s = Store::new(Bus::new(4));
        for (uid, own, admin) in [
            (0, 0, true),
            (0, 1001, true),
            (1001, 1001, true),
            (1002, 1001, false),
            (1001, 0, false),
        ] {
            let id = identity(&s, uid, own, &Placement::Seule);
            assert_eq!(id.name, format!("uid:{uid}"));
            assert_eq!(!id.roles.is_empty(), admin, "uid {uid}, démon {own}");
        }
    }

    #[test]
    fn unknown_uid_has_no_rights() {
        let mut s = Store::new(Bus::new(4));
        put(&mut s, ALICE);
        put(&mut s, &droit("a", "\"admin\", \"debug\""));
        let id = identity(&s, 1002, 0, &Placement::Seule);
        assert_eq!(id.person, None);
        assert!(id.roles.is_empty() && id.grants.is_empty());
    }

    #[test]
    fn rights_of_another_person_do_not_leak() {
        let mut s = Store::new(Bus::new(4));
        put(&mut s, ALICE);
        put(
            &mut s,
            &ALICE.replace("alice", "bob").replace("1001", "1002"),
        );
        put(&mut s, &droit("a", "\"admin\", \"debug\""));
        let id = identity(&s, 1002, 0, &Placement::Seule);
        assert_eq!(id.name, "bob");
        assert!(id.roles.is_empty() && id.grants.is_empty());
    }

    #[test]
    fn same_uid_on_two_machines_is_two_people() {
        let mut s = Store::new(Bus::new(4));
        put(&mut s, ALICE);
        put(
            &mut s,
            &ALICE
                .replace("alice", "bob")
                .replace("uid", "node = \"pc\"\nuid"),
        );
        let cle = |b| ruche_lien::ClePublique::depuis([b; 32]);
        let mut registre = ruche_state::Registre::nouveau("dsm01".parse().unwrap(), cle(1), vec![]);
        let confiance = ruche_lien::Role::Confiance;
        registre.ajouter("pc".parse().unwrap(), cle(2), confiance, vec![]);
        registre.ajouter("vps".parse().unwrap(), cle(3), confiance, vec![]);
        let nom = |moi| {
            let registre = registre.clone();
            identity(&s, 1001, 0, &Placement::Cluster { moi, registre }).name
        };
        assert_eq!([nom(1), nom(2), nom(3)], ["alice", "bob", "uid:1001"]);
        assert_eq!(identity(&s, 1001, 0, &Placement::Inconnu).person, None);
    }

    #[test]
    fn person_gets_granted_rights_with_their_origin() {
        let mut s = Store::new(Bus::new(4));
        put(&mut s, ALICE);
        put(&mut s, &droit("a/x", "\"membre\", \"debug-tracer\""));
        let id = identity(&s, 1001, 0, &Placement::Seule);
        assert_eq!(id.name, "alice");
        assert_eq!(id.roles.len(), 1);
        assert_eq!(id.roles[0].role, Role::Member);
        assert!(may_debug(&id, Right::DebugTracer, &"a/x".parse().unwrap()).is_ok());
    }

    #[test]
    fn deleting_person_removes_access_at_next_request() {
        let mut s = Store::new(Bus::new(4));
        put(&mut s, ALICE);
        put(&mut s, &droit("a", "\"debug\""));
        assert_eq!(identity(&s, 1001, 0, &Placement::Seule).grants.len(), 1);
        s.apply(Command::Delete(ObjectKey {
            kind: Kind::Personne,
            namespace: "plateforme".parse().unwrap(),
            name: "alice".parse().unwrap(),
        }));
        let id = identity(&s, 1001, 0, &Placement::Seule);
        assert!(id.grants.is_empty() && id.person.is_none());
    }

    #[test]
    fn a_robot_never_has_more_than_member() {
        let mut s = Store::new(Bus::new(4));
        let cle = CleAdmin::depuis([1; 32]);
        let robot = ALICE.replace("uid = 1001", &format!("robot = true\ncles = [\"{cle}\"]"));
        put(&mut s, &robot);
        put(&mut s, &droit("a", "\"admin\", \"membre\", \"debug\""));
        let id = remote_identity(&s, &cle, "203.0.113.9");
        assert!(id.robot && id.grants.is_empty());
        let roles: Vec<Role> = id.roles.iter().map(|r| r.role).collect();
        assert_eq!(roles, [Role::Member]);
    }

    #[test]
    fn a_key_gives_its_owners_rights_and_never_root() {
        let mut s = Store::new(Bus::new(4));
        let (cle, autre) = (CleAdmin::depuis([1; 32]), CleAdmin::depuis([2; 32]));
        let ip = "192.168.1.9";
        put(&mut s, &format!("{ALICE}cles = [\"{cle}\"]\n"));
        put(&mut s, &droit("a", "\"debug\""));
        let id = remote_identity(&s, &cle, ip);
        assert_eq!(
            (id.name.as_str(), id.uid, id.grants.len()),
            ("alice", None, 1)
        );
        assert!(id.roles.is_empty());
        assert_eq!(id.distance.unwrap().cle, cle.empreinte());
        // Clé inconnue : aucun droit, et aucun compte par défaut.
        let id = remote_identity(&s, &autre, ip);
        assert!(id.person.is_none() && id.roles.is_empty() && id.grants.is_empty());
        // Clé retirée : à la demande suivante.
        put(&mut s, ALICE);
        assert!(remote_identity(&s, &cle, ip).person.is_none());
    }
}
