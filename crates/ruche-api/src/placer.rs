//! Machine d'un service, choisie quand il est déclaré.

use ruche_config::{Diagnostic, Kind, Object, ObjectKey, PorteSpec, ServiceSpec};
use ruche_core::Name;
use ruche_state::{Command, Placement, Registre, Store};

/// Numéro de la machine nommée par `node`. Hors d'un cluster (`r` absent),
/// aucune ne peut l'être.
pub fn machine(r: Option<&Registre>, node: Option<&Name>) -> Result<Option<u64>, Box<Diagnostic>> {
    let Some(n) = node else {
        return Ok(r.map(|r| r.fondateur));
    };
    let Some(r) = r else {
        let msg = format!("`node = \"{n}\"`, mais cette machine n'est pas dans un cluster");
        let aide = "retirez `node`, ou reliez d'abord les machines : `ruche node add`";
        return Err(Box::new(Diagnostic::error("R1526", msg).help(aide)));
    };
    match r.nommee(n.as_str()) {
        Some(m) => Ok(Some(m.id)),
        None => {
            let noms: Vec<&str> = r.machines.iter().map(|m| m.nom.as_str()).collect();
            let msg = format!("machine inconnue : `{n}`");
            let aide = format!("machines du cluster : {}", noms.join(", "));
            Err(Box::new(Diagnostic::error("R1526", msg).help(aide)))
        }
    }
}

/// Remplit `node` s'il manque, et refuse ce qui ferait perdre des données. Rend
/// ce qu'il faut écrire avant la déclaration quand le service change de machine.
///
/// Sans `node`, un service déjà déclaré reste où il est, et un nouveau va sur
/// le maître choisi : changer de maître ne déplace rien.
pub(crate) fn placer(
    etat: &Store,
    p: &Placement,
    kind: Kind,
    s: &mut ServiceSpec,
) -> Result<Option<Command>, Box<Diagnostic>> {
    let r = match p {
        Placement::Cluster { registre, .. } => registre,
        Placement::Seule => return machine(None, s.node.as_ref()).map(|_| None),
        Placement::Inconnu => {
            let msg = "cette machine n'a pas fini de recevoir l'état du cluster";
            let aide =
                "relancez dans un instant ; si cela dure, `ruche node` dit ce qui l'en empêche";
            return Err(Box::new(Diagnostic::error("R1535", msg).help(aide)));
        }
    };
    let cle = ObjectKey {
        kind,
        namespace: s.namespace.clone(),
        name: s.name.clone(),
    };
    let avant = etat.get(&cle).and_then(|v| v.value.programme());
    if s.node.is_none() {
        s.node = match avant {
            Some(a) => a.node.clone(),
            None => {
                let premier = r.ordre.first().filter(|i| **i != r.fondateur);
                premier.and_then(|i| Some(r.numero(*i)?.nom.clone()))
            }
        };
        // Sa machine est sortie du cluster : il attend qu'on en choisisse une.
        if avant.is_some() && r.place(s.node.as_ref()).is_none() {
            return Ok(None);
        }
    }
    let vers = machine(Some(r), s.node.as_ref())?;
    let Some(vers) = vers else {
        return Ok(None);
    };
    // Un déménagement qui n'a plus de sens : service neuf au nom d'un ancien,
    // ou volume ajouté en route.
    let sans_trajet =
        || Placement::en_trajet(etat, s).then(|| Command::arrive(&s.namespace, &s.name));
    let Some(avant) = avant else {
        return Ok(sans_trajet());
    };
    let place = p.de(etat, avant);
    let Some(de) = place.and_then(|p| p.machine).filter(|de| *de != vers) else {
        return Ok(s.is_stateful().then(sans_trajet).flatten());
    };
    if avant.is_stateful() || s.is_stateful() {
        let nom = r.numero(de).map_or("", |m| m.nom.as_str());
        let msg = format!(
            "`{}` a des volumes, et ses données sont sur « {nom} » : elles ne le suivraient pas",
            s.name
        );
        let aide = format!(
            "gardez `node = \"{nom}\"`. Pour changer de machine : copiez ses données, supprimez le service, déclarez-le ailleurs, puis rechargez-les (`ruche load`)"
        );
        return Err(Box::new(Diagnostic::error("R1527", msg).help(aide)));
    }
    // Rien ne sert pendant qu'une autre démarre : elle change d'un coup.
    if kind == Kind::Tache {
        return Ok(sans_trajet());
    }
    // Celle qui sert encore, si un premier changement n'est pas fini.
    let sert = place.and_then(|p| p.sert()).unwrap_or(de);
    Ok(Some(match sert == vers {
        true => Command::arrive(&s.namespace, &s.name),
        false => Command::quitter(&s.namespace, &s.name, sert, vers),
    }))
}

