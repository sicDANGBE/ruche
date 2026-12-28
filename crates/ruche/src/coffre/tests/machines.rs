//! Un service se copie sur la machine qui a ses volumes, vers les disques de
//! cette machine.

use ruche_config::Object;
use ruche_lien::Role;
use ruche_state::Registre;

use super::serveur::Neuf;
use super::*;

impl Essais {
    /// Disque par défaut, sur cette machine.
    async fn disque_de(&self, nom: &str, machine: &str) {
        let dossier = self.disque.path().display();
        self.poser(&format!(
            "api = \"ruche/v1\"\nkind = \"disque\"\nname = \"{nom}\"\nnamespace = \"plateforme\"\ntype = \"vm\"\nmachine = \"{machine}\"\ndossier = \"{dossier}\"\nusage = \"sauvegarde\"\ndefaut = true\n",
        ))
        .await;
    }

    /// Service avec un volume, sur cette machine.
    async fn sur(&self, nom: &str, machine: Option<&str>, fin: &str) {
        self.service(nom, "exemple.org/site", fin).await;
        let o = {
            let state = self.env.state.read();
            state.get(&cle_de(nom)).unwrap().value.clone()
        };
        let Object::Service(mut s) = o else {
            unreachable!()
        };
        s.node = machine.map(|m| m.parse().unwrap());
        let put = Command::Put(Box::new(Object::Service(s)));
        self.env.state.write(put).await.unwrap();
    }

    fn ligne(&self, service: &str) -> Value {
        let nom = format!("m/{service}");
        let mut l = self.coffre.tableau().into_iter();
        l.find(|l| l["service"] == *nom).unwrap()
    }
}

/// Chaque machine a son disque par défaut : celui des autres n'est ni essayé, ni
/// compté en échec.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn each_service_goes_to_the_default_disks_of_its_machine() {
    let e = Essais::new().await;
    e.en_cluster().await;
    e.disque_de("coffre", "ici").await;
    e.disque_de("loin", "dsm01").await;
    e.sur("site", None, "").await;
    e.sur("base", Some("dsm01"), "").await;
    let noms: Vec<String> = e.coffre.a_copier(None).iter().map(nom_de).collect();
    assert_eq!(noms, ["m/site"]);
    e.copier("site").await.unwrap();
    let r = e.copier("base").await.unwrap_err();
    assert_eq!(r.code, "R1724");

    let l = e.ligne("site");
    assert_eq!(l["copies"].as_array().unwrap().len(), 1, "{l}");
    assert_eq!((&l["sans_copie"], &l["sur"]), (&json!(false), &Value::Null));
    let l = e.ligne("base");
    assert_eq!(l["copies"], json!([]), "{l}");
    assert_eq!(
        (&l["sans_copie"], &l["sur"]),
        (&json!(false), &json!("dsm01"))
    );
}

/// Le disque par défaut d'une autre machine ne garde rien des services d'ici.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn default_disk_of_another_machine_does_not_count() {
    let e = Essais::new().await;
    e.en_cluster().await;
    e.disque_de("loin", "dsm01").await;
    e.sur("site", None, "").await;
    assert!(e.coffre.a_copier(None).is_empty());
    assert_eq!(code(e.copier("site").await), "R1724");
    let l = e.ligne("site");
    assert!(l["sans_copie"] == true && l["copies"] == json!([]), "{l}");
}

/// Un témoin n'a pas de clé de copie : ce qu'il porte n'est pas sauvegardé, et
/// c'est dit.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn service_on_a_witness_is_said_not_saved() {
    let e = Essais::new().await;
    let mut r = e.en_cluster().await;
    r.machines[1].role = Role::Temoin;
    e.env.state.write(r.ecriture()).await.unwrap();
    e.disque_de("loin", "dsm01").await;
    e.sur("base", Some("dsm01"), "").await;
    let l = e.ligne("base");
    assert_eq!(l["sans_copie"], true, "{l}");
    let dit = l["avis"].as_str().unwrap();
    assert!(
        dit.contains("pas sauvegardé") && dit.contains("témoin"),
        "{dit}"
    );
}

