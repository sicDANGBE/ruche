//! Machine d'un service, choisie quand il est déclaré.

use std::env::consts::ARCH;

use ruche_config::{Diagnostic, Kind, Object, ObjectKey, PorteSpec, ServiceSpec};
use ruche_core::Name;
use ruche_state::{Command, Placement, Registre, Store};

use crate::choix::{Offre, choisir, interdite};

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

/// Ce qui change l'état avec la déclaration : la machine choisie, et le
/// déménagement s'il y en a un.
///
/// Sans `node`, un service déjà déclaré reste où il est. Un nouveau va où il y
/// a le plus de place ou, s'il a des volumes, sur le maître choisi : `node` est
/// alors rempli, et changer de maître ne déplace rien. `offres` : ce que chaque
/// machine peut recevoir ; `None` : une machine du cluster ne sait pas lire un
/// choix, celle qui l'a créé prend tout.
pub(crate) fn placer(
    etat: &Store,
    p: &Placement,
    kind: Kind,
    offres: Option<&[Offre]>,
    s: &mut ServiceSpec,
) -> Result<Vec<Command>, Box<Diagnostic>> {
    let r = match p {
        Placement::Cluster { registre, .. } => registre,
        Placement::Seule => return machine(None, s.node.as_ref()).map(|_| vec![]),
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
    // Une tâche garde ses résultats sur sa machine : Ruche ne l'en change pas.
    let fixe = kind == Kind::Tache || s.attache();
    let avant = etat.get(&cle).and_then(|v| v.value.programme());
    let place = avant.and_then(|a| p.de(etat, a));
    let de = place.and_then(|p| p.machine);
    if fixe
        && let (Some(a), Some(la)) = (avant, place)
        && let (Some(sert), Some(machine)) = (la.quitte, la.machine)
        && !a.attache()
    {
        let nom = |id| r.numero(id).map_or("", |m| m.nom.as_str());
        if r.place(s.node.as_ref()) == Some(sert) && s.node.is_some() {
            return Ok(vec![
                Command::choisir(&s.namespace, &s.name, None),
                Command::arrive(&s.namespace, &s.name),
            ]);
        }
        if s.node.is_none() {
            let msg = format!(
                "`{}` tourne sur « {} » en attendant « {} » : un volume le lierait à une seule des deux",
                s.name,
                nom(sert),
                nom(machine)
            );
            let aide = format!(
                "ajoutez `node = \"{}\"` pour l'y garder, ou attendez qu'il soit sur « {} »",
                nom(sert),
                nom(machine)
            );
            return Err(Box::new(Diagnostic::error("R1536", msg).help(aide)));
        }
    }
    if s.node.is_none() && fixe {
        s.node = match (avant, de) {
            // Sa machine est sortie du cluster : il attend qu'on en choisisse une.
            (Some(a), None) => {
                s.node = a.node.clone();
                return Ok(vec![]);
            }
            (_, Some(de)) => Some(de),
            (None, None) => r.ordre.first().copied(),
        }
        .filter(|i| *i != r.fondateur)
        .and_then(|i| Some(r.numero(i)?.nom.clone()));
    }
    let nommee = machine(Some(r), s.node.as_ref())?;
    let vers = match (!fixe && s.se_place(), offres) {
        (true, Some(offres)) => choix(etat, p, offres, s, avant, de)?,
        _ => nommee,
    };
    let Some(vers) = vers else {
        return Ok(vec![]);
    };
    let (ns, nom) = (&s.namespace, &s.name);
    let mut ecrire = Vec::new();
    let voulu = (!fixe && s.se_place() && Some(vers) != nommee).then_some(vers);
    if ruche_state::choisie(etat, r, s) != voulu {
        ecrire.push(Command::choisir(ns, nom, voulu));
    }
    let en_trajet = Placement::en_trajet(etat, s);
    let Some((avant, de)) = avant.zip(de).filter(|(_, de)| *de != vers) else {
        // Un déménagement qui n'a plus de sens : service neuf au nom d'un
        // ancien, ou volume ajouté en route.
        let sert = place.and_then(|p| p.quitte);
        let interdit = sert.is_some_and(|id| interdite(r, s, id));
        if en_trajet && (avant.is_none() || fixe || interdit) {
            ecrire.push(Command::arrive(ns, nom));
        }
        return Ok(ecrire);
    };
    if avant.is_stateful() || s.is_stateful() {
        let la = r.numero(de).map_or("", |m| m.nom.as_str());
        let msg = format!(
            "`{nom}` a des volumes, et ses données sont sur « {la} » : elles ne le suivraient pas"
        );
        let aide = format!(
            "gardez `node = \"{la}\"`. Pour changer de machine : copiez ses données, supprimez le service, déclarez-le ailleurs, puis rechargez-les (`ruche load`)"
        );
        return Err(Box::new(Diagnostic::error("R1527", msg).help(aide)));
    }
    // Rien ne sert pendant qu'une autre démarre : elle change d'un coup.
    if kind == Kind::Tache {
        if en_trajet {
            ecrire.push(Command::arrive(ns, nom));
        }
        return Ok(ecrire);
    }
    // Celle qui sert encore, si un premier changement n'est pas fini.
    let sert = place.and_then(|p| p.sert()).unwrap_or(de);
    // Un témoin ne reçoit pas un secret, même le temps d'un déménagement.
    ecrire.push(match sert == vers || interdite(r, s, sert) {
        true => Command::arrive(ns, nom),
        false => Command::quitter(ns, nom, sert, vers),
    });
    Ok(ecrire)
}

/// Ces ordres, à joindre à un envoi de plusieurs objets.
pub(crate) fn blobs(ordres: Vec<Command>) -> Vec<(String, Vec<u8>)> {
    let blobs = ordres.into_iter().filter_map(|c| match c {
        Command::PutBlob { key, value } => Some((key, value)),
        _ => None,
    });
    blobs.collect()
}

/// Machine d'un service que Ruche place.
fn choix(
    etat: &Store,
    p: &Placement,
    offres: &[Offre],
    s: &ServiceSpec,
    avant: Option<&ServiceSpec>,
    de: Option<u64>,
) -> Result<Option<u64>, Box<Diagnostic>> {
    let Placement::Cluster { registre: r, .. } = p else {
        return Ok(None);
    };
    // `node` inchangé : il reste, même parti ailleurs un moment.
    let pareil = avant.is_some_and(|a| s.node.is_none() || a.node == s.node);
    if let Some(de) = de.filter(|de| pareil && !interdite(r, s, *de)) {
        return Ok(Some(de));
    }
    if let Some(n) = &s.node {
        let id = r.place(Some(n));
        let la: Vec<Offre> = (offres.iter().filter(|o| Some(o.id) == id).cloned()).collect();
        // Aucune ne convient : celle qu'il préfère.
        let mieux = || choisir(etat, p, offres, &[s], ARCH, false).ok();
        let choisie = choisir(etat, p, &la, &[s], ARCH, false).ok().or_else(mieux);
        return Ok(choisie.or(id));
    }
    match choisir(etat, p, offres, &[s], ARCH, false) {
        Ok(id) => Ok(Some(id)),
        Err(refus) if refus.is_empty() => Ok(r.ordre.first().copied()),
        Err(refus) => Err(Box::new(
            Diagnostic::error(
                "R1534",
                format!("aucune machine ne convient à `{}`", s.name),
            )
            .help(format!(
                "{} ; ou nommez sa machine avec `node`",
                refus.join(" ; ")
            )),
        )),
    }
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
    let n = s.node.as_ref();
    let n = n.filter(|_| ruche_state::machine(etat, &r, s).is_none())?;
    let msg = format!("« {n} » n'est plus dans le cluster : le service ne tourne nulle part");
    let aide = "choisissez une autre machine avec `node` ; ses données, s'il en a, sont restées sur l'ancienne";
    Some(Diagnostic::warning("W0247", msg).help(aide))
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
        let la = r.numero(ruche_state::machine(etat, r, s)?)?;
        (Some(la.id) != machine).then(|| (p.clone(), la.nom.to_string()))
    });
    ailleurs.next()
}

