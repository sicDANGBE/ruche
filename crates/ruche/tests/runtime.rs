//! Tests d'intégration du runtime : root, cgroup v2 et userns requis.
//! Lancés dans la VM par `scripts/it-vm.sh test -p ruche --test runtime`.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use ruche_core::{Cpu, Memory};
use ruche_image::ImageConfig;
use ruche_runtime::spec::{
    Confidentiel, ContainerConfig, ContainerSpec, FichierSecret, UidRange, build_spec,
};
use ruche_runtime::{InstanceStatus, Runtime};

const MIB: u64 = 1024 * 1024;
const CGROUP_ROOT: &str = "/sys/fs/cgroup/ruche-it";

fn bin() -> PathBuf {
    std::env::var_os("RUCHE_BIN")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(env!("CARGO_BIN_EXE_ruche")))
}

fn it() -> bool {
    std::env::var_os("RUCHE_IT").is_some()
}

struct Env {
    rt: Runtime,
    _state: tempfile::TempDir,
    rootfs: tempfile::TempDir,
    range: UidRange,
}

fn env() -> Env {
    let state = tempfile::tempdir().unwrap();
    let rt = Runtime::new(state.path().join("instances"), CGROUP_ROOT, bin()).unwrap();
    rt.prepare_cgroups().unwrap();
    let rootfs = tempfile::tempdir().unwrap();
    let r = rootfs.path();
    std::fs::set_permissions(r, std::fs::Permissions::from_mode(0o755)).unwrap();
    for d in ["proc", "dev", "sys", "tmp", "run", "etc", "data"] {
        std::fs::create_dir(r.join(d)).unwrap();
    }
    std::fs::write(r.join("etc/passwd"), "root:x:0:0:root:/root:/probe\n").unwrap();
    std::fs::write(r.join("etc/group"), "root:x:0:\n").unwrap();
    std::fs::copy(bin(), r.join("probe")).unwrap();
    std::fs::set_permissions(r.join("probe"), std::fs::Permissions::from_mode(0o755)).unwrap();
    Env {
        rt,
        _state: state,
        rootfs,
        range: UidRange::for_slot(1),
    }
}

impl Env {
    fn spec(&self, id: &str, args: &[&str]) -> ContainerSpec {
        let image = ImageConfig {
            entrypoint: vec!["/probe".into(), "__probe".into()],
            cmd: args.iter().map(|s| s.to_string()).collect(),
            ..ImageConfig::default()
        };
        let cfg = ContainerConfig {
            id: id.into(),
            hostname: id.into(),
            image: &image,
            env: vec![],
            files: vec![],
            cpu: Cpu(500),
            memory: Memory(128 * MIB),
            volumes: vec![],
        };
        build_spec(&cfg, self.rootfs.path(), self.range, None)
            .unwrap()
            .0
    }

    /// Donne `etc` au root du conteneur : seul Landlock ou la lecture seule peut alors bloquer.
    fn etc_owned_by_container_root(&self) {
        let p = self.rootfs.path().join("etc");
        std::os::unix::fs::chown(&p, Some(self.range.start), Some(self.range.start)).unwrap();
    }

