use ruche_lien::{Identite, Role};
use ruche_state::{Applied, Bus, Command, Refus, Registre, Store};
use tempfile::TempDir;

struct Cle(Identite, #[allow(dead_code)] TempDir);

fn cle() -> Cle {
    let d = tempfile::tempdir().unwrap();
    Cle(Identite::ouvrir(d.path()).unwrap(), d)
}

struct Banc {
    s: Store,
    r: Registre,
    dsm: Cle,
    pc: Cle,
    vps: Cle,
}

fn banc() -> Banc {
    let (dsm, pc, vps) = (cle(), cle(), cle());
    let mut r = Registre::nouveau("dsm01".parse().unwrap(), dsm.0.cle(), vec![]);
    r.ajouter("pc".parse().unwrap(), pc.0.cle(), Role::Confiance, vec![]);
    r.ajouter("ionos".parse().unwrap(), vps.0.cle(), Role::Temoin, vec![]);
    let mut s = Store::new(Bus::new(4));
    s.apply(r.fondation());
    Banc { s, r, dsm, pc, vps }
}

fn blob(v: &str) -> Command {
    Command::PutBlob {
        key: "k".into(),
        value: v.into(),
    }
}

/// Signature écrite ici à la main : le format ne change pas sans le vouloir.
fn signer(r: &Registre, par: u64, suite: u64, c: &Command, cle: &Identite) -> Command {
    let corps = postcard::to_stdvec(c).unwrap();
    let mut m = b"ruche-cmd-1".to_vec();
    m.extend(r.numero(1).unwrap().cle.octets());
    m.extend(r.generation.to_be_bytes());
    m.extend(par.to_be_bytes());
    m.extend(suite.to_be_bytes());
    m.extend(&corps);
    Command::Signee {
        par,
        suite,
        sig: cle.signer(&m),
        corps,
    }
}

#[test]
fn unsigned_refused_once_clustered() {
    let mut b = banc();
    assert_eq!(b.s.apply(blob("a")), Applied::Refusee(Refus::NonSigne));
    assert_eq!(b.s.blob("k"), None);
    let c = signer(&b.r, 2, 1, &blob("a"), &b.pc.0);
    assert_eq!(b.s.apply(c), Applied::Blob);
    assert_eq!(b.s.blob("k"), Some(&b"a"[..]));
    // Rendue seule, elle n'a plus rien à signer.
    let c = signer(&b.r, 1, 1, &Registre::oubli(), &b.dsm.0);
    assert_eq!(b.s.apply(c), Applied::Blob);
    assert_eq!(b.s.apply(blob("b")), Applied::Blob);
}

/// La version 0.3.0 écrivait le registre, puis des commandes non signées.
#[test]
fn unsigned_log_of_an_older_version_still_applies() {
    let b = banc();
    let mut s = Store::new(Bus::new(4));
    s.apply(b.r.ecriture());
    assert_eq!(s.apply(blob("a")), Applied::Blob);
}

#[test]
fn witness_or_unknown_signature_refused() {
    let mut b = banc();
    for (par, cle, attendu) in [
        (3, &b.vps, Refus::Signataire),
        (1, &b.vps, Refus::Signature),
        (9, &b.dsm, Refus::Signataire),
    ] {
        let c = signer(&b.r, par, 1, &blob("a"), &cle.0);
        assert_eq!(b.s.apply(c), Applied::Refusee(attendu));
    }
    assert_eq!(b.s.blob("k"), None);
}

#[test]
fn replay_gives_the_same_answer_and_changes_nothing() {
    let mut b = banc();
    let c1 = signer(&b.r, 1, 1, &blob("a"), &b.dsm.0);
    let c2 = signer(&b.r, 1, 2, &blob("b"), &b.dsm.0);
    b.s.apply(c1.clone());
    b.s.apply(c2.clone());
    assert_eq!(b.s.apply(c2), Applied::Blob, "réponse redonnée");
    assert_eq!(b.s.apply(c1), Applied::Refusee(Refus::Suite));
    let autre = signer(&b.r, 1, 2, &blob("c"), &b.dsm.0);
    assert_eq!(b.s.apply(autre), Applied::Refusee(Refus::Suite));
    assert_eq!(b.s.blob("k"), Some(&b"b"[..]));
}

#[test]
fn altered_or_foreign_order_refused() {
    let mut b = banc();
    let Command::Signee { sig, .. } = signer(&b.r, 1, 1, &blob("a"), &b.dsm.0) else {
        unreachable!()
    };
    let faux = Command::Signee {
        par: 1,
        suite: 1,
        corps: postcard::to_stdvec(&blob("z")).unwrap(),
        sig,
    };
    assert_eq!(b.s.apply(faux), Applied::Refusee(Refus::Signature));
    let mut autre = b.r.clone();
    autre.generation += 1;
    let c = signer(&autre, 1, 1, &blob("a"), &b.dsm.0);
    assert_eq!(b.s.apply(c), Applied::Refusee(Refus::Signature));
    let interne = signer(&b.r, 1, 1, &blob("a"), &b.dsm.0);
    let c = signer(&b.r, 1, 2, &interne, &b.dsm.0);
    assert_eq!(b.s.apply(c), Applied::Refusee(Refus::Signature));
}

#[test]
fn evicted_machine_refused() {
    let mut b = banc();
    let avant = b.r.clone();
    b.r.retirer(2);
    let c = signer(&avant, 1, 1, &b.r.ecriture(), &b.dsm.0);
    assert_eq!(b.s.apply(c), Applied::Blob);
    let c = signer(&avant, 2, 1, &blob("a"), &b.pc.0);
    assert_eq!(b.s.apply(c), Applied::Refusee(Refus::Signataire));
}

#[test]
fn every_machine_ends_with_the_same_content() {
    let b = banc();
    let ordres = [
        signer(&b.r, 1, 1, &blob("a"), &b.dsm.0),
        blob("nu"),
        signer(&b.r, 3, 1, &blob("t"), &b.vps.0),
        signer(&b.r, 2, 5, &blob("b"), &b.pc.0),
        signer(&b.r, 2, 4, &blob("vieux"), &b.pc.0),
    ];
    let copie = || {
        let mut s = Store::new(Bus::new(4));
        s.apply(b.r.fondation());
        let r: Vec<_> = ordres.iter().map(|c| s.apply(c.clone())).collect();
        (r, s.snapshot())
    };
    let premiere = copie();
    assert_eq!(copie(), premiere);
    assert_eq!(
        premiere.0[1..],
        [
            Applied::Refusee(Refus::NonSigne),
            Applied::Refusee(Refus::Signataire),
            Applied::Blob,
            Applied::Refusee(Refus::Suite),
        ]
    );
}
