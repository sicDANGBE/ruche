use std::path::Path;

use measure::{
    Overhead, Sample, median, overhead, parse_cpu_stat, parse_meminfo_used, parse_memory_current,
    sample, summarize, verdict,
};

const MIB: u64 = 1024 * 1024;

#[test]
fn parses_cpu_stat() {
    let text = "usage_usec 3265962000\nuser_usec 2197553000\nsystem_usec 1068409000\n";
    assert_eq!(parse_cpu_stat(text), Some(3_265_962_000));
    assert_eq!(parse_cpu_stat("user_usec 1\n"), None);
}

#[test]
fn parses_memory_current() {
    assert_eq!(parse_memory_current("52428800\n"), Some(52_428_800));
    assert_eq!(parse_memory_current("max\n"), None);
    let meminfo =
        "MemTotal:        4000000 kB\nMemFree:          100 kB\nMemAvailable:    3000000 kB\n";
    assert_eq!(parse_meminfo_used(meminfo), Some(1_000_000 * 1024));
}

#[test]
fn sample_reads_root_and_service_cgroups() {
    let d = tempfile::tempdir().unwrap();
    let root = d.path().join("cg");
    let svc = root.join("ruche/web-1");
    std::fs::create_dir_all(&svc).unwrap();
    std::fs::write(root.join("cpu.stat"), "usage_usec 9000\n").unwrap();
    std::fs::write(svc.join("cpu.stat"), "usage_usec 4000\n").unwrap();
    std::fs::write(svc.join("memory.current"), format!("{}\n", 10 * MIB)).unwrap();
    let meminfo = d.path().join("meminfo");
    std::fs::write(&meminfo, "MemTotal: 2048 kB\nMemAvailable: 1024 kB\n").unwrap();
    // Un cgroup disparu (instance redémarrée) ne fait pas échouer l'échantillon.
    let gone = root.join("ruche/absent");
    let s = sample(&root, &meminfo, &[svc, gone], 1234).unwrap();
    assert_eq!(
        s,
        Sample {
            t_ms: 1234,
            total_mem: 1024 * 1024,
            services_mem: 10 * MIB,
            total_cpu_usec: 9000,
            services_cpu_usec: 4000,
        }
    );
    let line = s.to_csv();
    assert_eq!(Sample::from_csv(&line), Some(s));
}

fn s(t_ms: u64, total_mem: u64, services_mem: u64, total_cpu: u64, services_cpu: u64) -> Sample {
    Sample {
        t_ms,
        total_mem,
        services_mem,
        total_cpu_usec: total_cpu,
        services_cpu_usec: services_cpu,
    }
}

#[test]
fn overhead_subtracts_services() {
    // 10 s ; la machine a consommé 2 s de CPU dont 1,5 s pour les services :
    // 0,5 s / 10 s = 50 millicœurs de surcoût.
    let samples = [
        s(0, 900 * MIB, 600 * MIB, 1_000_000, 500_000),
        s(5_000, 1000 * MIB, 600 * MIB, 2_000_000, 1_250_000),
        s(10_000, 950 * MIB, 600 * MIB, 3_000_000, 2_000_000),
    ];
    let o = overhead(&samples).unwrap();
    assert_eq!(o.mem_bytes, 350 * MIB, "médiane de (total − services)");
    assert!(
        (o.cpu_millicores - 50.0).abs() < 1e-9,
        "{}",
        o.cpu_millicores
    );
    assert!(overhead(&samples[..1]).is_none(), "fenêtre nulle");
}

#[test]
fn verdict_requires_both_ram_and_cpu() {
    let k3s = Overhead {
        mem_bytes: 600 * MIB,
        cpu_millicores: 80.0,
    };
    let good = Overhead {
        mem_bytes: 200 * MIB,
        cpu_millicores: 20.0,
    };
    assert!(verdict(&k3s, &good).met);
    let ram_only = Overhead {
        mem_bytes: 200 * MIB,
        cpu_millicores: 50.0,
    };
    let v = verdict(&k3s, &ram_only);
    assert!(!v.met, "CPU seulement 1,6× moins");
    assert!((v.ram_ratio - 3.0).abs() < 1e-9);
    assert!((v.cpu_ratio - 1.6).abs() < 1e-9);
    let exactly = Overhead {
        mem_bytes: 300 * MIB,
        cpu_millicores: 40.0,
    };
    assert!(verdict(&k3s, &exactly).met, "2× pile suffit");
}