/// Avertit qu'un nom d'hôte de ce service est aussi servi ailleurs. Pas un
/// refus : deux services au même nom changent de machine l'un après l'autre.
pub(crate) fn nom_coupe(etat: &Store, s: &ServiceSpec) -> Option<Diagnostic> {
    let r = Registre::lire(etat)?;
    let mien = |p: &PorteSpec| p.namespace == s.namespace && p.target.service == s.name;
    let ici = ruche_state::machine(etat, &r, s);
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
    use ruche_state::{Bus, Place};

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
        let c = placer(etat, &p, Kind::Service, Some(&[]), &mut s)?;
        for c in &c {
            etat.apply(c.clone());
        }
        let la = p.de(etat, &s).and_then(|p| p.machine);
        let la = la.map(|i| r.numero(i).unwrap().nom.to_string());
        etat.apply(Command::Put(Box::new(Object::Service(s))));
        Ok((la, c.last().cloned()))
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
        let e = placer(&etat, &Placement::Seule, Kind::Service, None, &mut s).unwrap_err();
        assert!(e.code == "R1526" && e.message.contains("pas dans un cluster"));
        assert_eq!(
            placer(
                &etat,
                &Placement::Seule,
                Kind::Service,
                None,
                &mut service(None, "")
            ),
            Ok(vec![])
        );
        // Son état n'est pas encore là : ni « seule », ni écrit sans machine.
        for mut s in [s, service(None, VOLUME)] {
            let e = placer(&etat, &Placement::Inconnu, Kind::Service, None, &mut s).unwrap_err();
            assert_eq!(e.code, "R1535");
        }
    }

    #[test]
    fn a_new_service_goes_to_the_chosen_master_and_stays() {
        let mut etat = Store::new(Bus::new(4));
        let mut r = registre();
        let faire = |e: &mut Store, r: &Registre| refaire(e, r, service(None, "")).unwrap();
        let dsm01 = (Some("dsm01".to_owned()), None);
        assert_eq!(faire(&mut etat, &r), dsm01);
        assert!(r.ordonner(&[2, 1, 3]));
        assert_eq!(faire(&mut etat, &r), dsm01, "resté sur dsm01");
        let mut neuf = Store::new(Bus::new(4));
        let pc = Some("pc".to_owned());
        let choisi = Command::choisir(&"a/x".parse().unwrap(), &"web".parse().unwrap(), Some(2));
        assert_eq!(faire(&mut neuf, &r), (pc.clone(), Some(choisi)));
        assert!(r.ordonner(&[1, 2, 3]));
        assert_eq!(faire(&mut neuf, &r), (pc, None), "resté sur pc");
        // Avec des données, sa machine est écrite dans la déclaration.
        let neuf = Store::new(Bus::new(4));
        let mut s = service(None, VOLUME);
        assert!(r.ordonner(&[2, 1, 3]));
        let p = |r: Registre| Placement::Cluster {
            moi: 1,
            registre: r,
        };
        assert_eq!(
            placer(&neuf, &p(r.clone()), Kind::Service, Some(&[]), &mut s),
            Ok(vec![])
        );
        assert_eq!(s.node, Some("pc".parse().unwrap()));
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
        assert_eq!(reste, (None, None));
        let ici = refaire(&mut etat, &sans, service(Some("dsm01"), VOLUME)).unwrap();
        assert_eq!(ici, (Some("dsm01".into()), None));
    }

    #[test]
    fn a_service_free_to_leave_keeps_the_machine_ruche_chose() {
        let (mut etat, r) = (Store::new(Bus::new(4)), registre());
        let (ns, web) = ("a/x".parse().unwrap(), "web".parse().unwrap());
        let souple = |m: &str| {
            let mut s = service(Some(m), "");
            s.ailleurs = true;
            s
        };
        let pc = (Some("pc".to_owned()), None);
        assert_eq!(refaire(&mut etat, &r, souple("pc")).unwrap(), pc);
        // Parti pendant une panne : redéclaré, il ne revient pas pour autant.
        etat.apply(Command::choisir(&ns, &web, Some(1)));
        let dsm01 = (Some("dsm01".to_owned()), None);
        assert_eq!(refaire(&mut etat, &r, souple("pc")).unwrap(), dsm01);
        // Sans `node` non plus ; avec `node` seul, c'est un ordre.
        assert_eq!(
            refaire(&mut etat, &r, service(None, "")).unwrap().0,
            dsm01.0
        );
        let retour = refaire(&mut etat, &r, service(Some("pc"), "")).unwrap();
        assert_eq!(retour, (pc.0, Some(Command::quitter(&ns, &web, 1, 2))));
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

    const SECRET: &str = "[env]\nA = { secret = \"jeton\" }\n";

    fn offres(place: &[u64]) -> Vec<Offre> {
        let offre = |id| Offre {
            id,
            presente: place.contains(&id),
            memoire: Some(8 << 30),
            processeurs: Some(8),
            sorte: ARCH.into(),
        };
        [1, 2, 3].map(offre).to_vec()
    }

    fn redeclarer(etat: &mut Store, r: &Registre, la: &[u64], mut s: ServiceSpec) -> Place {
        let p = Placement::Cluster {
            moi: 1,
            registre: r.clone(),
        };
        for c in placer(etat, &p, Kind::Service, Some(&offres(la)), &mut s).unwrap() {
            etat.apply(c);
        }
        etat.apply(Command::Put(Box::new(Object::Service(s.clone()))));
        p.de(etat, &s).unwrap()
    }

    /// Ruche a mis ce service sur un témoin ; il se met à lire un secret.
    #[test]
    fn a_new_secret_takes_a_service_off_a_witness() {
        let (mut etat, r) = (Store::new(Bus::new(4)), registre());
        let p = redeclarer(&mut etat, &r, &[3], service(None, ""));
        assert_eq!(p.machine, Some(3));
        let p = redeclarer(&mut etat, &r, &[1, 2, 3], service(None, SECRET));
        assert_eq!(
            (p.machine, p.quitte),
            (Some(1), None),
            "ionos ne le lance plus"
        );
        // De même quand le témoin n'en a qu'une copie de secours.
        let mut etat = Store::new(Bus::new(4));
        redeclarer(&mut etat, &r, &[2], service(None, ""));
        let (ns, nom) = ("a/x".parse().unwrap(), "web".parse().unwrap());
        etat.apply(Command::quitter(&ns, &nom, 3, 2));
        let p = redeclarer(&mut etat, &r, &[1, 3], service(None, SECRET));
        assert_eq!((p.machine, p.quitte), (Some(2), None));
    }

    #[test]
    fn a_named_machine_takes_its_service_whatever_it_is() {
        let (mut etat, mut r) = (Store::new(Bus::new(4)), registre());
        assert!(r.laisser_placer(3, false));
        let mut s = service(Some("ionos"), SECRET);
        s.ailleurs = true;
        let p = redeclarer(&mut etat, &r, &[1, 2, 3], s);
        assert_eq!(p.machine, Some(3), "fermée et témoin, mais nommée");
    }

    /// Ses résultats sont sur sa machine : Ruche ne la choisit pas, et elle en
    /// change d'un coup, sans que deux la lancent.
    #[test]
    fn a_task_is_never_placed_by_ruche() {
        let r = registre();
        let p = Placement::Cluster {
            moi: 1,
            registre: r.clone(),
        };
        let mut etat = Store::new(Bus::new(4));
        // Reste d'un service supprimé, du même nom.
        let web = service(None, "");
        etat.apply(Command::choisir(&web.namespace, &web.name, Some(2)));
        let mut poser = |node: Option<&str>| {
            let mut s = service(node, "");
            let ordres = placer(&etat, &p, Kind::Tache, Some(&offres(&[2])), &mut s).unwrap();
            for c in ordres {
                etat.apply(c);
            }
            let horaire = ruche_config::Horaire {
                quand: ruche_config::Quand::ToutesLes(std::time::Duration::from_secs(60)),
                rattrapage: std::time::Duration::ZERO,
                duree_max: std::time::Duration::from_secs(60),
            };
            etat.apply(Command::Put(Box::new(Object::Tache(
                ruche_config::TacheSpec {
                    horaire,
                    programme: s.clone(),
                },
            ))));
            p.de(&etat, &s).unwrap()
        };
        let sur = |machine| Place {
            machine: Some(machine),
            quitte: None,
        };
        assert_eq!(poser(None), sur(1));
        assert_eq!(poser(Some("pc")), sur(2));
        assert_eq!(poser(None), sur(2), "`node` oublié : elle reste");
        assert_eq!(poser(Some("dsm01")), sur(1));
    }

    /// Ses copies sont sur les disques de sa machine : il y reste désormais.
    #[test]
    fn a_saved_service_stays_with_its_backups() {
        let r = registre();
        for fin in [
            "[sauvegarde]\nvers = [\"coffre\"]\nexport = [\"/dump\"]\n",
            VOLUME,
        ] {
            let mut etat = Store::new(Bus::new(4));
            let web = service(None, "");
            etat.apply(Command::Put(Box::new(Object::Service(web.clone()))));
            etat.apply(Command::choisir(&web.namespace, &web.name, Some(2)));
            let (la, _) = refaire(&mut etat, &r, service(None, fin)).unwrap();
            assert_eq!(la.as_deref(), Some("pc"));
            let cle = Object::Service(web).key();
            let Some(Object::Service(s)) = etat.get(&cle).map(|v| &v.value) else {
                unreachable!()
            };
            assert_eq!(s.node.as_ref().map(ToString::to_string), Some("pc".into()));
            assert!(!s.se_place());
        }
    }

    #[test]
    fn a_volume_waits_for_the_end_of_a_relief() {
        let (mut etat, r) = (Store::new(Bus::new(4)), registre());
        redeclarer(&mut etat, &r, &[2], service(None, ""));
        let (ns, nom) = ("a/x".parse().unwrap(), "web".parse().unwrap());
        etat.apply(Command::quitter(&ns, &nom, 1, 2));
        let p = Placement::Cluster {
            moi: 1,
            registre: r.clone(),
        };
        let e = placer(
            &etat,
            &p,
            Kind::Service,
            Some(&offres(&[1])),
            &mut service(None, VOLUME),
        )
        .unwrap_err();
        assert!(e.code == "R1536" && e.message.contains("« dsm01 » en attendant « pc »"));
        let p = redeclarer(&mut etat, &r, &[1], service(Some("dsm01"), VOLUME));
        assert_eq!((p.machine, p.quitte), (Some(1), None));
    }
}