/// Une tâche et un service du même nom : `ruche logs` ou `ruche stop` ne
/// sauraient pas lequel choisir.
pub(crate) fn homonyme(etat: &Store, o: &Object) -> Option<Diagnostic> {
    let cle = o.key();
    let (autre, dit) = match cle.kind {
        Kind::Service => (Kind::Tache, "une tâche"),
        Kind::Tache => (Kind::Service, "un service"),
        _ => return None,
    };
    let autre = ObjectKey { kind: autre, ..cle };
    etat.get(&autre)?;
    let msg = format!(
        "{dit} de `{}` s'appelle déjà `{}`",
        autre.namespace, autre.name
    );
    let aide = format!(
        "choisissez un autre nom, ou supprimez l'autre d'abord : `ruche delete {} {} -n {}`",
        autre.kind, autre.name, autre.namespace
    );
    Some(Diagnostic::error("R0833", msg).help(aide))
}

/// Avertit que personne ne fera tourner ce service.
pub(crate) fn sans_machine(etat: &Store, s: &ServiceSpec) -> Option<Diagnostic> {
    let r = Registre::lire(etat)?;
    let n = s.node.as_ref().filter(|n| r.place(Some(n)).is_none())?;
    let msg = format!("« {n} » n'est plus dans le cluster : le service ne tourne nulle part");
    let aide = "choisissez une autre machine avec `node` ; ses données, s'il en a, sont restées sur l'ancienne";
    Some(Diagnostic::warning("W0245", msg).help(aide))
}

/// Une autre porte au même nom, dont le service est sur une autre machine que
/// `machine`. Le nom se lit avant le déchiffrement, pas le chemin : une seule
/// machine peut y répondre.
pub fn nom_partage(
    etat: &Store,
    r: &Registre,
    sauf: impl Fn(&PorteSpec) -> bool,
    hote: &str,
    machine: Option<u64>,
) -> Option<(PorteSpec, String)> {
    let portes = etat.list(Kind::Porte, None).into_iter();
    let portes = portes.filter_map(|v| match &v.value {
        Object::Porte(p) if !sauf(p) && p.listen.host().eq_ignore_ascii_case(hote) => Some(p),
        _ => None,
    });
    let mut ailleurs = portes.filter_map(|p| {
        let cle = ObjectKey {
            kind: Kind::Service,
            namespace: p.namespace.clone(),
            name: p.target.service.clone(),
        };
        let Some(Object::Service(s)) = etat.get(&cle).map(|v| &v.value) else {
            return None;
        };
        let la = r.numero(r.place(s.node.as_ref())?)?;
        (Some(la.id) != machine).then(|| (p.clone(), la.nom.to_string()))
    });
    ailleurs.next()
}

