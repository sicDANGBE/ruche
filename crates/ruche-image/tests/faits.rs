//! Faits relevés pendant l'extraction : ce que le magasin ne montre plus
//! (setuid retiré, fichier effacé par une couche du dessus).
mod pulled;
mod support;

use std::path::Path;

use pulled::pull;
use ruche_image::{ImageStore, LayerFacts, Puller, ensure, ensure_facts};
use support::{E, TestRegistry, layer, sweep};

fn hits(f: &LayerFacts) -> Vec<(&str, &str)> {
    f.secrets
        .iter()
        .map(|s| (s.path.as_str(), s.motif.as_str()))
        .collect()
}

/// Jeton factice, assemblé ici pour ne pas figurer tel quel dans le dépôt.
fn github_token() -> String {
    format!("{}{}", "gh", "p_0123456789abcdefghijABCDEFGHIJ012345")
}

fn private_key() -> String {
    let body = "MC4CAQAwBQYDK2VwBCIEIA".repeat(3);
    format!("-----BEGIN {} KEY-----\n{body}\n-----END\n", "PRIVATE")
}

#[tokio::test]
async fn setuid_recorded_even_if_stripped() {
    use std::os::unix::fs::PermissionsExt;
    let p = pull(&[&[
        E::Mode("usr/bin/sudo", 0o4755, b"x"),
        E::Mode("usr/bin/wall", 0o2755, b"x"),
        E::Hard("usr/bin/sudoedit", "usr/bin/sudo"),
        E::Caps("usr/bin/ping", b"x"),
        E::Exec("usr/bin/ls", b"x"),
        E::DirMode("var/mail", 0o2755),
    ]])
    .await;
    let f = &p.facts().await[0];
    assert_eq!(
        f.setuid,
        ["/usr/bin/sudo", "/usr/bin/sudoedit", "/usr/bin/wall"],
        "un dossier setgid n'élève aucun privilège"
    );
    assert_eq!(f.file_caps, ["/usr/bin/ping"]);
    let sudo = p.layers.lookup("usr/bin/sudo").unwrap();
    let mode = std::fs::metadata(sudo).unwrap().permissions().mode();
    assert_eq!(mode & 0o6000, 0, "le magasin reste sans setuid");
}

#[tokio::test]
async fn last_entry_of_a_layer_wins() {
    let p = pull(&[&[
        E::Mode("bin/a", 0o4777, b"x"),
        E::Mode("bin/a", 0o755, b"x"),
    ]])
    .await;
    let f = &p.facts().await[0];
    assert!(f.setuid.is_empty(), "{f:?}");
    assert!(f.world_writable.is_empty(), "{f:?}");
}

#[tokio::test]
async fn world_writable_ignores_tmp_and_symlinks() {
    let p = pull(&[&[
        E::DirMode("tmp", 0o1777),
        E::DirMode("tmp/.X11-unix", 0o1777),
        E::DirMode("tmpfiles", 0o777),
        E::DirMode("var/cache/app", 0o777),
        E::Mode("etc/app.conf", 0o666, b"x"),
        E::Mode("etc/ok.conf", 0o664, b"x"),
        // Un lien porte 0777 par nature.
        E::Symlink("lien", "etc/ok.conf"),
    ]])
    .await;
    assert_eq!(
        p.facts().await[0].world_writable,
        ["/etc/app.conf", "/tmpfiles", "/var/cache/app"]
    );
}

#[tokio::test]
async fn secret_deleted_in_upper_layer_still_found() {
    let p = pull(&[
        &[E::File("app/.env", b"DB_PASSWORD=x\n")],
        &[E::File("app/.wh..env", b"")],
    ])
    .await;
    assert!(p.layers.lookup("app/.env").is_none());
    let f = p.facts().await;
    assert!(f[0].secrets.is_empty());
    assert_eq!(hits(&f[1]), [("/app/.env", "fichier .env")]);
}

#[tokio::test]
async fn known_names_and_contents_found() {
    let token = github_token();
    let key = private_key();
    let aws = format!("cle = {}{}\n", "AKI", "A0123456789ABCDEF");
    let npmrc = format!("//r.example/:_auth{}=abc\n", "Token");
    let p = pull(&[&[
        E::File("a/.aws/credentials", b"[default]\n"),
        E::File(
            "a/.docker/config.json",
            br#"{"auths":{"r.example":{"auth":"eA=="}}}"#,
        ),
        E::File("a/.git-credentials", b"https://u:p@h\n"),
        E::File("a/.npmrc", npmrc.as_bytes()),
        E::File("a/aws.conf", aws.as_bytes()),
        E::File("a/id_ed25519", b"x"),
        E::File("a/jeton", token.as_bytes()),
        E::File("a/tls.pem", key.as_bytes()),
    ]])
    .await;
    assert_eq!(
        hits(&p.facts().await[0]),
        [
            ("/a/.aws/credentials", "identifiants AWS"),
            ("/a/.docker/config.json", "identifiants de registre Docker"),
            ("/a/.git-credentials", "identifiants git"),
            ("/a/.npmrc", "jeton npm"),
            ("/a/aws.conf", "clé d'accès AWS"),
            ("/a/id_ed25519", "clé SSH privée"),
            ("/a/jeton", "jeton GitHub"),
            ("/a/tls.pem", "clé privée PEM"),
        ]
    );
}

