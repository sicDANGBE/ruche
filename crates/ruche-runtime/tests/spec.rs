use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use ruche_core::{Cpu, Memory};
use ruche_image::ImageConfig;
use ruche_runtime::spec::{
    ALLOWED_CAPS, Confidentiel, ContainerConfig, FichierSecret, UidRange, VolumeMount, build_spec,
};
use ruche_runtime::{Runtime, seccomp};

fn image() -> ImageConfig {
    ImageConfig {
        env: vec![
            "PATH=/usr/bin".into(),
            "PGDATA=/var/lib/postgresql/data".into(),
        ],
        entrypoint: vec!["docker-entrypoint.sh".into()],
        cmd: vec!["postgres".into()],
        working_dir: Some("/srv".into()),
        user: Some("postgres".into()),
        ..ImageConfig::default()
    }
}

fn rootfs() -> tempfile::TempDir {
    let d = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(d.path().join("etc")).unwrap();
    std::fs::write(
        d.path().join("etc/passwd"),
        "root:x:0:0:root:/root:/bin/sh\npostgres:x:999:999::/var/lib/postgresql:/bin/bash\n",
    )
    .unwrap();
    std::fs::write(
        d.path().join("etc/group"),
        "root:x:0:\npostgres:x:999:\nssl-cert:x:101:postgres\n",
    )
    .unwrap();
    d
}

fn config(image: &ImageConfig) -> ContainerConfig<'_> {
    ContainerConfig {
        id: "db-1".into(),
        hostname: "db".into(),
        image,
        env: vec![
            ("PGDATA".into(), "/data".into()),
            ("POSTGRES_DB".into(), "n8n".into()),
        ],
        files: vec![("/run/secrets/db".into(), "jeton-fichier".into())],
        cpu: Cpu(500),
        memory: Memory(256 * 1024 * 1024),
        volumes: vec![VolumeMount {
            host: PathBuf::from("/var/lib/ruche/volumes/x/data"),
            target: "/data".into(),
        }],
    }
}

fn range() -> UidRange {
    UidRange::for_slot(1)
}

#[test]
fn rootfs_readonly() {
    let r = rootfs();
    let (s, _) = build_spec(&config(&image()), r.path(), range(), None).unwrap();
    assert!(s.readonly_rootfs);
    let tmp: Vec<_> = s.tmpfs.iter().map(|t| t.target.as_str()).collect();
    assert!(tmp.contains(&"/tmp") && tmp.contains(&"/run"), "{tmp:?}");
    assert!(s.tmpfs.iter().all(|t| t.size > 0), "tmpfs bornés");
}

#[test]
fn no_new_privs_set() {
    let r = rootfs();
    let (s, _) = build_spec(&config(&image()), r.path(), range(), None).unwrap();
    assert!(s.no_new_privs);
}

#[test]
fn caps_minimal() {
    let r = rootfs();
    let (s, _) = build_spec(&config(&image()), r.path(), range(), None).unwrap();
    assert_eq!(
        ALLOWED_CAPS,
        [
            "CHOWN",
            "DAC_OVERRIDE",
            "FOWNER",
            "SETUID",
            "SETGID",
            "NET_BIND_SERVICE",
            "KILL"
        ]
    );
    assert_eq!(
        s.capabilities,
        ALLOWED_CAPS
            .iter()
            .map(|c| c.to_string())
            .collect::<Vec<_>>()
    );
}

#[test]
fn userns_mapped_to_range() {
    let r = rootfs();
    let (s, _) = build_spec(&config(&image()), r.path(), range(), None).unwrap();
    assert_eq!(
        s.uid_range,
        UidRange {
            start: 165_536,
            len: 65_536
        }
    );
    assert_eq!(UidRange::for_slot(0).start, 100_000);
    let (a, b) = (UidRange::for_slot(3), UidRange::for_slot(4));
    assert_eq!(
        a.start + a.len,
        b.start,
        "plages contiguës sans recouvrement"
    );
    assert_eq!(s.host_uid(), 165_536 + 999, "uid 999 du conteneur → hôte");
}