/// Avertit qu'un nom d'hôte de ce service est aussi servi ailleurs. Pas un
/// refus : deux services au même nom changent de machine l'un après l'autre.
pub(crate) fn nom_coupe(etat: &Store, s: &ServiceSpec) -> Option<Diagnostic> {
    let r = Registre::lire(etat)?;
    let mien = |p: &PorteSpec| p.namespace == s.namespace && p.target.service == s.name;
    let ici = r.place(s.node.as_ref());
    let portes = etat.list(Kind::Porte, Some(&s.namespace)).into_iter();
    let mut partages = portes.filter_map(|v| match &v.value {
        Object::Porte(p) if mien(p) => {
            let hote = p.listen.host();
            nom_partage(etat, &r, mien, hote, ici).map(|(q, la)| (hote, q, la))
        }
        _ => None,
    });
    let (hote, autre, la) = partages.next()?;
    let msg = format!(
        "« {hote} » est aussi servi par `{}`, sur « {la} » : une partie du site ne répondra pas",
        autre.target.service
    );
    let aide = "mettez sur une même machine les services qui partagent un nom";
    Some(Diagnostic::warning("W0246", msg).help(aide))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ruche_lien::{ClePublique, Role};
    use ruche_state::Bus;

    fn service(node: Option<&str>, fin: &str) -> ServiceSpec {
        let node = node.map_or(String::new(), |m| format!("node = \"{m}\"\n"));
        let t = format!(
            "api = \"ruche/v1\"\nkind = \"service\"\nname = \"web\"\nnamespace = \"a/x\"\n{node}[image]\nref = \"docker.io/x/y@sha256:{}\"\n[resources]\ncpu = \"1\"\nmemory = \"64Mi\"\n[probe]\ntcp = true\nport = 80\n{fin}",
            "0".repeat(64)
        );
        let o = ruche_config::load(std::path::Path::new("t"), &t).unwrap();
        let Object::Service(s) = o.object else {
            unreachable!()
        };
        s
    }

    fn registre() -> Registre {
        let k = |b| ClePublique::depuis([b; 32]);
        let mut r = Registre::nouveau("dsm01".parse().unwrap(), k(1), vec![]);
        r.ajouter("pc".parse().unwrap(), k(2), Role::Confiance, vec![]);
        r.ajouter("ionos".parse().unwrap(), k(3), Role::Temoin, vec![]);
        r
    }

    /// Un service déclaré avec `avant`, redéclaré avec `apres` : sa machine, et
    /// ce qui s'écrit d'abord.
    fn refaire(
        etat: &mut Store,
        r: &Registre,
        mut s: ServiceSpec,
    ) -> Result<(Option<String>, Option<Command>), Box<Diagnostic>> {
        let p = Placement::Cluster {
            moi: 1,
            registre: r.clone(),
        };
        let c = placer(etat, &p, Kind::Service, &mut s)?;
        let node = s.node.as_ref().map(ToString::to_string);
        if let Some(c) = &c {
            etat.apply(c.clone());
        }
        etat.apply(Command::Put(Box::new(Object::Service(s))));
        Ok((node, c))
    }

    const VOLUME: &str = "[volumes.data]\npath = \"/data\"\n";

    #[test]
    fn unknown_machine_lists_the_known_ones() {
        let mut etat = Store::new(Bus::new(4));
        let e = refaire(&mut etat, &registre(), service(Some("pcc"), "")).unwrap_err();
        assert_eq!(e.code, "R1526");
        assert_eq!(
            e.help.as_deref(),
            Some("machines du cluster : dsm01, pc, ionos")
        );
        let mut s = service(Some("pc"), "");
        let e = placer(&etat, &Placement::Seule, Kind::Service, &mut s).unwrap_err();
        assert!(e.code == "R1526" && e.message.contains("pas dans un cluster"));
        assert_eq!(
            placer(
                &etat,
                &Placement::Seule,
                Kind::Service,
                &mut service(None, "")
            ),
            Ok(None)
        );
        // Son état n'est pas encore là : ni « seule », ni écrit sans machine.
        for mut s in [s, service(None, VOLUME)] {
            let e = placer(&etat, &Placement::Inconnu, Kind::Service, &mut s).unwrap_err();
            assert_eq!(e.code, "R1535");
        }
    }

    #[test]
    fn a_new_service_goes_to_the_chosen_master_and_stays() {
        let mut etat = Store::new(Bus::new(4));
        let mut r = registre();
        let faire = |e: &mut Store, r: &Registre| refaire(e, r, service(None, "")).unwrap();
        assert_eq!(faire(&mut etat, &r), (None, None));
        assert!(r.ordonner(&[2, 1, 3]));
        assert_eq!(faire(&mut etat, &r), (None, None), "resté sur dsm01");
        let mut neuf = Store::new(Bus::new(4));
        let pc = (Some("pc".to_owned()), None);
        assert_eq!(faire(&mut neuf, &r), pc);
        assert!(r.ordonner(&[1, 2, 3]));
        assert_eq!(faire(&mut neuf, &r), pc, "resté sur pc");
    }

    #[test]
    fn a_service_with_data_does_not_change_machine() {
        let r = registre();
        for (avant, apres) in [(VOLUME, VOLUME), ("", VOLUME), (VOLUME, "")] {
            let mut etat = Store::new(Bus::new(4));
            refaire(&mut etat, &r, service(None, avant)).unwrap();
            let e = refaire(&mut etat, &r, service(Some("pc"), apres)).unwrap_err();
            assert!(
                e.code == "R1527" && e.message.contains("« dsm01 »"),
                "{e:?}"
            );
            // Nommer sa machine n'est pas la changer.
            refaire(&mut etat, &r, service(Some("dsm01"), avant)).unwrap();
        }
        // Sa machine n'est plus là : le choix est à refaire, et lui seul.
        let mut etat = Store::new(Bus::new(4));
        let mut sans = registre();
        refaire(&mut etat, &r, service(Some("pc"), VOLUME)).unwrap();
        sans.retirer(2);
        let reste = refaire(&mut etat, &sans, service(None, VOLUME)).unwrap();
        assert_eq!(reste, (Some("pc".into()), None));
        let ici = refaire(&mut etat, &sans, service(Some("dsm01"), VOLUME)).unwrap();
        assert_eq!(ici, (Some("dsm01".into()), None));
    }

    #[test]
    fn a_change_starts_from_the_machine_that_serves() {
        let (mut etat, r) = (Store::new(Bus::new(4)), registre());
        let (ns, web) = ("a/x".parse().unwrap(), "web".parse().unwrap());
        let mut vers = |m: &str| refaire(&mut etat, &r, service(Some(m), "")).unwrap().1;
        assert_eq!(vers("dsm01"), None);
        let quitter = |a, b| Some(Command::quitter(&ns, &web, a, b));
        assert_eq!(vers("pc"), quitter(1, 2));
        // pc n'est pas encore prêt : dsm01 sert toujours.
        assert_eq!(vers("ionos"), quitter(1, 3));
        assert_eq!(vers("dsm01"), Some(Command::arrive(&ns, &web)));

        // Volume ajouté en route, ou service refait en route : plus de trajet,
        // dsm01 et pc n'écrivent pas chacun leurs données.
        assert_eq!(vers("pc"), quitter(1, 2));
        let r2 = refaire(&mut etat, &r, service(Some("pc"), VOLUME)).unwrap();
        assert_eq!(r2.1, Some(Command::arrive(&ns, &web)));
        etat.apply(Command::quitter(&ns, &web, 1, 2));
        etat.apply(Command::Delete(ObjectKey {
            kind: Kind::Service,
            namespace: ns.clone(),
            name: web.clone(),
        }));
        let r2 = refaire(&mut etat, &r, service(Some("pc"), "")).unwrap();
        assert_eq!(r2.1, Some(Command::arrive(&ns, &web)));
    }
}