#[tokio::test]
async fn lookalikes_are_not_secrets() {
    let aws_doc = format!("{}{}", "AKI", "AIOSFODNN7EXAMPLE");
    let long = format!("{}{}", "AKI", "A0123456789ABCDEF0123");
    let p = pull(&[&[
        E::File("a/.docker/config.json", br#"{"auths":{}}"#),
        E::File("a/.env", b""),
        E::File("a/.env.example", b"DB_PASSWORD=\n"),
        E::File("a/.npmrc", b"//r/:_authToken=${NPM_TOKEN}\nfund=false\n"),
        E::File("a/base64", long.as_bytes()),
        E::File("a/doc-aws", aws_doc.as_bytes()),
        E::File("a/id_rsa.pub", b"ssh-rsa AAAA"),
        // Un programme qui sait lire des clés contient le marqueur seul.
        E::File("a/lib.so", b"\0-----BEGIN RSA PRIVATE KEY-----\0-----END RSA PRIVATE KEY-----\0ghp_\0glpat-\0xoxb-\0"),
    ]])
    .await;
    assert_eq!(hits(&p.facts().await[0]), []);
}

#[tokio::test]
async fn pattern_across_buffer_boundary_found() {
    // Tous les décalages autour des tailles de tampon usuelles.
    let token = github_token();
    for size in [8 * 1024usize, 64 * 1024] {
        for back in [1, 3, 20, 39] {
            let mut data = vec![b' '; size - back];
            data.extend_from_slice(token.as_bytes());
            data.extend_from_slice(&[b' '; 100]);
            let p = pull(&[&[E::File("f", &data)]]).await;
            assert_eq!(
                hits(&p.facts().await[0]),
                [("/f", "jeton GitHub")],
                "{size}-{back}"
            );
        }
    }
}

#[tokio::test]
async fn only_first_mebibyte_is_read_and_file_is_kept_whole() {
    let token = github_token();
    let mut data = vec![b' '; 1024 * 1024 + 10];
    data.extend_from_slice(token.as_bytes());
    let p = pull(&[&[E::File("f", &data)]]).await;
    assert_eq!(hits(&p.facts().await[0]), []);
    let f = p.layers.lookup("f").unwrap();
    assert!(std::fs::read(f).unwrap() == data);
}

#[tokio::test]
async fn hit_has_no_content() {
    let token = github_token();
    let p = pull(&[&[E::File("f", token.as_bytes())]]).await;
    let f = p.facts().await;
    assert_eq!(hits(&f[0]).len(), 1);
    assert!(!format!("{f:?}").contains(&token[..12]));
    let mut seen = 0;
    for e in std::fs::read_dir(p.dir.path().join("layers/sha256")).unwrap() {
        let e = e.unwrap().path();
        if e.extension().is_some() {
            seen += 1;
            let s = std::fs::read_to_string(e).unwrap();
            assert!(!s.contains(&token[..12]), "{s}");
        }
    }
    assert_eq!(seen, 1);
}

#[tokio::test]
async fn fixed_time_only_when_all_entries_share_one_date() {
    let p = pull(&[
        &[E::Dated("a", 1000, b""), E::Dated("b", 1000, b"")],
        &[E::Dated("c", 1000, b""), E::Dated("d", 2000, b"")],
    ])
    .await;
    let f = p.facts().await;
    assert!(!f[0].fixed_time);
    assert!(f[1].fixed_time);
}

fn drop_facts(dir: &Path) -> usize {
    let mut n = 0;
    for e in std::fs::read_dir(dir.join("layers/sha256")).unwrap() {
        let e = e.unwrap().path();
        if e.extension().is_some() {
            std::fs::remove_file(e).unwrap();
            n += 1;
        }
    }
    n
}

#[tokio::test]
async fn facts_rebuilt_for_milestone1_layer() {
    use std::os::unix::fs::MetadataExt;
    let p = pull(&[&[E::Mode("bin/su", 0o4755, b"x")], &[E::File("b", b"y")]]).await;
    let first = p.facts().await;
    // Couches du jalon 1 : le dossier est là, sans ses faits.
    assert_eq!(drop_facts(p.dir.path()), 2);
    let dir = &p.layers.lower_dirs[1];
    let inode = std::fs::metadata(dir).unwrap().ino();
    let hits = p.reg.hits();
    let again = p.facts().await;
    assert_eq!(again, first);
    assert_eq!(
        p.reg.hits(),
        hits + 2,
        "une requête par couche, rien d'autre"
    );
    assert_eq!(
        std::fs::metadata(dir).unwrap().ino(),
        inode,
        "un service peut utiliser la couche : elle n'est pas remplacée"
    );
    p.facts().await;
    assert_eq!(p.reg.hits(), hits + 2, "faits relus depuis le magasin");
}

#[tokio::test]
async fn altered_layer_gives_no_facts() {
    let reg = TestRegistry::start().await;
    let good = layer(&[E::Mode("bin/su", 0o4755, b"x")]);
    let (d, n) = reg.put_layer(good.clone());
    let m = reg.put_manifest(reg.config(&["sh"]), &[(d, n)]);
    let dir = tempfile::tempdir().unwrap();
    let store = ImageStore::open(dir.path()).unwrap();
    let puller = Puller::new()
        .unwrap()
        .with_endpoint(&reg.registry(), &format!("http://{}", reg.addr))
        .unwrap();
    let image = reg.image("app", &m);
    let allowed = [reg.registry()];
    ensure(&image, &allowed, &store, &puller).await.unwrap();
    drop_facts(dir.path());
    // Le registre sert maintenant une couche sans setuid sous la même empreinte.
    let mut other = layer(&[E::Mode("bin/su", 0o755, b"x")]);
    other.truncate(n);
    reg.put_raw(support::LAYER_GZIP, &good, other);
    let e = ensure_facts(&image, &allowed, &store, &puller)
        .await
        .unwrap_err();
    assert_eq!(e.code(), "R0301", "{e}");
}

#[tokio::test]
async fn gc_drops_facts_with_their_layer() {
    let p = pull(&[&[E::File("a", b"x")]]).await;
    let digest = p.image.digest.clone();
    assert_eq!(sweep(&p.store, &[&digest]).layers, 0);
    let hits = p.reg.hits();
    p.facts().await;
    assert_eq!(p.reg.hits(), hits, "les faits d'une image gardée restent");
    assert_eq!(sweep(&p.store, &[]).layers, 1);
    assert_eq!(drop_facts(p.dir.path()), 0);
}

#[tokio::test]
async fn labels_and_volumes_read() {
    let reg = TestRegistry::start().await;
    let l = reg.put_layer(layer(&[E::File("a", b"x")]));
    let cfg = reg.raw_config(serde_json::json!({
        "Labels": {"io.ruche.tmpfs": "/run"},
        "Volumes": {"/var/lib/x": {}, "/data": {}}
    }));
    let m = reg.put_manifest(cfg, &[l]);
    let dir = tempfile::tempdir().unwrap();
    let store = ImageStore::open(dir.path()).unwrap();
    let puller = Puller::new()
        .unwrap()
        .with_endpoint(&reg.registry(), &format!("http://{}", reg.addr))
        .unwrap();
    let r = ensure(&reg.image("a", &m), &[reg.registry()], &store, &puller)
        .await
        .unwrap();
    assert_eq!(r.config.labels["io.ruche.tmpfs"], "/run");
    assert_eq!(r.config.volumes, ["/data", "/var/lib/x"]);
}

/// Quelques kilo-octets compressés ne doivent pas occuper le nœud une minute.
#[tokio::test]
async fn token_scan_is_linear() {
    let hostile: Vec<Vec<u8>> = ["glpat-", "xoxb-", "ghp_", "github_pat_-", "AKIA"]
        .iter()
        .map(|m| m.as_bytes().repeat(1024 * 1024 / m.len()))
        .collect();
    let names = ["a", "b", "c", "d", "e"];
    let files: Vec<E> = names
        .iter()
        .zip(&hostile)
        .map(|(n, b)| E::File(n, b))
        .collect();
    let start = std::time::Instant::now();
    let p = pull(&[&files]).await;
    p.facts().await;
    assert!(start.elapsed().as_secs() < 8, "{:?}", start.elapsed());
}

/// Un nœud ignoré à l'extraction ne remplace pas le fichier déjà posé.
#[tokio::test]
async fn ignored_entry_does_not_hide_a_fact() {
    let p = pull(&[&[E::Mode("srv/open", 0o777, b"x"), E::Fifo("srv/open")]]).await;
    assert_eq!(p.facts().await[0].world_writable, ["/srv/open"]);
}

#[tokio::test]
async fn aws_key_length_is_exact() {
    let files = [
        E::File("court", b"AKIAABCDEFGHIJKLMNO "),
        E::File("juste", b"AKIAABCDEFGHIJKLMNOP "),
        E::File("long", b"AKIAABCDEFGHIJKLMNOPQ "),
    ];
    let p = pull(&[&files]).await;
    let facts = p.facts().await;
    let found: Vec<&str> = facts[0].secrets.iter().map(|s| s.path.as_str()).collect();
    assert_eq!(found, ["/juste"]);
}