#[test]
fn process_from_image_and_service() {
    let r = rootfs();
    let (s, c) = build_spec(
        &config(&image()),
        r.path(),
        range(),
        Some(Path::new("/run/ruche/netns/db-1")),
    )
    .unwrap();
    assert_eq!(s.args, vec!["docker-entrypoint.sh", "postgres"]);
    assert_eq!(s.cwd, "/srv");
    assert_eq!((s.uid, s.gid), (999, 999));
    assert_eq!(s.groups, vec![101]);
    assert!(
        c.env.contains(&"PGDATA=/data".to_string()),
        "le service écrase l'image"
    );
    assert!(c.env.contains(&"POSTGRES_DB=n8n".to_string()));
    assert!(c.env.contains(&"PATH=/usr/bin".to_string()));
    assert_eq!(c.env.iter().filter(|e| e.starts_with("PGDATA=")).count(), 1);
    assert_eq!(s.netns.as_deref(), Some(Path::new("/run/ruche/netns/db-1")));
    assert_eq!(s.mounts[0].target, "/data");
    assert!(!s.mounts[0].readonly);
    assert!(s.writable_paths.contains(&"/data".to_string()));
    assert_eq!(s.memory_max, 256 * 1024 * 1024);
    assert_eq!(s.cpu_millis, 500);
    assert!(s.pids_max > 0);
}

#[test]
fn unknown_user_refused() {
    let r = rootfs();
    let mut img = image();
    img.user = Some("ghost".into());
    let err = build_spec(&config(&img), r.path(), range(), None).unwrap_err();
    assert_eq!(err.code(), "R0402");
    img.user = Some("70000".into());
    let err = build_spec(&config(&img), r.path(), range(), None).unwrap_err();
    assert_eq!(err.code(), "R0402", "uid hors de la plage de 65 536");
}

#[test]
fn empty_command_refused() {
    let r = rootfs();
    let mut img = image();
    img.entrypoint.clear();
    img.cmd.clear();
    let err = build_spec(&config(&img), r.path(), range(), None).unwrap_err();
    assert_eq!(err.code(), "R0403");
}

#[test]
fn spec_roundtrips_as_json() {
    let r = rootfs();
    let (s, _) = build_spec(&config(&image()), r.path(), range(), None).unwrap();
    let back = serde_json::from_str(&serde_json::to_string(&s).unwrap()).unwrap();
    assert_eq!(s, back);
}

#[test]
fn seccomp_filter_denies_dangerous_syscalls() {
    for name in [
        "keyctl",
        "add_key",
        "bpf",
        "kexec_load",
        "init_module",
        "mount",
        "unshare",
        "ptrace",
        "io_uring_setup",
        "io_uring_enter",
        "io_uring_register",
    ] {
        assert!(seccomp::DENIED.contains(&name), "{name}");
    }
    let prog = seccomp::build_filter(seccomp::Profile::Normal).unwrap();
    assert!(!prog.is_empty());
}

/// Le noyau applique bien le refus, avec le filtre des applications comme avec
/// celui du traçage.
#[test]
#[allow(unsafe_code)]
fn io_uring_is_refused_by_the_kernel() {
    let setup = || {
        // SAFETY: un pointeur nul rend une erreur (EFAULT), sans rien écrire.
        let r = unsafe { libc::syscall(libc::SYS_io_uring_setup, 1, std::ptr::null::<u8>()) };
        assert_eq!(r, -1);
        std::io::Error::last_os_error().raw_os_error()
    };
    for profile in [seccomp::Profile::Normal, seccomp::Profile::Trace] {
        // Le filtre ne vaut que pour ce fil, qui finit avec lui.
        let refused = std::thread::spawn(move || {
            rustix::thread::set_no_new_privs(true).unwrap();
            for f in seccomp::build_filter(profile).unwrap() {
                seccompiler::apply_filter(&f).unwrap();
            }
            setup()
        });
        assert_eq!(refused.join().unwrap(), Some(libc::EPERM), "{profile:?}");
    }
}

#[test]
fn mounted_layers_are_read_from_mountinfo() {
    use ruche_runtime::rootfs::mounted_layers;
    let hex = "ab".repeat(32);
    let text = format!(
        "36 35 98:0 / / rw shared:1 - ext4 /dev/sda rw\n\
         90 36 7:0 /images/layers/sha256/{hex} /d/instances/web/l/0 ro,idmapped - ext4 /dev/loop0 rw\n\
         91 36 7:0 /images/layers/sha256/{hex}//deleted /d/debug/s1/l/0 ro - ext4 /dev/loop0 rw\n\
         92 36 7:0 /images/layers/sha256/court /x ro - ext4 /dev/loop0 rw\n\
         93 36 0:50 / /d/instances/web/rootfs ro - overlay overlay ro,lowerdir=/d/x\n"
    );
    let want = ["/d/instances/web/l/0", "/d/debug/s1/l/0"];
    assert_eq!(
        mounted_layers(&text),
        want.map(|at| (hex.clone(), at.into()))
    );
}