    async fn wait_exit(&self, id: &str) -> Option<i32> {
        for _ in 0..200 {
            if let InstanceStatus::Exited(code) = self.rt.status(id) {
                let _ = self.rt.stop(id, Duration::from_secs(1)).await;
                return code;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("{id} ne s'est pas arrêté : {:?}", self.rt.status(id));
    }

    async fn run(&self, id: &str, spec: &ContainerSpec) -> Option<i32> {
        self.rt
            .create(spec, Confidentiel::default())
            .await
            .unwrap_or_else(|e| panic!("{id} : {e}"));
        self.wait_exit(id).await
    }
}

/// L'application écrit dans son journal pendant que le démon le borne.
#[tokio::test]
#[ignore = "root + cgroup v2 : lancé dans la VM (RUCHE_IT=1)"]
async fn log_stays_bounded_while_the_container_writes() {
    use std::os::unix::fs::MetadataExt;
    assert!(it());
    let e = env();
    let spec = e.spec("flood", &["flood", "60"]);
    e.rt.create(&spec, Confidentiel::default()).await.unwrap();
    let log = e.rt.log_path("flood");
    let code = loop {
        assert_eq!(e.rt.trim_logs(), Vec::<String>::new());
        if let InstanceStatus::Exited(code) = e.rt.status("flood") {
            break code;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    assert_eq!(code, Some(0));
    e.rt.trim_logs();
    let meta = std::fs::metadata(&log).unwrap();
    assert!(meta.len() > 60 * MIB, "{}", meta.len());
    assert!(meta.blocks() * 512 <= 17 * MIB, "{}", meta.blocks() * 512);
    let end = String::from_utf8(ruche_runtime::journal::tail(&log, 4096)).unwrap();
    assert!(end.ends_with("x\ndernier mot\nsuite\n"), "{end}");
    e.rt.stop("flood", Duration::from_secs(1)).await.unwrap();
}

fn host_uid(pid: u32) -> u32 {
    let s = std::fs::read_to_string(format!("/proc/{pid}/status")).unwrap();
    let line = s.lines().find(|l| l.starts_with("Uid:")).unwrap();
    line.split_whitespace().nth(1).unwrap().parse().unwrap()
}

fn cgroup_file(id: &str, file: &str) -> String {
    std::fs::read_to_string(Path::new(CGROUP_ROOT).join(id).join(file))
        .unwrap()
        .trim()
        .to_string()
}

#[tokio::test]
#[ignore = "root + cgroup v2 : lancé dans la VM (RUCHE_IT=1)"]
async fn probe_runs_and_exits_0() {
    assert!(it());
    let e = env();
    assert_eq!(
        e.run("exit-0", &e.spec("exit-0", &["exit", "0"])).await,
        Some(0)
    );
    assert_eq!(
        e.run("exit-3", &e.spec("exit-3", &["exit", "3"])).await,
        Some(3)
    );
}

#[tokio::test]
#[ignore = "root + cgroup v2 : lancé dans la VM (RUCHE_IT=1)"]
async fn bad_command_reported_at_create() {
    assert!(it());
    let e = env();
    let mut spec = e.spec("bad-cmd", &[]);
    spec.args = vec!["/nope".into()];
    let err =
        e.rt.create(&spec, Confidentiel::default())
            .await
            .unwrap_err();
    assert_eq!(err.code(), "R0405");
    assert!(err.to_string().contains("/nope"), "{err}");
}

#[tokio::test]
#[ignore = "root + cgroup v2 : lancé dans la VM (RUCHE_IT=1)"]
async fn container_root_is_unprivileged_on_host() {
    assert!(it());
    let e = env();
    let spec = e.spec("unpriv", &["sleep", "5"]);
    let pid = e.rt.create(&spec, Confidentiel::default()).await.unwrap();
    assert_eq!(e.rt.status("unpriv"), InstanceStatus::Running(pid));
    let procs = cgroup_file("unpriv", "cgroup.procs");
    for p in procs.lines() {
        assert_eq!(host_uid(p.parse().unwrap()), e.range.start, "pid {p}");
    }
    e.rt.stop("unpriv", Duration::from_secs(2)).await.unwrap();
}

#[tokio::test]
#[ignore = "root + cgroup v2 : lancé dans la VM (RUCHE_IT=1)"]
async fn seccomp_blocks_keyctl() {
    assert!(it());
    let e = env();
    assert_eq!(
        e.run("keyctl", &e.spec("keyctl", &["keyctl"])).await,
        Some(1),
        "EPERM attendu"
    );
}

#[tokio::test]
#[ignore = "root + cgroup v2 : lancé dans la VM (RUCHE_IT=1)"]
async fn landlock_blocks_write_outside_allowed() {
    assert!(it());
    let e = env();
    e.etc_owned_by_container_root();
    let mut spec = e.spec("ll-etc", &["write", "/etc/x"]);
    spec.readonly_rootfs = false;
    assert_eq!(
        e.run("ll-etc", &spec).await,
        Some(13),
        "EACCES attendu (Landlock)"
    );
    let mut spec = e.spec("ll-tmp", &["write", "/tmp/x"]);
    spec.readonly_rootfs = false;
    assert_eq!(
        e.run("ll-tmp", &spec).await,
        Some(0),
        "/tmp reste inscriptible"
    );
}

#[tokio::test]
#[ignore = "root + cgroup v2 : lancé dans la VM (RUCHE_IT=1)"]
async fn rootfs_write_fails() {
    assert!(it());
    let e = env();
    e.etc_owned_by_container_root();
    let mut spec = e.spec("ro-etc", &["write", "/etc/x"]);
    spec.writable_paths.push("/etc".into());
    assert_eq!(e.run("ro-etc", &spec).await, Some(30), "EROFS attendu");
}

#[tokio::test]
#[ignore = "root + cgroup v2 : lancé dans la VM (RUCHE_IT=1)"]
async fn hot_resize_memory() {
    assert!(it());
    let e = env();
    let pid =
        e.rt.create(&e.spec("resize", &["sleep", "10"]), Confidentiel::default())
            .await
            .unwrap();
    assert_eq!(cgroup_file("resize", "memory.max"), (128 * MIB).to_string());
    e.rt.set_resources("resize", Cpu(1000), Memory(256 * MIB))
        .unwrap();
    assert_eq!(cgroup_file("resize", "memory.max"), (256 * MIB).to_string());
    assert_eq!(cgroup_file("resize", "cpu.max"), "100000 100000");
    assert_eq!(
        e.rt.status("resize"),
        InstanceStatus::Running(pid),
        "sans redémarrage"
    );
    e.rt.stop("resize", Duration::from_secs(2)).await.unwrap();
}

#[tokio::test]
#[ignore = "root + cgroup v2 : lancé dans la VM (RUCHE_IT=1)"]
async fn resize_below_usage_refused() {
    assert!(it());
    let e = env();
    e.rt.create(
        &e.spec("below", &["alloc", "40", "10"]),
        Confidentiel::default(),
    )
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_secs(2)).await;
    let err =
        e.rt.set_resources("below", Cpu(500), Memory(8 * MIB))
            .unwrap_err();
    assert_eq!(err.code(), "R0410", "{err}");
    assert_eq!(
        cgroup_file("below", "memory.max"),
        (128 * MIB).to_string(),
        "limite inchangée"
    );
    e.rt.stop("below", Duration::from_secs(2)).await.unwrap();
}

#[tokio::test]
#[ignore = "root + cgroup v2 : lancé dans la VM (RUCHE_IT=1)"]
async fn stop_forwards_sigterm_and_records_exit() {
    assert!(it());
    let e = env();
    e.rt.create(&e.spec("stop", &["sleep", "60"]), Confidentiel::default())
        .await
        .unwrap();
    e.rt.stop("stop", Duration::from_secs(5)).await.unwrap();
    assert_eq!(e.rt.status("stop"), InstanceStatus::Exited(Some(128 + 15)));
}

#[tokio::test]
#[ignore = "root + cgroup v2 : lancé dans la VM (RUCHE_IT=1)"]
async fn image_layers_idmapped_and_shared() {
    use std::os::unix::fs::MetadataExt;
    assert!(it());
    let e = env();
    // Deux « couches » possédées par root hôte, comme le magasin d'images.
    let store = tempfile::tempdir().unwrap();
    let (bottom, top) = (store.path().join("bottom"), store.path().join("top"));
    std::fs::create_dir_all(bottom.join("etc")).unwrap();
    std::fs::create_dir_all(top.join("etc")).unwrap();
    std::fs::copy(bin(), bottom.join("probe")).unwrap();
    std::fs::set_permissions(bottom.join("probe"), std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::write(bottom.join("etc/passwd"), "root:x:0:0:root:/root:/probe\n").unwrap();
    std::fs::write(bottom.join("etc/secret"), "s").unwrap();
    std::fs::set_permissions(
        bottom.join("etc/secret"),
        std::fs::Permissions::from_mode(0o600),
    )
    .unwrap();
    std::fs::write(bottom.join("etc/gone"), "g").unwrap();
    let app = bottom.join("etc/app");
    std::fs::create_dir(&app).unwrap();
    std::fs::write(app.join("un.conf"), "image").unwrap();
    std::fs::write(app.join("deux.conf"), "image").unwrap();
    std::fs::set_permissions(&app, std::fs::Permissions::from_mode(0o750)).unwrap();
    std::os::unix::fs::chown(&app, Some(7), Some(7)).unwrap();
    std::os::unix::fs::symlink("app", bottom.join("etc/lien")).unwrap();
    // Marqueur de suppression overlay dans la couche du haut.
    let st = std::process::Command::new("mknod")
        .arg(top.join("etc/gone"))
        .args(["c", "0", "0"])
        .status()
        .unwrap();
    assert!(st.success());

    let inst = tempfile::tempdir().unwrap();
    std::fs::set_permissions(inst.path(), std::fs::Permissions::from_mode(0o711)).unwrap();
    let rootfs = ruche_runtime::rootfs::mount_rootfs(
        &bin(),
        inst.path(),
        &[top.clone(), bottom.clone()],
        e.range,
        &["/data".into()],
        &[
            ("/etc/app/un.conf".into(), "ruche".into()),
            ("/etc/neuf/x".into(), "y".into()),
        ]
        .into(),
    )
    .unwrap();
    // Un réglage remplace le fichier du même nom ; ses voisins, le
    // propriétaire et le mode du dossier restent ceux de l'image.
    let read = |p: &str| std::fs::read_to_string(rootfs.join(p)).unwrap();
    assert_eq!(read("etc/app/un.conf"), "ruche");
    assert_eq!(read("etc/app/deux.conf"), "image");
    assert_eq!(read("etc/neuf/x"), "y");
    let app = std::fs::metadata(rootfs.join("etc/app")).unwrap();
    assert_eq!((app.uid(), app.mode() & 0o777), (e.range.start + 7, 0o750));
    let un = std::fs::metadata(rootfs.join("etc/app/un.conf")).unwrap();
    assert_eq!((un.uid(), un.mode() & 0o777), (e.range.start, 0o644));
    let meta = std::fs::metadata(rootfs.join("etc/secret")).unwrap();
    assert_eq!(
        meta.uid(),
        e.range.start,
        "uid 0 de l'image → début de plage sur l'hôte"
    );
    assert_eq!(
        std::fs::metadata(bottom.join("etc/secret")).unwrap().uid(),
        0,
        "couche partagée intacte"
    );
    assert!(
        !rootfs.join("etc/gone").exists(),
        "marqueur de suppression appliqué"
    );
    assert!(
        rootfs.join("data").is_dir(),
        "point de montage du volume fourni par le squelette"
    );

    let image = ImageConfig {
        entrypoint: vec![
            "/probe".into(),
            "__probe".into(),
            "read".into(),
            "/etc/secret".into(),
        ],
        ..ImageConfig::default()
    };
    let cfg = ContainerConfig {
        id: "idmap".into(),
        hostname: "idmap".into(),
        image: &image,
        env: vec![],
        files: vec![],
        cpu: Cpu(500),
        memory: Memory(128 * MIB),
        volumes: vec![],
    };
    let (spec, _) = build_spec(&cfg, &rootfs, e.range, None).unwrap();
    assert_eq!(
        e.run("idmap", &spec).await,
        Some(0),
        "le root du conteneur lit son fichier 0600"
    );
    ruche_runtime::rootfs::unmount_rootfs(inst.path()).unwrap();

    // Un lien ou un dossier de l'image n'est jamais masqué.
    for (bad, why) in [("/etc/lien/x", "/etc/lien"), ("/etc/app", "/etc/app")] {
        let inst = tempfile::tempdir().unwrap();
        let files = [(bad.to_owned(), String::new())].into();
        let r = ruche_runtime::rootfs::mount_rootfs(
            &bin(),
            inst.path(),
            std::slice::from_ref(&bottom),
            e.range,
            &[],
            &files,
        );
        let e = r.unwrap_err().to_string();
        assert!(e.contains(why), "{e}");
    }
}

/// Système de fichiers ext4 jetable avec la fonction `encrypt`.
struct Ext4 {
    mnt: tempfile::TempDir,
    _img: tempfile::TempDir,
}

impl Drop for Ext4 {
    fn drop(&mut self) {
        let _ = std::process::Command::new("umount")
            .arg(self.mnt.path())
            .status();
    }
}

fn ext4() -> Ext4 {
    let img = tempfile::tempdir().unwrap();
    let file = img.path().join("fs.img");
    let ok = |c: &mut std::process::Command| assert!(c.status().unwrap().success(), "{c:?}");
    ok(std::process::Command::new("truncate")
        .args(["-s", "64M"])
        .arg(&file));
    ok(std::process::Command::new("mkfs.ext4")
        .args(["-q", "-O", "encrypt"])
        .arg(&file));
    let mnt = tempfile::tempdir().unwrap();
    ok(std::process::Command::new("mount")
        .args(["-o", "loop"])
        .arg(&file)
        .arg(mnt.path()));
    std::fs::set_permissions(mnt.path(), std::fs::Permissions::from_mode(0o711)).unwrap();
    Ext4 { mnt, _img: img }
}

#[tokio::test]
#[ignore = "root + cgroup v2 : lancé dans la VM (RUCHE_IT=1)"]
async fn volume_unreadable_without_key() {
    use ruche_runtime::volume::{add_key, ensure_volume, remove_key};
    assert!(it());
    let fs = ext4();
    let key = [7u8; 64];
    let id = add_key(fs.mnt.path(), &key).unwrap();
    let range = UidRange::for_slot(1);
    let vol = ensure_volume(&fs.mnt.path().join("volumes"), "e/data", "pg", &id, range).unwrap();
    std::fs::write(vol.join("secret.txt"), "contenu clair").unwrap();
    assert_eq!(
        ensure_volume(&fs.mnt.path().join("volumes"), "e/data", "pg", &id, range).unwrap(),
        vol,
        "idempotent"
    );
    remove_key(fs.mnt.path(), &id).unwrap();
    // Sans clé : noms chiffrés, contenu inaccessible.
    let names: Vec<String> = std::fs::read_dir(&vol)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(names.len(), 1);
    assert_ne!(names[0], "secret.txt", "nom chiffré");
    assert!(
        std::fs::read(vol.join(&names[0])).is_err(),
        "contenu illisible"
    );
    // Avec la clé : de nouveau lisible.
    assert_eq!(add_key(fs.mnt.path(), &key).unwrap(), id);
    assert_eq!(
        std::fs::read_to_string(vol.join("secret.txt")).unwrap(),
        "contenu clair"
    );
}

#[tokio::test]
#[ignore = "root + cgroup v2 : lancé dans la VM (RUCHE_IT=1)"]
async fn container_writes_its_encrypted_volume() {
    use ruche_runtime::spec::VolumeMount;
    use ruche_runtime::volume::{add_key, ensure_volume};
    assert!(it());
    let e = env();
    let fs = ext4();
    let id = add_key(fs.mnt.path(), &[9u8; 64]).unwrap();
    let vol = ensure_volume(&fs.mnt.path().join("volumes"), "e/data", "pg", &id, e.range).unwrap();
    let image = ImageConfig {
        entrypoint: vec![
            "/probe".into(),
            "__probe".into(),
            "write".into(),
            "/data/x".into(),
        ],
        ..ImageConfig::default()
    };
    let cfg = ContainerConfig {
        id: "vol".into(),
        hostname: "vol".into(),
        image: &image,
        env: vec![],
        files: vec![],
        cpu: Cpu(500),
        memory: Memory(128 * MIB),
        volumes: vec![VolumeMount {
            host: vol.clone(),
            target: "/data".into(),
        }],
    };
    let (spec, _) = build_spec(&cfg, e.rootfs.path(), e.range, None).unwrap();
    assert_eq!(
        e.run("vol", &spec).await,
        Some(0),
        "le root du conteneur écrit dans son volume"
    );
    assert!(vol.join("x").exists());
}

/// nginx écrit dans `/var/log/nginx/error.log -> /dev/stderr` : rouvrir sa
/// sortie doit marcher pour un utilisateur non root, malgré Landlock.
#[tokio::test]
#[ignore = "root + cgroup v2 : lancé dans la VM (RUCHE_IT=1)"]
async fn payload_can_reopen_its_output() {
    assert!(it());
    let e = env();
    let image = ImageConfig {
        entrypoint: vec!["/probe".into(), "__probe".into()],
        cmd: vec!["write".into(), "/dev/stderr".into()],
        user: Some("1000".into()),
        ..ImageConfig::default()
    };
    let cfg = ContainerConfig {
        id: "reopen".into(),
        hostname: "reopen".into(),
        image: &image,
        env: vec![],
        files: vec![],
        cpu: Cpu(500),
        memory: Memory(128 * MIB),
        volumes: vec![],
    };
    let (spec, _) = build_spec(&cfg, e.rootfs.path(), e.range, None).unwrap();
    assert_eq!(spec.uid, 1000);
    assert_eq!(e.run("reopen", &spec).await, Some(0), "EACCES ?");
    let out = std::fs::read(e.rt.log_path("reopen")).unwrap();
    assert!(out.ends_with(b"x"), "{:?}", String::from_utf8_lossy(&out));
}

/// `ruche server` est « subreaper » : l'init d'un conteneur fini lui revient.
/// Le runtime doit le ramasser, sinon un zombie reste par instance terminée.
#[tokio::test]
#[ignore = "root + cgroup v2 : lancé dans la VM (RUCHE_IT=1)"]
async fn exited_init_is_reaped() {
    assert!(it());
    nix::sys::prctl::set_child_subreaper(true).unwrap();
    let e = env();
    let spec = e.spec("reap", &["exit", "0"]);
    let pid = e.rt.create(&spec, Confidentiel::default()).await.unwrap();
    for _ in 0..200 {
        if matches!(e.rt.status("reap"), InstanceStatus::Exited(_)) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let _ = e.rt.status("reap");
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap_or_default();
    assert!(
        stat.is_empty() || !stat.contains(") Z "),
        "init {pid} encore zombie : {stat}"
    );
}

fn secret_file() -> Confidentiel {
    Confidentiel {
        fichiers: vec![FichierSecret {
            chemin: "/run/secrets/db".into(),
            contenu: b"jeton-42".to_vec(),
        }],
        env: vec![],
    }
}

/// Lisible par le seul utilisateur de l'application, et non modifiable.
#[tokio::test]
#[ignore = "root + cgroup v2 : lancé dans la VM (RUCHE_IT=1)"]
async fn secret_file_mode_0400_owned_by_user() {
    assert!(it());
    let e = env();
    for uid in [0, 1000] {
        for (i, (args, want)) in [
            (["secret", "/run/secrets/db", "jeton-42"], 0),
            (["write", "/run/secrets/db", ""], 30),
            (["write", "/run/secrets/autre", ""], 30),
        ]
        .into_iter()
        .enumerate()
        {
            let id = format!("sec-{uid}-{i}");
            let args: Vec<&str> = args.into_iter().filter(|a| !a.is_empty()).collect();
            let mut spec = e.spec(&id, &args);
            (spec.uid, spec.gid) = (uid, uid);
            e.rt.create(&spec, secret_file()).await.unwrap();
            assert_eq!(e.wait_exit(&id).await, Some(want), "uid {uid}, {args:?}");
        }
    }
}

#[tokio::test]
#[ignore = "root + cgroup v2 : lancé dans la VM (RUCHE_IT=1)"]
async fn secret_file_absent_from_host_view() {
    assert!(it());
    let e = env();
    let spec = e.spec("sec-host", &["sleep", "5"]);
    e.rt.create(&spec, secret_file()).await.unwrap();
    assert!(!e.rootfs.path().join("run/secrets").exists());
    let json =
        std::fs::read_to_string(e.rt.log_path("sec-host").with_file_name("spec.json")).unwrap();
    assert!(!json.contains("jeton-42"));
    e.rt.stop("sec-host", Duration::from_secs(2)).await.unwrap();
}

/// Un vidage mémoire écrirait les secrets sur le disque de l'hôte.
#[tokio::test]
#[ignore = "root + cgroup v2 : lancé dans la VM (RUCHE_IT=1)"]
async fn core_dump_limit_is_zero() {
    assert!(it());
    let e = env();
    assert_eq!(e.run("core", &e.spec("core", &["core"])).await, Some(0));
}

/// Lance un programme dans l'instance `id` ; renvoie son code et sa sortie.
async fn exec(rt: &Runtime, id: &str, args: &[&str]) -> (i32, String) {
    let args: Vec<String> = ["/probe", "__probe"]
        .iter()
        .chain(args)
        .map(|s| (*s).to_owned())
        .collect();
    let (mut input, mut run) = rt.exec(id, &args, true).unwrap();
    input.close().await.unwrap();
    let mut out = Vec::new();
    let mut buf = [0u8; 4096];
    while let Ok(n @ 1..) = run.read(&mut buf).await {
        out.extend_from_slice(&buf[..n]);
    }
    let code = run
        .wait()
        .await
        .unwrap_or_else(|e| panic!("{args:?} : {e}"));
    (code, String::from_utf8(out).unwrap().trim().to_owned())
}

/// Un programme lancé dans une instance a ses droits, ses limites et sa vue,
/// et rien de plus.
#[tokio::test]
#[ignore = "root + cgroup v2 : lancé dans la VM (RUCHE_IT=1)"]
async fn exec_is_confined_like_the_application() {
    assert!(it());
    let e = env();
    e.etc_owned_by_container_root();
    for uid in [0, 1000] {
        let id = format!("exec-{uid}");
        let mut spec = e.spec(&id, &["sleep", "600"]);
        (spec.uid, spec.gid) = (uid, uid);
        spec.readonly_rootfs = false;
        spec.exec_env = vec!["MODE=test".into()];
        e.rt.create(&spec, secret_file()).await.unwrap();

        // Comparé à ce que voit l'application elle-même.
        let mut same = e.spec(&format!("temoin-{uid}"), &["caps"]);
        (same.uid, same.gid) = (uid, uid);
        assert_eq!(e.run(&same.id, &same).await, Some(0));
        let log = std::fs::read_to_string(e.rt.log_path(&same.id)).unwrap();
        assert_eq!(exec(&e.rt, &id, &["caps"]).await, (0, log.trim().into()));

        assert_eq!(exec(&e.rt, &id, &["uid"]).await, (0, uid.to_string()));
        assert_eq!(exec(&e.rt, &id, &["exit", "3"]).await.0, 3);
        assert_eq!(exec(&e.rt, &id, &["env", "MODE"]).await.1, "test");
        assert_eq!(
            exec(&e.rt, &id, &["cat", "/run/secrets/db"]).await.1,
            "jeton-42"
        );
        assert_eq!(exec(&e.rt, &id, &["keyctl"]).await.0, 1, "seccomp");
        assert_eq!(
            exec(&e.rt, &id, &["core"]).await.0,
            0,
            "pas de vidage mémoire"
        );
        assert_eq!(
            exec(&e.rt, &id, &["write", "/etc/x"]).await.0,
            13,
            "Landlock"
        );
        assert_eq!(exec(&e.rt, &id, &["write", "/tmp/x"]).await.0, 0);
        assert_eq!(
            exec(&e.rt, &id, &["read", "/tmp/x"]).await.0,
            0,
            "mêmes montages"
        );
        // Mêmes processus : l'init, l'application, et lui-même.
        let pids = exec(&e.rt, &id, &["pids"]).await.1;
        assert_eq!(pids.split(' ').count(), 3, "{pids}");
        // Même cgroup, et aucun reste.
        assert_eq!(cgroup_file(&id, "cgroup.procs").lines().count(), 2);
        assert!(matches!(e.rt.status(&id), InstanceStatus::Running(_)));
        e.rt.stop(&id, Duration::from_secs(1)).await.unwrap();
    }
}

#[tokio::test]
#[ignore = "root + cgroup v2 : lancé dans la VM (RUCHE_IT=1)"]
async fn exec_counts_in_the_limits_of_the_instance() {
    assert!(it());
    let e = env();
    let spec = e.spec("exec-mem", &["sleep", "600"]);
    e.rt.create(&spec, Confidentiel::default()).await.unwrap();
    let (code, _) = exec(&e.rt, "exec-mem", &["alloc", "300", "1"]).await;
    assert_eq!(code, 137, "tué par la limite de 128 Mio");
    e.rt.stop("exec-mem", Duration::from_secs(1)).await.unwrap();
}

#[tokio::test]
#[ignore = "root + cgroup v2 : lancé dans la VM (RUCHE_IT=1)"]
async fn exec_says_what_is_missing() {
    assert!(it());
    let e = env();
    let run = |id: &str, cmd: &str| e.rt.exec(id, &[cmd.to_owned()], false);
    let spec = e.spec("exec-ko", &["sleep", "600"]);
    e.rt.create(&spec, Confidentiel::default()).await.unwrap();
    let (_input, r) = run("exec-ko", "/absent").unwrap();
    let err = r.wait().await.unwrap_err();
    assert_eq!(err.code(), "R0408");
    assert!(err.to_string().contains("/absent"), "{err}");
    e.rt.stop("exec-ko", Duration::from_secs(1)).await.unwrap();
    assert_eq!(run("exec-ko", "/probe").unwrap_err().code(), "R0406");
}

/// Des données coupées en route ne passent jamais pour complètes : le
/// programme est tué, il ne voit pas de fin de fichier.
#[tokio::test]
#[ignore = "root + cgroup v2 : lancé dans la VM (RUCHE_IT=1)"]
async fn exec_input_is_whole_or_the_program_is_killed() {
    assert!(it());
    let e = env();
    let spec = e.spec("exec-in", &["sleep", "600"]);
    e.rt.create(&spec, Confidentiel::default()).await.unwrap();
    let args = |p: &str| ["/probe", "__probe", "recevoir", p].map(str::to_owned);
    let block = vec![7u8; 1 << 20];

    let (mut input, r) = e.rt.exec("exec-in", &args("/tmp/entier"), false).unwrap();
    for _ in 0..8 {
        input.write(&block).await.unwrap();
    }
    input.close().await.unwrap();
    assert_eq!(r.wait().await.unwrap(), 0);
    let size = async |p: &str| exec(&e.rt, "exec-in", &["octets", p]).await;
    assert_eq!(size("/tmp/entier").await, (0, (8 << 20).to_string()));

    let (mut input, r) = e.rt.exec("exec-in", &args("/tmp/coupe"), false).unwrap();
    input.write(&block).await.unwrap();
    drop(input);
    let err = r.wait().await.unwrap_err();
    assert!(err.to_string().contains("interrompu"), "{err}");
    assert_eq!(size("/tmp/coupe").await.0, 2, "ENOENT");
    assert_eq!(cgroup_file("exec-in", "cgroup.procs").lines().count(), 2);

    // Un programme qui ne lit pas tout finit quand même.
    let sortie = ["/probe", "__probe", "exit", "4"].map(str::to_owned);
    let (mut input, r) = e.rt.exec("exec-in", &sortie, false).unwrap();
    while input.write(&block).await.is_ok() {}
    assert_eq!(r.wait().await.unwrap(), 4);
    e.rt.stop("exec-in", Duration::from_secs(1)).await.unwrap();
}