/// Sa machine a changé : ce qui a été copié d'ici reste, et se voit ; rien ne se
/// recopie d'ici.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn moved_service_keeps_its_old_copies_in_view() {
    let e = Essais::new().await;
    e.en_cluster().await;
    e.disque_de("coffre", "ici").await;
    e.sur("base", None, "").await;
    e.copier("base").await.unwrap();
    e.sur("base", Some("dsm01"), "").await;
    assert!(e.coffre.a_copier(None).is_empty());
    let l = e.ligne("base");
    assert_eq!(l["copies"].as_array().unwrap().len(), 1, "{l}");
    assert!(l["copies"][0]["date"].is_u64(), "{l}");
    assert_eq!(l["sur"], "dsm01");
    assert!(e.hote.volumes.join("v/page").exists());
}

/// Un serveur remonté seul ne reprend que ses services : ceux des machines perdues qui
/// ont des volumes sont arrêtés et nommés, pour ne pas démarrer vides sans le dire.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remounted_server_leaves_the_services_of_others_alone() {
    for fondateur in [1, 2] {
        let e = Essais::new().await;
        let mut r: Registre = e.en_cluster().await;
        r.fondateur = fondateur;
        e.env.state.write(r.ecriture()).await.unwrap();
        e.sur("site", Some("ici"), "[sauvegarde]\nvers = [\"coffre\"]\n")
            .await;
        let v = e.hote.volumes.join("m_site/v");
        std::fs::create_dir_all(&v).unwrap();
        std::fs::write(v.join("page"), "bonjour").unwrap();
        e.copier("site").await.unwrap();
        e.sur("base", Some("dsm01"), "").await;
        // Sans `node` : chez celle qui a créé le cluster.
        e.sur("libre", None, "").await;
        e.etat_copie().await;
        let c = e.contenu(None).await;

        let neuf = Neuf::new().await;
        neuf.poser(&e, &c, true).await.unwrap();
        let m = neuf.demarrer().await;
        m.ring.unlock(&e.env.shares[..2]).unwrap();
        let par = Some("ruche restaurer --machine");
        assert_eq!(m.arrete("base").as_deref(), par);
        // D'ici, il attend sa copie ; chez le fondateur perdu, il est perdu avec lui.
        assert_eq!(m.arrete("libre").as_deref(), par, "fondateur {fondateur}");
        let (v, code) = m.suite(Value::Null).await;
        let seul = fondateur == 2;
        assert_eq!((code == 0, &v["rendus"]), (seul, &json!(1)), "{v}");
        // Sans `node`, il était chez le fondateur : perdu avec lui.
        let perdus = match seul {
            true => json!(["m/base", "m/libre"]),
            false => json!(["m/base"]),
        };
        assert_eq!(v["perdus"], perdus, "{v}");
        assert_eq!(m.lu("site").as_deref(), Some("bonjour"));
        // Le neuf a pris la place de celle qui a créé le cluster, pas ses services.
        let state = m.state.read();
        let p = m.state.placement(&state);
        let ici = |n: &str| match &state.get(&cle_de(n)).unwrap().value {
            Object::Service(s) => p.lance(&state, s),
            _ => unreachable!(),
        };
        assert_eq!(
            [ici("site"), ici("base"), ici("libre")],
            [true, false, fondateur == 1]
        );
        drop(state);
        // Sa nouvelle machine ne le lance pas vide : il attend ses volumes.
        let o = m.state.read().get(&cle_de("base")).unwrap().value.clone();
        let Object::Service(mut s) = o else {
            unreachable!()
        };
        s.node = Some("ici".parse().unwrap());
        m.ordre(Command::Put(Box::new(Object::Service(s)))).await;
        let vu = m.coffre.serveur();
        // La même commande lui rendra ses volumes, depuis le disque de sa machine.
        let attend = vu["sans_volumes"].as_array().unwrap();
        assert!(
            vu["cluster"] == true && attend.contains(&json!("m/base")),
            "{vu}"
        );
    }
}