#[test]
fn median_of_runs() {
    assert_eq!(median(&[5.0, 1.0, 3.0]), Some(3.0));
    assert_eq!(median(&[4.0, 1.0, 3.0, 2.0]), Some(2.5));
    assert_eq!(median(&[]), None);
}

fn write_run(dir: &Path, name: &str, mem_mib: u64, cpu_ms_per_10s: u64) {
    let a = s(0, (mem_mib + 100) * MIB, 100 * MIB, 0, 0);
    let b = s(
        10_000,
        (mem_mib + 100) * MIB,
        100 * MIB,
        cpu_ms_per_10s * 1000 + 500,
        500,
    );
    let body = format!("{}\n{}\n{}\n", Sample::CSV_HEADER, a.to_csv(), b.to_csv());
    std::fs::write(dir.join(name), body).unwrap();
}

#[test]
fn summary_compares_platforms_and_states_verdict() {
    let d = tempfile::tempdir().unwrap();
    for (run, (km, rm)) in [(600, 150), (620, 140), (580, 160)].iter().enumerate() {
        write_run(d.path(), &format!("k3s-platform-{}.csv", run + 1), *km, 800);
        write_run(
            d.path(),
            &format!("ruche-platform-{}.csv", run + 1),
            *rm,
            100,
        );
        write_run(d.path(), &format!("k3s-services-{}.csv", run + 1), *km, 900);
        write_run(
            d.path(),
            &format!("ruche-services-{}.csv", run + 1),
            *rm,
            500,
        );
    }
    std::fs::write(
        d.path().join("k3s-startup.csv"),
        "run,secondes\n1,90\n2,100\n3,95\n",
    )
    .unwrap();
    std::fs::write(
        d.path().join("ruche-startup.csv"),
        "run,secondes\n1,20\n2,25\n3,22\n",
    )
    .unwrap();
    let md = summarize(d.path()).unwrap();
    assert!(md.contains("| platform | 600 | 150 |"), "{md}");
    assert!(md.contains("| startup | 95 | 22 |"), "{md}");
    // Plateforme seule : RAM 4×, CPU 8× ; avec services : CPU 900/500 = 1,8× → non atteint.
    assert!(md.contains("Critère non atteint"), "{md}");
    assert!(
        md.contains("| platform | 4.00× | 8.00× | atteint |"),
        "{md}"
    );
    assert!(
        md.contains("| services | 4.00× | 1.80× | non atteint |"),
        "{md}"
    );
    assert!(d.path().join("summary.md").exists());
}

/// Une instance redémarrée pendant la fenêtre fait disparaître son cgroup :
/// le compteur CPU des services recule et la fenêtre n'est pas exploitable.
#[test]
fn overhead_rejects_window_with_restart() {
    let samples = [
        s(0, 500 * MIB, 300 * MIB, 1_000_000, 400_000),
        s(5_000, 500 * MIB, 300 * MIB, 1_100_000, 450_000),
        s(10_000, 400 * MIB, 100 * MIB, 1_200_000, 100_000),
    ];
    assert_eq!(overhead(&samples), None);
}

/// La VM nue (avant installation) est publiée comme référence, hors critère.
#[test]
fn bare_vm_is_reported_but_not_judged() {
    let d = tempfile::tempdir().unwrap();
    write_run(d.path(), "k3s-vm-1.csv", 300, 50);
    write_run(d.path(), "ruche-vm-1.csv", 310, 60);
    write_run(d.path(), "k3s-services-1.csv", 900, 900);
    write_run(d.path(), "ruche-services-1.csv", 400, 100);
    write_run(d.path(), "k3s-platform-1.csv", 800, 800);
    write_run(d.path(), "ruche-platform-1.csv", 380, 90);
    let md = summarize(d.path()).unwrap();
    assert!(md.contains("| vm | 300 | 310 |"), "{md}");
    let verdicts = md.split("## Critère").nth(1).unwrap();
    assert!(!verdicts.contains("| vm |"), "{md}");
    assert!(md.contains("Critère atteint"), "{md}");
}

/// Les remarques du passage (`notes.md`) sont reprises en tête du résumé.
#[test]
fn notes_are_included() {
    let d = tempfile::tempdir().unwrap();
    std::fs::write(d.path().join("notes.md"), "Sans KVM.\n").unwrap();
    let md = summarize(d.path()).unwrap();
    assert!(md.contains("## Conditions\n\nSans KVM."), "{md}");
}
