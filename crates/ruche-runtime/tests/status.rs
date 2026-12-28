use ruche_runtime::{InstanceStatus, Runtime};

#[test]
fn status_unknown_when_cgroup_unreadable() {
    let state = tempfile::tempdir().unwrap();
    let cg = tempfile::tempdir().unwrap();
    let rt = Runtime::new(state.path(), cg.path(), "/bin/false").unwrap();
    // Ni cgroup ni trace : inconnu, jamais « arrêté » par supposition.
    assert_eq!(rt.status("web-1"), InstanceStatus::Unknown);
    // cgroup présent mais illisible.
    std::fs::create_dir_all(cg.path().join("web-1/cgroup.procs")).unwrap();
    assert_eq!(rt.status("web-1"), InstanceStatus::Unknown);
}

#[test]
fn instance_of_an_earlier_boot_is_over() {
    let state = tempfile::tempdir().unwrap();
    let cg = tempfile::tempdir().unwrap();
    let rt = Runtime::new(state.path(), cg.path(), "/bin/false").unwrap();
    let dir = rt.prepare_instance("web-1").unwrap();
    // Même démarrage : sans cgroup ni code de sortie, on ne sait pas.
    std::fs::write(dir.join("exit"), "").unwrap();
    assert_eq!(rt.status("web-1"), InstanceStatus::Unknown);
    // Coupure de courant : aucun processus n'a pu y survivre.
    std::fs::write(dir.join("boot"), "un-autre-demarrage\n").unwrap();
    assert_eq!(rt.status("web-1"), InstanceStatus::Exited(None));
    // Fichier perdu dans la coupure, ou instance d'une version antérieure.
    std::fs::write(dir.join("boot"), "").unwrap();
    assert_eq!(rt.status("web-1"), InstanceStatus::Unknown);
}

#[test]
fn instance_without_cgroup_nor_init_is_over() {
    let state = tempfile::tempdir().unwrap();
    let cg = tempfile::tempdir().unwrap();
    let rt = Runtime::new(state.path(), cg.path(), "/bin/false").unwrap();
    let dir = state.path().join("web-1");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("exit"), "").unwrap();
    // Lancement en cours : pas encore de pid.
    std::fs::write(dir.join("pid"), "").unwrap();
    assert_eq!(rt.status("web-1"), InstanceStatus::Unknown);
    // Ce pid est mort, et les autres processus du conteneur avec lui.
    let mut dead = std::process::Command::new("true").spawn().unwrap();
    dead.wait().unwrap();
    std::fs::write(dir.join("pid"), dead.id().to_string()).unwrap();
    assert_eq!(rt.status("web-1"), InstanceStatus::Exited(None));
    // Repris par un autre programme : ce n'est plus l'instance.
    std::fs::write(dir.join("pid"), std::process::id().to_string()).unwrap();
    assert_eq!(rt.status("web-1"), InstanceStatus::Exited(None));
}

/// `ruche` tué pendant une création : le dossier reste, sans rien dedans.
#[test]
fn interrupted_creation_never_ran() {
    let state = tempfile::tempdir().unwrap();
    let cg = tempfile::tempdir().unwrap();
    let rt = Runtime::new(state.path(), cg.path(), "/bin/false").unwrap();
    assert!(
        !rt.never_launched("web-1"),
        "aucun dossier : on ne sait pas"
    );
    let dir = rt.prepare_instance("web-1").unwrap();
    assert!(rt.never_launched("web-1"));
    // L'état brut reste prudent : une création en cours a la même allure.
    assert_eq!(rt.status("web-1"), InstanceStatus::Unknown);

    // Son assistant travaille encore.
    let mut helper = std::process::Command::new("sh")
        .args(["-c", "read _; exit", "__run"])
        .arg(&dir)
        .stdin(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    assert!(
        rt.never_launched("web-1"),
        "`sh -c …` n'est pas un assistant"
    );
    helper.kill().unwrap();
    helper.wait().unwrap();
    let script = state.path().join("__run");
    std::fs::write(&script, "read _\n").unwrap();
    let mut helper = std::process::Command::new("sh")
        .arg("__run")
        .arg(&dir)
        .current_dir(state.path())
        .stdin(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    assert!(!rt.never_launched("web-1"));
    helper.kill().unwrap();
    helper.wait().unwrap();
    assert!(rt.never_launched("web-1"));

    // Un pid noté, un cgroup ou un autre démarrage : ce n'est plus ce cas.
    std::fs::write(dir.join("pid"), "").unwrap();
    assert!(!rt.never_launched("web-1"));
    std::fs::remove_file(dir.join("pid")).unwrap();
    std::fs::create_dir(cg.path().join("web-1")).unwrap();
    assert!(!rt.never_launched("web-1"));
    std::fs::remove_dir(cg.path().join("web-1")).unwrap();
    std::fs::write(dir.join("boot"), "").unwrap();
    assert!(!rt.never_launched("web-1"));
}

#[test]
fn status_reads_exit_code_and_pid() {
    let state = tempfile::tempdir().unwrap();
    let cg = tempfile::tempdir().unwrap();
    let rt = Runtime::new(state.path(), cg.path(), "/bin/false").unwrap();
    std::fs::create_dir_all(cg.path().join("web-1")).unwrap();
    std::fs::create_dir_all(state.path().join("web-1")).unwrap();
    std::fs::write(cg.path().join("web-1/cgroup.procs"), "").unwrap();
    std::fs::write(state.path().join("web-1/exit"), "3").unwrap();
    assert_eq!(rt.status("web-1"), InstanceStatus::Exited(Some(3)));
    std::fs::write(cg.path().join("web-1/cgroup.procs"), "41\n42\n").unwrap();
    std::fs::write(state.path().join("web-1/pid"), "42").unwrap();
    assert_eq!(rt.status("web-1"), InstanceStatus::Running(42));
}

#[tokio::test]
async fn invalid_id_refused() {
    let state = tempfile::tempdir().unwrap();
    let rt = Runtime::new(state.path(), "/nonexistent", "/bin/false").unwrap();
    let err = rt
        .stop("../etc", std::time::Duration::from_secs(1))
        .await
        .unwrap_err();
    assert_eq!(err.code(), "R0407");
}
