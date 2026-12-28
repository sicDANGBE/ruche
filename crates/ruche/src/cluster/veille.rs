//! Ce que chaque machine décide, seconde après seconde : qui vote, qui est
//! maître, quand passer la main. Fonctions pures : la boucle est dans `mod.rs`.

use std::collections::BTreeSet;
use std::time::Duration;

use ruche_lien::Role;
use ruche_state::Registre;

/// Délais du cluster ; réduits par les essais.
#[derive(Debug, Clone, Copy)]
pub(super) struct Delais {
    /// Présence continue avant qu'un maître choisi reprenne son rôle.
    pub retour: Duration,
    /// Absence de maître avant qu'un témoin se présente.
    pub relais: Duration,
    /// Silence de la majorité avant qu'un maître se dise en sauvegarde.
    pub isolement: Duration,
    /// Entre deux confirmations d'une place déjà prise.
    pub confirmer: Duration,
    /// Entre deux comparaisons des copies.
    pub controle: Duration,
}

impl Delais {
    /// `election` : silence du maître avant une élection.
    pub(super) fn selon(election: Duration) -> Self {
        Delais {
            retour: election * 20,
            relais: election * 4,
            isolement: election * 2,
            confirmer: election * 2,
            controle: election * 40,
        }
    }
}

/// Ce qu'une machine voit au moment de décider.
pub(super) struct Regard<'a> {
    pub registre: &'a Registre,
    pub moi: u64,
    /// Maître du moment.
    pub chef: Option<u64>,
    pub votants: &'a BTreeSet<u64>,
    /// Depuis quand il n'y a pas de maître.
    pub sans_chef: Duration,
    /// Machines reliées, et depuis quand sans coupure.
    pub presentes: &'a (dyn Fn(u64) -> Option<Duration> + Sync),
    /// Vrai si cette machine a tout le journal du maître, ou presque.
    pub a_jour: &'a (dyn Fn(u64) -> bool + Sync),
    /// Depuis quand cette machine est maître, si elle l'est.
    pub regne: Duration,
    /// Maître d'avant, si son lien n'a pas été coupé depuis : il a cédé le rôle.
    pub cede: Option<u64>,
    /// L'ordre a changé depuis que cette machine est maître : c'est voulu,
    /// donc sans attendre.
    pub ordre_neuf: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Geste {
    /// Passer le rôle de maître à cette machine.
    Ceder(u64),
    /// Se présenter, pour transmettre ce que soi seul a.
    Relayer,
}

pub(super) fn decider(r: &Regard, d: &Delais) -> Option<Geste> {
    let role = |id| r.registre.numero(id).map(|m| m.role);
    let temoin = role(r.moi)? == Role::Temoin;
    if r.chef == Some(r.moi) {
        let mieux = r
            .registre
            .ordre
            .iter()
            .take_while(|i| temoin || **i != r.moi)
            .filter(|i| role(**i) == Some(Role::Confiance) && r.votants.contains(i))
            .find(|i| {
                // Il a peut-être cédé pour s'arrêter, et reste relié un moment :
                // lui attend en entier.
                let attente = match r.cede == Some(**i) {
                    _ if temoin || r.ordre_neuf => Duration::ZERO,
                    true if r.regne < d.retour => return false,
                    // Déjà là quand le maître a été perdu : elle passait devant.
                    _ => d.retour.min(r.regne),
                };
                let depuis = (r.presentes)(**i);
                depuis.is_some_and(|p| p >= attente) && (r.a_jour)(**i)
            });
        return mieux.map(|i| Geste::Ceder(*i));
    }
    let autres = r.votants.iter().filter(|i| **i != r.moi);
    let joignable = autres.clone().any(|i| (r.presentes)(*i).is_some());
    let perdu = r.chef.is_none() && r.sans_chef >= d.relais;
    // Un maître mort reste nommé tant que personne n'est élu.
    (temoin && r.votants.contains(&r.moi) && perdu && joignable).then_some(Geste::Relayer)
}