#[test]
fn duplicate_layers_keep_topmost() {
    use ruche_runtime::rootfs::unique_layers;
    use std::path::PathBuf;
    let p = |s: &str| PathBuf::from(s);
    assert_eq!(
        unique_layers(&[
            p("/l/c"),
            p("/l/empty"),
            p("/l/b"),
            p("/l/empty"),
            p("/l/a")
        ]),
        vec![p("/l/c"), p("/l/empty"), p("/l/b"), p("/l/a")]
    );
}

#[test]
fn add_tmpfs_is_bounded_and_writable() {
    let r = rootfs();
    let (mut s, _) = build_spec(&config(&image()), r.path(), range(), None).unwrap();
    ruche_runtime::spec::add_tmpfs(&mut s, "/var/cache/nginx", None);
    let t = s
        .tmpfs
        .iter()
        .find(|t| t.target == "/var/cache/nginx")
        .unwrap();
    assert_eq!(t.size, 64 * 1024 * 1024);
    assert!(s.writable_paths.iter().any(|p| p == "/var/cache/nginx"));
    // Une taille choisie remplace celle par défaut, `/tmp` compris.
    ruche_runtime::spec::add_tmpfs(&mut s, "/tmp", Some(200 << 20));
    let tmp: Vec<_> = s.tmpfs.iter().filter(|t| t.target == "/tmp").collect();
    assert_eq!(tmp.len(), 1);
    assert_eq!(tmp[0].size, 200 << 20);
}

#[test]
fn image_dir_owner_takes_topmost_layer_and_refuses_symlinks() {
    use std::os::unix::fs::{PermissionsExt, symlink};
    let top = tempfile::tempdir().unwrap();
    let bottom = tempfile::tempdir().unwrap();
    let d = bottom.path().join("var/lib/postgresql/data");
    std::fs::create_dir_all(&d).unwrap();
    std::fs::set_permissions(&d, std::fs::Permissions::from_mode(0o1777)).unwrap();
    let layers = vec![top.path().to_path_buf(), bottom.path().to_path_buf()];
    let (uid, gid, mode) =
        ruche_runtime::rootfs::image_dir_owner(&layers, "/var/lib/postgresql/data").unwrap();
    let me = std::fs::metadata(bottom.path()).unwrap();
    use std::os::unix::fs::MetadataExt;
    assert_eq!((uid, gid, mode), (me.uid(), me.gid(), 0o1777));

    // La couche du haut gagne.
    let t = top.path().join("var/lib/postgresql/data");
    std::fs::create_dir_all(&t).unwrap();
    std::fs::set_permissions(&t, std::fs::Permissions::from_mode(0o750)).unwrap();
    assert_eq!(
        ruche_runtime::rootfs::image_dir_owner(&layers, "/var/lib/postgresql/data")
            .unwrap()
            .2,
        0o750
    );

    // Absent, ou lien symbolique dans le chemin : rien.
    assert!(ruche_runtime::rootfs::image_dir_owner(&layers, "/nope").is_none());
    symlink("/etc", top.path().join("lien")).unwrap();
    assert!(ruche_runtime::rootfs::image_dir_owner(&layers, "/lien").is_none());
    assert!(ruche_runtime::rootfs::image_dir_owner(&layers, "/lien/x").is_none());
    assert!(ruche_runtime::rootfs::image_dir_owner(&layers, "/var/../etc").is_none());
}

/// Comme Docker : HOME vient de /etc/passwd (n8n écrit dans ~/.n8n).
#[test]
fn home_comes_from_passwd() {
    let r = rootfs();
    let (_, c) = build_spec(&config(&image()), r.path(), range(), None).unwrap();
    assert!(
        c.env.contains(&"HOME=/var/lib/postgresql".to_string()),
        "{:?}",
        c.env
    );

    let mut img = image();
    img.user = Some("4242".into());
    let (_, c) = build_spec(&config(&img), r.path(), range(), None).unwrap();
    assert!(c.env.contains(&"HOME=/".to_string()), "{:?}", c.env);

    let mut img = image();
    img.env.push("HOME=/ailleurs".into());
    let (_, c) = build_spec(&config(&img), r.path(), range(), None).unwrap();
    assert!(c.env.contains(&"HOME=/ailleurs".to_string()), "{:?}", c.env);
}

