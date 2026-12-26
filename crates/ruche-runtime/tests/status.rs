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
