use std::path::Path;

use ruche_runtime::prereq::{CheckOptions, HostProbe, RealHost, Severity, check};

#[derive(Clone)]
struct FakeHost {
    kernel: &'static str,
    cgroup2: bool,
    userns: bool,
    landlock: Option<u8>,
    encrypted: bool,
    fscrypt: bool,
    yama: Option<u8>,
}

impl Default for FakeHost {
    fn default() -> Self {
        FakeHost {
            kernel: "6.1.0-28-amd64",
            cgroup2: true,
            userns: true,
            yama: Some(1),
            landlock: Some(4),
            encrypted: true,
            fscrypt: true,
        }
    }
}

impl HostProbe for FakeHost {
    fn kernel_release(&self) -> String {
        self.kernel.into()
    }
    fn cgroup2_mounted(&self) -> bool {
        self.cgroup2
    }
    fn userns_allowed(&self) -> bool {
        self.userns
    }
    fn landlock_abi(&self) -> Option<u8> {
        self.landlock
    }
    fn yama_scope(&self) -> Option<u8> {
        self.yama
    }
    fn path_encrypted(&self, _p: &Path) -> bool {
        self.encrypted
    }
    fn fscrypt_supported(&self, _p: &Path) -> bool {
        self.fscrypt
    }
}

fn codes(h: &FakeHost) -> Vec<&'static str> {
    check(h, Path::new("/var/lib/ruche"), &CheckOptions::default())
        .iter()
        .map(|f| f.code)
        .collect()
}

#[test]
fn healthy_host_has_no_findings() {
    assert!(codes(&FakeHost::default()).is_empty());
}

#[test]
fn old_kernel_refused() {
    let h = FakeHost {
        kernel: "5.4.0-150-generic",
        ..Default::default()
    };
    let f = check(&h, Path::new("/var/lib/ruche"), &CheckOptions::default());
    assert_eq!(f[0].code, "R0001");
    assert_eq!(f[0].severity, Severity::Error);
    let text = f[0].render();
    assert!(
        text.starts_with("error[R0001]: noyau 5.4.0 trop ancien"),
        "{text}"
    );
    assert!(text.contains("5.19"));
    assert!(text.contains("Debian 12"));
}

#[test]
fn kernel_5_19_ok_but_5_15_refused() {
    assert_eq!(
        codes(&FakeHost {
            kernel: "5.15.0",
            ..Default::default()
        }),
        vec!["R0001"],
        "overlay sur couches idmappées : 5.19 minimum"
    );
    assert!(
        codes(&FakeHost {
            kernel: "5.19.0",
            ..Default::default()
        })
        .is_empty()
    );
    assert!(
        codes(&FakeHost {
            kernel: "6.18.44-fc-v3140",
            ..Default::default()
        })
        .is_empty()
    );
}

#[test]
fn unparsable_kernel_refused() {
    assert_eq!(
        codes(&FakeHost {
            kernel: "bidon",
            ..Default::default()
        }),
        vec!["R0001"]
    );
}

#[test]
fn cgroup_v1_refused() {
    assert_eq!(
        codes(&FakeHost {
            cgroup2: false,
            ..Default::default()
        }),
        vec!["R0002"]
    );
}

#[test]
fn userns_disabled_refused() {
    let h = FakeHost {
        userns: false,
        ..Default::default()
    };
    let f = check(&h, Path::new("/x"), &CheckOptions::default());
    assert_eq!(f[0].code, "R0003");
    assert!(f[0].help.contains("user.max_user_namespaces"));
}

#[test]
fn unencrypted_disk_refused_unless_allowed() {
    let h = FakeHost {
        encrypted: false,
        ..Default::default()
    };
    assert_eq!(codes(&h), vec!["R0004"]);
    let f = check(
        &h,
        Path::new("/x"),
        &CheckOptions {
            allow_unencrypted_disk: true,
        },
    );
    assert_eq!(f[0].code, "W0004");
    assert_eq!(f[0].severity, Severity::Warning);
}

#[test]
fn no_landlock_warns() {
    let f = check(
        &FakeHost {
            landlock: None,
            ..Default::default()
        },
        Path::new("/x"),
        &CheckOptions::default(),
    );
    assert_eq!(f[0].code, "W0005");
    assert_eq!(f[0].severity, Severity::Warning);
}

#[test]
fn no_fscrypt_refused() {
    assert_eq!(
        codes(&FakeHost {
            fscrypt: false,
            ..Default::default()
        }),
        vec!["R0006"]
    );
}

#[test]
#[ignore = "lit le vrai système ; lancé avec RUCHE_IT=1"]
fn real_host_runs() {
    let f = check(&RealHost, Path::new("/"), &CheckOptions::default());
    for x in &f {
        eprintln!("{}", x.render());
    }
}

#[test]
fn real_host_probes_do_not_panic() {
    let h = RealHost;
    let _ = h.kernel_release();
    let _ = h.cgroup2_mounted();
    let _ = h.userns_allowed();
    let _ = h.landlock_abi();
    let _ = h.path_encrypted(Path::new("/"));
    let _ = h.fscrypt_supported(Path::new("/"));
}

#[test]
fn check_warns_yama_3() {
    let at = |yama| {
        codes(&FakeHost {
            yama,
            ..Default::default()
        })
    };
    assert_eq!(at(Some(3)), vec!["W0007"]);
    assert!(at(Some(2)).is_empty(), "CAP_SYS_PTRACE suffit");
    assert!(at(None).is_empty());
}