/// L'environnement porte les secrets résolus : il ne va jamais dans la
/// spécification, que le démon écrit sur le disque.
#[test]
fn spec_json_has_no_env() {
    let r = rootfs();
    let img = image();
    let mut cfg = config(&img);
    cfg.env.push(("TOKEN".into(), "jeton-secret".into()));
    let (s, c) = build_spec(&cfg, r.path(), range(), None).unwrap();
    let json = serde_json::to_value(&s).unwrap();
    assert!(json.get("env").is_none(), "{json}");
    assert!(!json.to_string().contains("jeton-"), "{json}");
    assert_eq!(c.fichiers[0].chemin, "/run/secrets/db");
    assert_eq!(c.fichiers[0].contenu, b"jeton-fichier");
    assert!(c.env.contains(&"TOKEN=jeton-secret".to_string()));
}

#[test]
fn secret_values_hidden_from_debug() {
    let c = Confidentiel {
        env: vec!["TOKEN=jeton-secret".into()],
        fichiers: vec![FichierSecret {
            chemin: "/run/secrets/x".into(),
            contenu: b"jeton-secret".to_vec(),
        }],
    };
    let d = format!("{c:?}");
    assert!(!d.contains("jeton-secret"), "{d}");
    let d = format!("{:?}", c.fichiers[0]);
    assert!(d.contains("/run/secrets/x") && !d.contains("106"), "{d}");
}

fn old_instance(state: &Path, id: &str, body: &str) -> PathBuf {
    let dir = state.join(id);
    std::fs::create_dir_all(&dir).unwrap();
    let f = dir.join("spec.json");
    std::fs::write(&f, body).unwrap();
    std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o644)).unwrap();
    f
}

/// Instances lancées par le jalon 1 : leur `spec.json` contient les secrets.
#[test]
fn purge_removes_env_from_old_spec() {
    let d = tempfile::tempdir().unwrap();
    let rt = Runtime::new(d.path(), "/sys/fs/cgroup/x", "/bin/false").unwrap();
    let f = old_instance(
        d.path(),
        "web-1",
        r#"{"id":"web-1","args":["/web"],"env":["TOKEN=jeton-secret"]}"#,
    );
    std::fs::create_dir(d.path().join("web-2")).unwrap();
    assert_eq!(rt.purger_specs(), 1);
    let v: serde_json::Value = serde_json::from_slice(&std::fs::read(&f).unwrap()).unwrap();
    assert_eq!(v, serde_json::json!({"id": "web-1", "args": ["/web"]}));
    let mode = std::fs::metadata(&f).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);
    assert_eq!(rt.purger_specs(), 0, "rien à refaire");
}

/// Un fichier tronqué peut encore contenir des secrets, et rien ne le relit.
#[test]
fn purge_deletes_unreadable_spec() {
    let d = tempfile::tempdir().unwrap();
    let rt = Runtime::new(d.path(), "/sys/fs/cgroup/x", "/bin/false").unwrap();
    let f = old_instance(d.path(), "web-1", r#"{"env":["TOKEN=jeton-sec"#);
    assert_eq!(rt.purger_specs(), 1);
    assert!(!f.exists());
}

/// L'utilisateur contrôlé à l'admission est celui qui tourne.
#[test]
fn checked_user_is_the_running_user() {
    let run = |passwd: &str, link: bool, user: &str| {
        let d = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(d.path().join("etc")).unwrap();
        let file = if link { "etc/passwd-" } else { "etc/passwd" };
        std::fs::write(d.path().join(file), passwd).unwrap();
        if link {
            // Suivi depuis l'hôte, ce lien donnerait le compte root de l'hôte.
            std::os::unix::fs::symlink("/etc/passwd-", d.path().join("etc/passwd")).unwrap();
        }
        let mut img = image();
        img.user = Some(user.into());
        let layers = ruche_image::RootfsLayers {
            lower_dirs: vec![d.path().to_owned()],
            config: img.clone(),
        };
        let p1 = ruche_image::check(&layers, &[], true).remove(0);
        let ran = build_spec(&config(&img), d.path(), range(), None);
        (p1.status, ran.ok().map(|(s, _)| s.uid))
    };
    use ruche_image::Status::{Manque, Ok};
    let short = "app:x:1000\napp:x:0:0::/:/bin/sh\n";
    assert_eq!(run(short, false, "app"), (Manque, Some(0)));
    let renamed = "root:x:1000:1000::/:/bin/sh\n";
    assert_eq!(run(renamed, true, "root"), (Ok, Some(1000)));
    assert_eq!(run(renamed, false, "absent"), (Manque, None));
    assert_eq!(run(renamed, false, "root:absent"), (Manque, None));
}