/// Qui vote et qui copie sans voter, vu du maître `moi`. `pretes` ont une copie
/// de l'état ; `a_jour` l'ont entière. Trois votants, ou un seul : à deux, la
/// première panne bloquerait tout.
pub(super) fn places(
    r: &Registre,
    moi: u64,
    votants: &BTreeSet<u64>,
    pretes: &BTreeSet<u64>,
    a_jour: &dyn Fn(u64) -> bool,
) -> (BTreeSet<u64>, BTreeSet<u64>) {
    let la = |i: &u64| *i == moi || pretes.contains(i);
    let toutes: Vec<u64> = r.ordre.iter().copied().filter(la).collect();
    let sure = |i: u64| i == moi || votants.contains(&i) || a_jour(i);
    let trois: BTreeSet<u64> = toutes
        .iter()
        .copied()
        .filter(|i| sure(*i))
        .take(3)
        .collect();
    let choisis = if trois.len() == 3 && trois.contains(&moi) {
        trois
    } else {
        let confiance = |i: &u64| r.numero(*i).is_some_and(|m| m.role == Role::Confiance);
        let premiere = toutes.iter().copied().find(confiance);
        // Le vote unique va à la machine choisie, dès qu'elle a tout.
        BTreeSet::from([premiere.filter(|i| *i == moi || a_jour(*i)).unwrap_or(moi)])
    };
    let copies = toutes
        .into_iter()
        .filter(|i| !choisis.contains(i))
        .collect();
    (choisis, copies)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ruche_lien::ClePublique;

    const DSM: u64 = 1;
    const PC: u64 = 2;
    const VPS: u64 = 3;

    fn registre() -> Registre {
        let k = |b| ClePublique::depuis([b; 32]);
        let mut r = Registre::nouveau("dsm01".parse().unwrap(), k(1), vec![]);
        r.ajouter("pc".parse().unwrap(), k(2), Role::Confiance, vec![]);
        r.ajouter("ionos".parse().unwrap(), k(3), Role::Temoin, vec![]);
        r
    }

    fn s(n: u64) -> Duration {
        Duration::from_secs(n)
    }

    fn d() -> Delais {
        Delais::selon(s(15))
    }

    struct Cas {
        regne: u64,
        cede: Option<u64>,
        moi: u64,
        chef: Option<u64>,
        sans_chef: u64,
        presentes: Vec<(u64, u64)>,
        en_retard: Vec<u64>,
        ordre_neuf: bool,
    }

    fn geste(c: Cas, r: &Registre) -> Option<Geste> {
        let regard = Regard {
            registre: r,
            moi: c.moi,
            chef: c.chef,
            votants: &BTreeSet::from([DSM, PC, VPS]),
            sans_chef: s(c.sans_chef),
            regne: s(c.regne),
            cede: c.cede,
            presentes: &|i| c.presentes.iter().find(|p| p.0 == i).map(|p| s(p.1)),
            a_jour: &|i| !c.en_retard.contains(&i),
            ordre_neuf: c.ordre_neuf,
        };
        decider(&regard, &d())
    }

    fn cas(moi: u64, chef: Option<u64>, presentes: Vec<(u64, u64)>) -> Cas {
        Cas {
            regne: 900,
            cede: None,
            moi,
            chef,
            sans_chef: 0,
            presentes,
            en_retard: vec![],
            ordre_neuf: false,
        }
    }

    /// Il s'arrête et vient de céder : encore relié, il ne pourrait que retenir
    /// le rôle jusqu'à s'éteindre, et le cluster resterait sans maître.
    #[test]
    fn stopping_master_does_not_get_its_role_back() {
        let r = registre();
        let rendu = |regne, la| Cas {
            regne,
            cede: Some(DSM),
            ..cas(PC, Some(PC), vec![(DSM, la), (VPS, 900)])
        };
        assert_eq!(geste(rendu(0, 900), &r), None);
        assert_eq!(geste(rendu(299, 900), &r), None);
        assert_eq!(geste(rendu(300, 900), &r), Some(Geste::Ceder(DSM)));
        assert_eq!(geste(rendu(900, 299), &r), None, "revenu depuis peu");
        // Une autre, mieux placée, n'attend toujours pas.
        let autre = Cas {
            cede: Some(VPS),
            ..rendu(0, 900)
        };
        assert_eq!(geste(autre, &r), Some(Geste::Ceder(DSM)));
        // Ordre demandé : sans attendre.
        let demande = Cas {
            ordre_neuf: true,
            ..rendu(1, 900)
        };
        assert_eq!(geste(demande, &r), Some(Geste::Ceder(DSM)));
    }

    #[test]
    fn chosen_master_comes_back_after_five_minutes() {
        let r = registre();
        let rendu = |t| cas(PC, Some(PC), vec![(DSM, t), (VPS, 900)]);
        assert_eq!(geste(rendu(299), &r), None);
        assert_eq!(geste(rendu(300), &r), Some(Geste::Ceder(DSM)));
        let mut c = rendu(300);
        c.en_retard = vec![DSM];
        assert_eq!(geste(c, &r), None, "pas à jour");
        let mut c = rendu(1);
        c.ordre_neuf = true;
        assert_eq!(geste(c, &r), Some(Geste::Ceder(DSM)), "ordre demandé");
        // Là avant l'élection, elle n'a pas à attendre.
        let mut c = rendu(20);
        c.regne = 10;
        assert_eq!(geste(c, &r), Some(Geste::Ceder(DSM)));
        // Le maître choisi ne cède à personne, pas même au témoin.
        assert_eq!(
            geste(cas(DSM, Some(DSM), vec![(PC, 900), (VPS, 900)]), &r),
            None
        );
    }

    #[test]
    fn witness_only_relays() {
        let r = registre();
        let c = cas(VPS, Some(VPS), vec![(PC, 0)]);
        assert_eq!(geste(c, &r), Some(Geste::Ceder(PC)));
        let attend = |t, presentes| Cas {
            sans_chef: t,
            ..cas(VPS, None, presentes)
        };
        assert_eq!(geste(attend(59, vec![(PC, 90)]), &r), None);
        assert_eq!(geste(attend(60, vec![(PC, 90)]), &r), Some(Geste::Relayer));
        assert_eq!(geste(attend(600, vec![]), &r), None, "seule");
        // Une machine de confiance laisse faire les élections.
        let c = Cas {
            sans_chef: 600,
            ..cas(PC, None, vec![(VPS, 600)])
        };
        assert_eq!(geste(c, &r), None);
    }

    fn e<const N: usize>(v: [u64; N]) -> BTreeSet<u64> {
        v.into()
    }

    #[test]
    fn one_or_three_machines_vote() {
        let mut r = registre();
        let oui = |_| true;
        let p = |r: &Registre, votants, pretes, a: &dyn Fn(u64) -> bool| {
            places(r, DSM, &votants, &pretes, a)
        };
        assert_eq!(p(&r, e([1]), e([]), &oui), (e([1]), e([])));
        assert_eq!(p(&r, e([1]), e([2]), &oui), (e([1]), e([2])));
        assert_eq!(p(&r, e([1]), e([2, 3]), &|i| i != 3), (e([1]), e([2, 3])));
        assert_eq!(p(&r, e([1]), e([2, 3]), &oui), (e([1, 2, 3]), e([])));
        // En retard ou éteinte, une machine qui vote garde sa voix.
        assert_eq!(p(&r, e([1, 2, 3]), e([2, 3]), &|_| false).0, e([1, 2, 3]));
        r.ajouter(
            "nas".parse().unwrap(),
            ClePublique::depuis([4; 32]),
            Role::Confiance,
            vec![],
        );
        assert_eq!(
            p(&r, e([1, 2, 3]), e([2, 3, 4]), &oui),
            (e([1, 2, 4]), e([3]))
        );
        r.retirer(4);
        r.retirer(3);
        assert_eq!(p(&r, e([1, 2, 3]), e([2]), &oui), (e([1]), e([2])));
    }

    #[test]
    fn at_two_the_only_vote_follows_the_chosen_master() {
        let mut r = registre();
        r.retirer(VPS);
        r.ordre = vec![PC, DSM];
        let p = |a: &dyn Fn(u64) -> bool| places(&r, DSM, &e([1]), &e([2]), a);
        assert_eq!(p(&|_| false), (e([1]), e([2])));
        assert_eq!(p(&|_| true), (e([2]), e([1])));
    }
}