/// Dans un cluster vivant, seuls les services de cette machine attendent leurs volumes
/// ici ; celui d'une machine sortie attend d'abord qu'on lui en choisisse une.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_services_placed_here_wait_for_their_volumes_here() {
    let e = Essais::new().await;
    e.en_cluster().await;
    let ns: NamespacePath = "m".parse().unwrap();
    for (nom, node, par) in [
        ("loin", "dsm01", "marie"),
        ("perdu", "partie", "node evict"),
        ("ici", "ici", "node evict"),
    ] {
        e.sur(nom, Some(node), "").await;
        let c = Command::stop(&ns, &nom.parse().unwrap(), par);
        e.env.state.write(c).await.unwrap();
    }
    let v = e.coffre.serveur();
    assert_eq!(v["sans_volumes"], json!(["m/ici"]), "{v}");
    assert_eq!(v["sans_machine"], json!(["m/perdu"]), "{v}");
    e.sur("perdu", Some("ici"), "").await;
    let v = e.coffre.serveur();
    assert_eq!(v["sans_volumes"], json!(["m/ici", "m/perdu"]), "{v}");
    assert_eq!(v["sans_machine"], json!([]), "{v}");
}

/// Une image faite sur une autre machine y est : la copie d'ici n'en vaut pas moins.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn local_image_missing_here_names_its_machine() {
    let e = Essais::new().await;
    e.en_cluster().await;
    let poser = async |nom: &str, node: Option<&str>| {
        let node = node.map_or(String::new(), |n| format!("node = \"{n}\"\n"));
        let h = "a".repeat(64);
        e.poser(&format!(
            "api = \"ruche/v1\"\nkind = \"service\"\nname = \"{nom}\"\nnamespace = \"m\"\n{node}[image]\nref = \"local/{nom}@sha256:{h}\"\n[resources]\ncpu = \"1\"\nmemory = \"64Mi\"\n[probe]\ntcp = true\nport = 80\n",
        ))
        .await;
    };
    poser("loin", Some("dsm01")).await;
    let copie = async || e.coffre.copier_etat().await.unwrap().remove(0);
    let f = copie().await;
    let i = f.resultat.unwrap();
    assert!(i.alertes.is_empty(), "{i:?}");
    let dit = f.infos.join("\n");
    assert!(
        dit.contains("« dsm01 »") && dit.contains("local/loin"),
        "{dit}"
    );
    poser("proche", None).await;
    let i = copie().await.resultat.unwrap();
    assert_eq!(i.alertes.len(), 1, "{i:?}");
    assert!(i.alertes[0].contains("local/proche"), "{i:?}");
}

fn nom_de(k: &ObjectKey) -> String {
    format!("{}/{}", k.namespace, k.name)
}

/// Ce que `ruche __coffre` dit en mourant peut nommer un fichier : montré à qui a
/// lancé la copie, jamais gardé.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn last_words_of_the_copy_process_are_never_kept() {
    use std::os::unix::fs::PermissionsExt;
    let e = Essais::new().await;
    e.fichiers("site", "").await;
    let programme = e.env.dir.path().join("mourant");
    let script = "#!/bin/sh\ntimeout 0.5 cat >/dev/null\necho dossier-intime >&2\nexit 3\n";
    std::fs::write(&programme, script).unwrap();
    std::fs::set_permissions(&programme, std::fs::Permissions::from_mode(0o755)).unwrap();
    let coffre = Coffre::new(
        e.env.state.clone(),
        e.env.ring.clone(),
        ici(&e.env, &e.local, &e.audit),
        Box::new(e.hote.clone()),
        Lanceur::Processus {
            programme,
            cgroup: None,
        },
        delais(),
    );
    let r = coffre.copier(&cle_de("site")).await.unwrap().remove(0);
    let r = r.resultat.unwrap_err();
    assert_eq!(r.code, "R1723");
    assert!(r.complet().contains("dossier-intime"), "{r:?}");
    let garde = format!("{:?}", coffre.suivis().lire());
    assert!(garde.contains("R1723"), "{garde}");
    assert!(
        !garde.contains("intime") && !r.to_string().contains("intime"),
        "{garde}"
    );
}
