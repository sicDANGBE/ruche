use std::path::{Path, PathBuf};

use ruche_core::{Cpu, Memory};
use ruche_image::ImageConfig;
use ruche_runtime::seccomp;
use ruche_runtime::spec::{ALLOWED_CAPS, ContainerConfig, UidRange, VolumeMount, build_spec};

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
        stop_signal: None,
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
    let s = build_spec(&config(&image()), r.path(), range(), None).unwrap();
    assert!(s.readonly_rootfs);
    let tmp: Vec<_> = s.tmpfs.iter().map(|t| t.target.as_str()).collect();
    assert!(tmp.contains(&"/tmp") && tmp.contains(&"/run"), "{tmp:?}");
    assert!(s.tmpfs.iter().all(|t| t.size > 0), "tmpfs bornés");
}

#[test]
fn no_new_privs_set() {
    let r = rootfs();
    let s = build_spec(&config(&image()), r.path(), range(), None).unwrap();
    assert!(s.no_new_privs);
}

#[test]
fn caps_minimal() {
    let r = rootfs();
    let s = build_spec(&config(&image()), r.path(), range(), None).unwrap();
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
    let s = build_spec(&config(&image()), r.path(), range(), None).unwrap();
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
    let s = build_spec(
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
        s.env.contains(&"PGDATA=/data".to_string()),
        "le service écrase l'image"
    );
    assert!(s.env.contains(&"POSTGRES_DB=n8n".to_string()));
    assert!(s.env.contains(&"PATH=/usr/bin".to_string()));
    assert_eq!(s.env.iter().filter(|e| e.starts_with("PGDATA=")).count(), 1);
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
    let s = build_spec(&config(&image()), r.path(), range(), None).unwrap();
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
    ] {
        assert!(seccomp::DENIED.contains(&name), "{name}");
    }
    let prog = seccomp::build_filter().unwrap();
    assert!(!prog.is_empty());
}
