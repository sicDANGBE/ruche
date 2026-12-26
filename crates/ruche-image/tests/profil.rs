//! Profil Ruche d'une image : un cas conforme et un cas fautif par règle.
mod pulled;
mod support;

use pulled::{Pulled, pull_with};
use ruche_image::{Rule, Status, Verdict, check};
use serde_json::{Value, json};
use support::E;

const PASSWD: &[u8] =
    b"root:x:0:0:root:/root:/bin/sh\ntoor:x:0:0::/:/bin/sh\napp:x:1000:1000::/:/bin/sh\n";

fn user(u: &str) -> Value {
    json!({ "User": u, "Cmd": ["/app"] })
}

async fn verdicts(p: &Pulled) -> Vec<Verdict> {
    check(&p.layers, &p.facts().await, true)
}

async fn verdict(rule: Rule, config: Value, layers: &[&[E<'_>]]) -> Verdict {
    let p = pull_with(config, layers).await;
    let all = verdicts(&p).await;
    all.into_iter().find(|v| v.rule == rule).unwrap()
}

fn subjects(v: &Verdict) -> Vec<&str> {
    v.details.iter().map(|d| d.sujet.as_str()).collect()
}

#[tokio::test]
async fn every_rule_answers_once_in_order() {
    let p = pull_with(user("1000"), &[&[E::File("etc/passwd", PASSWD)]]).await;
    let v = verdicts(&p).await;
    let names: Vec<String> = v.iter().map(|v| v.rule.to_string()).collect();
    assert_eq!(
        names,
        [
            "P1", "P2", "P3", "P4", "P5", "P6", "P7", "P8", "P9", "P10", "P11"
        ]
    );
    let codes: Vec<&str> = v.iter().map(|v| v.rule.code()).collect();
    assert_eq!((codes[0], codes[9], codes[10]), ("R0801", "R0810", "R0811"));
    let blocking: Vec<&String> = names
        .iter()
        .zip(&v)
        .filter(|(_, v)| v.rule.blocking())
        .map(|(n, _)| n)
        .collect();
    assert_eq!(blocking, ["P1", "P2", "P3", "P5", "P9", "P10"]);
    for v in &v {
        assert_eq!("P10".parse::<Rule>().unwrap(), Rule::P10);
        assert!(
            v.status == Status::Ok || v.fix.is_some(),
            "{} : que faire ?",
            v.rule
        );
        assert!(
            v.rule.blocking() || v.status != Status::Manque,
            "{} n'est que signalée",
            v.rule
        );
    }
    assert!("P12".parse::<Rule>().is_err());
    assert!("p1".parse::<Rule>().is_err());
}

#[tokio::test]
async fn rule_p1_nonroot_ok_root_missing() {
    let l: &[&[E]] = &[&[E::File("etc/passwd", PASSWD)]];
    for u in ["1000", "1000:1000", "app", "app:0", "65532"] {
        let v = verdict(Rule::P1, user(u), l).await;
        assert_eq!(v.status, Status::Ok, "{u}");
    }
    for u in ["0", "0:0", "root", "root:app", "00", "inconnu"] {
        let v = verdict(Rule::P1, user(u), l).await;
        assert_eq!(v.status, Status::Manque, "{u}");
        assert_eq!(subjects(&v), [u]);
    }
}

#[tokio::test]
async fn named_user_root_is_root() {
    let v = verdict(Rule::P1, user("toor"), &[&[E::File("etc/passwd", PASSWD)]]).await;
    assert_eq!(v.status, Status::Manque);
}

#[tokio::test]
async fn missing_user_is_root() {
    for c in [json!({}), user("")] {
        let v = verdict(Rule::P1, c, &[&[E::File("etc/passwd", PASSWD)]]).await;
        assert_eq!(v.status, Status::Manque);
        assert_eq!(subjects(&v), ["USER"]);
    }
}

#[tokio::test]
async fn passwd_behind_a_symlink_is_read_inside_the_image() {
    // Un lien absolu vise l'image, jamais le système de fichiers de l'hôte.
    let l: &[&[E]] = &[&[
        E::File("usr/etc/passwd", b"moi:x:1234:1234::/:/bin/sh\n"),
        E::Symlink("etc/passwd", "/usr/etc/../etc/passwd"),
    ]];
    assert_eq!(verdict(Rule::P1, user("moi"), l).await.status, Status::Ok);
    let v = verdict(Rule::P1, user("daemon"), l).await;
    assert_eq!(v.status, Status::Manque, "daemon n'existe que sur l'hôte");
    let boucle: &[&[E]] = &[&[E::Symlink("etc/passwd", "passwd")]];
    let v = verdict(Rule::P1, user("moi"), boucle).await;
    assert_eq!(v.status, Status::Manque);
}

#[tokio::test]
async fn rule_p2_setuid_and_capabilities_missing() {
    let ok = verdict(Rule::P2, user("1"), &[&[E::Exec("bin/a", b"x")]]).await;
    assert_eq!(ok.status, Status::Ok);
    let v = verdict(
        Rule::P2,
        user("1"),
        &[&[E::Mode("bin/su", 0o4755, b"x"), E::Caps("bin/ping", b"x")]],
    )
    .await;
    assert_eq!(v.status, Status::Manque);
    assert_eq!(subjects(&v), ["/bin/ping", "/bin/su"]);
}

#[tokio::test]
async fn setuid_masked_by_upper_layer_is_ok() {
    let base: &[E] = &[
        E::Mode("bin/su", 0o4755, b"x"),
        E::Mode("bin/mount", 0o4755, b"x"),
        E::Mode("opt/x/su", 0o4755, b"x"),
    ];
    let top: &[E] = &[
        E::File("bin/.wh.su", b""),
        E::Mode("bin/mount", 0o755, b"x"),
        E::File("opt/x/.wh..wh..opq", b""),
    ];
    let v = verdict(Rule::P2, user("1"), &[base, top]).await;
    assert_eq!(v.status, Status::Ok, "{v:?}");
    let v = verdict(Rule::P2, user("1"), &[top, base]).await;
    assert_eq!(v.details.len(), 3);
}

#[tokio::test]
async fn rule_p3_world_writable_missing() {
    let ok = verdict(Rule::P3, user("1"), &[&[E::DirMode("tmp", 0o1777)]]).await;
    assert_eq!(ok.status, Status::Ok);
    let v = verdict(
        Rule::P3,
        user("1"),
        &[
            &[E::DirMode("a", 0o777), E::DirMode("b", 0o777)],
            &[E::DirMode("b", 0o755)],
        ],
    )
    .await;
    assert_eq!(v.status, Status::Manque);
    assert_eq!(subjects(&v), ["/a"], "la couche du dessus ferme /b");
}

#[tokio::test]
async fn rule_p4_only_reported() {
    let one: &[E] = &[E::Dated("a", 7, b"")];
    let v = verdict(Rule::P4, user("1"), &[one]).await;
    assert_eq!(v.status, Status::Ok);
    let v = verdict(Rule::P4, user("1"), &[one, &[E::Dated("b", 7, b"")]]).await;
    assert_eq!(v.status, Status::Averti);
    let v = verdict(
        Rule::P4,
        user("1"),
        &[&[E::Dated("a", 7, b""), E::Dated("b", 8, b"")]],
    )
    .await;
    assert_eq!(v.status, Status::Averti);
}

#[tokio::test]
async fn rule_p5_sbom_missing() {
    let p = pull_with(user("1"), &[&[E::File("a", b"")]]).await;
    let f = p.facts().await;
    for (sbom, expected) in [(true, Status::Ok), (false, Status::Manque)] {
        let all = check(&p.layers, &f, sbom);
        assert_eq!(all[4].status, expected);
    }
}

#[tokio::test]
async fn rule_p6_and_p7_say_not_checked() {
    let v = verdict(Rule::P6, user("1"), &[&[E::File("a", b"")]]).await;
    assert_eq!(v.status, Status::Averti);
    let v = verdict(Rule::P7, user("1"), &[&[E::File("a", b"")]]).await;
    assert_eq!(v.status, Status::Averti);
    assert!(v.fix.unwrap().contains("trivy image"));
}

#[tokio::test]
async fn rule_p8_shell_or_package_manager_only_reported() {
    let v = verdict(Rule::P8, user("1"), &[&[E::Exec("app", b"")]]).await;
    assert_eq!(v.status, Status::Ok);
    // Debian : /bin est un lien vers /usr/bin.
    let v = verdict(
        Rule::P8,
        user("1"),
        &[&[
            E::Exec("usr/bin/dash", b""),
            E::Symlink("usr/bin/sh", "dash"),
            E::Symlink("bin", "usr/bin"),
            E::Exec("usr/bin/apt-get", b""),
        ]],
    )
    .await;
    assert_eq!(v.status, Status::Averti);
    assert_eq!(
        subjects(&v),
        ["/usr/bin/apt-get", "/usr/bin/dash", "/usr/bin/sh"]
    );
}

#[tokio::test]
async fn volume_without_label_fails_p9() {
    let l: &[&[E]] = &[&[E::File("a", b"")]];
    let mut c = json!({ "Volumes": {"/data": {}, "/cache": {}, "/tmp": {}} });
    let v = verdict(Rule::P9, c.clone(), l).await;
    assert_eq!(v.status, Status::Manque);
    assert_eq!(subjects(&v), ["/cache", "/data"], "/tmp existe toujours");
    c["Labels"] = json!({ "io.ruche.volumes": "/data/", "io.ruche.tmpfs": "/run, /cache" });
    let v = verdict(Rule::P9, c, l).await;
    assert_eq!(v.status, Status::Ok, "{v:?}");
    let v = verdict(Rule::P9, json!({}), l).await;
    assert_eq!(v.status, Status::Ok);
}

#[tokio::test]
async fn rule_p10_secret_in_a_hidden_layer_missing() {
    let ok = verdict(Rule::P10, user("1"), &[&[E::File("a", b"x")]]).await;
    assert_eq!(ok.status, Status::Ok);
    let v = verdict(
        Rule::P10,
        user("1"),
        &[
            &[E::File("app/.env", b"A=1")],
            &[E::File("app/.wh..env", b"")],
        ],
    )
    .await;
    assert_eq!(v.status, Status::Manque);
    assert_eq!(subjects(&v), ["/app/.env"]);
    assert_eq!(v.details[0].note.as_deref(), Some("fichier .env"));
}

#[tokio::test]
async fn secret_in_image_env_fails_p10() {
    let l: &[&[E]] = &[&[E::File("a", b"x")]];
    let value = "tres-secret-42";
    let c = json!({ "Env": [
        "PATH=/usr/bin",
        format!("DB_PASSWORD={value}"),
        format!("DATABASE_URL=postgres://u:{value}@h/db"),
    ]});
    let v = verdict(Rule::P10, c, l).await;
    assert_eq!(v.status, Status::Manque);
    assert_eq!(subjects(&v), ["env:DATABASE_URL", "env:DB_PASSWORD"]);
    assert!(!format!("{v:?}").contains(value), "jamais la valeur");
}

#[tokio::test]
async fn ordinary_env_of_official_images_passes_p10() {
    let l: &[&[E]] = &[&[E::File("a", b"x")]];
    let c = json!({ "Env": [
        // python, golang, redis, bitnami : empreintes et clés publiques.
        "GPG_KEY=A035C8C19219BA821ECEA86B64E628F8D684696D",
        "PYTHON_SHA256=8d3ed8ec5c88c1c95f5e558612a725450d2452813ddad5e58fdb1a53b1209b78",
        "REDIS_DOWNLOAD_SHA=59f7ebd2ae3a0c1a1a8b1a4f1bd4a0c2f3d4e5f60718293a4b5c6d7e8f901234",
        "ALLOW_EMPTY_PASSWORD=yes",
        "POSTGRES_PASSWORD=",
        "MARIADB_ROOT_PASSWORD_FILE=/run/secrets/root",
    ]});
    let v = verdict(Rule::P10, c, l).await;
    assert_eq!(v.status, Status::Ok, "{v:?}");
}

#[tokio::test]
async fn known_node_jvm_debug_endpoints_warn() {
    let l: &[&[E]] = &[&[E::File("a", b"x")]];
    for c in [
        json!({ "Cmd": ["node", "--inspect=0.0.0.0", "app.js"] }),
        json!({ "Entrypoint": ["java", "-agentlib:jdwp=transport=dt_socket,address=*:5005"] }),
        json!({ "Cmd": ["sh", "-c", "exec serve --debug-port 9229"] }),
        json!({ "Cmd": ["node", "a.js"], "Env": ["NODE_OPTIONS=--inspect-brk"] }),
    ] {
        let v = verdict(Rule::P11, c.clone(), l).await;
        assert_eq!(v.status, Status::Averti, "{c}");
    }
    for c in [
        json!({ "Cmd": ["node", "app.js", "--port", "19229"] }),
        json!({ "Cmd": ["inspect"] }),
    ] {
        let v = verdict(Rule::P11, c.clone(), l).await;
        assert_eq!(v.status, Status::Ok, "{c}");
    }
}

#[tokio::test]
async fn rule_p11_readable_secret_warns() {
    let v = verdict(
        Rule::P11,
        user("1"),
        &[&[
            E::Mode("a/.env", 0o644, b"A=1"),
            E::Mode("b/.env", 0o600, b"A=1"),
        ]],
    )
    .await;
    assert_eq!(v.status, Status::Averti);
    assert_eq!(subjects(&v), ["/a/.env"]);
}

/// n8n livre 96 clés d'essai avec la bibliothèque ssh2.
#[tokio::test]
async fn published_test_keys_are_reported_without_blocking() {
    let body = "MC4CAQAwBQYDK2VwBCIEIA".repeat(3);
    let key = format!("-----BEGIN {} KEY-----\n{body}\n-----END\n", "PRIVATE");
    let key = key.as_bytes();
    let known = [
        "app/node_modules/ssh2/test/fixtures/id_dsa",
        "usr/lib/python3/site-packages/x/tests/clef.pem",
    ];
    let l = known.map(|p| E::File(p, key));
    let v = verdict(Rule::P10, user("1"), &[&l]).await;
    assert_eq!(v.status, Status::Ok, "{v:?}");
    let v = verdict(Rule::P11, user("1"), &[&l]).await;
    assert_eq!(subjects(&v), known.map(|p| format!("/{p}")));
    // Hors des essais d'une bibliothèque, une clé bloque toujours.
    for p in [
        "app/test/fixtures/clef.pem",
        "app/test/node_modules/x/clef.pem",
        "app/node_modules/clef.pem",
    ] {
        let v = verdict(Rule::P10, user("1"), &[&[E::File(p, key)]]).await;
        assert_eq!(subjects(&v), [format!("/{p}")]);
    }
}

/// Toutes les images de distributions ont ce dossier.
#[tokio::test]
async fn var_tmp_is_like_tmp() {
    let l = [E::DirMode("var/tmp", 0o1777)];
    let v = verdict(Rule::P3, user("1"), &[&l]).await;
    assert_eq!(v.status, Status::Ok, "{v:?}");
    let l = [
        E::DirMode("var/tmp", 0o1777),
        E::DirMode("var/tmp/x", 0o777),
    ];
    let v = verdict(Rule::P3, user("1"), &[&l]).await;
    assert_eq!(subjects(&v), ["/var/tmp/x"]);
}

#[tokio::test]
async fn open_file_with_an_unreadable_name_is_seen() {
    let v = verdict(Rule::P3, user("1"), &[&[E::Latin(b"srv/caf\xe9")]]).await;
    assert_eq!(v.status, Status::Manque);
    assert_eq!(subjects(&v), ["/srv/caf\u{FFFD}"]);
}
