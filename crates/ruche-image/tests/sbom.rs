//! Liste des paquets d'une image, lue dans ses bases et ses fichiers de verrouillage.
mod pulled;
mod support;

use pulled::pull;
use ruche_image::{Sbom, generate};
use serde_json::Value;
use support::E;

async fn sbom(layers: &[&[E<'_>]]) -> Sbom {
    generate(&pull(layers).await.layers)
}

async fn purls(layers: &[&[E<'_>]]) -> Vec<String> {
    sbom(layers).await.purls().map(str::to_owned).collect()
}

const ALPINE: &[u8] = b"NAME=\"Alpine Linux\"\nID=alpine\nVERSION_ID=3.21.2\n";
const APK: &[u8] = b"C:Q1abc=\nP:musl\nV:1.2.5-r8\nA:x86_64\nL:MIT\nF:lib\nR:ld-musl-x86_64.so.1\n\nC:Q1def=\nP:libstdc++\nV:14.2.0-r4\nA:x86_64\nL:GPL-2.0-or-later\n\n";
const DPKG: &[u8] = b"Package: libc6\nStatus: install ok installed\nPriority: optional\nArchitecture: amd64\nVersion: 2.36-9+deb12u9\nDescription: GNU C Library\n Version: pas un champ\n\nPackage: vieux\nStatus: deinstall ok config-files\nArchitecture: amd64\nVersion: 1.0\n";

#[tokio::test]
async fn apk_db_parsed() {
    let l: &[&[E]] = &[&[
        E::File("etc/os-release", ALPINE),
        E::File("lib/apk/db/installed", APK),
    ]];
    assert_eq!(
        purls(l).await,
        [
            "pkg:apk/alpine/libstdc%2B%2B@14.2.0-r4?arch=x86_64",
            "pkg:apk/alpine/musl@1.2.5-r8?arch=x86_64",
        ]
    );
}

#[tokio::test]
async fn dpkg_status_parsed() {
    let l: &[&[E]] = &[&[
        E::File("etc/os-release", b"ID=debian\n"),
        E::File("var/lib/dpkg/status", DPKG),
    ]];
    assert_eq!(
        purls(l).await,
        ["pkg:deb/debian/libc6@2.36-9%2Bdeb12u9?arch=amd64"],
        "un paquet retiré n'est plus là"
    );
}

#[tokio::test]
async fn distroless_status_d_parsed() {
    let l: &[&[E]] = &[&[
        E::File("etc/os-release", b"ID=debian\n"),
        E::File(
            "var/lib/dpkg/status.d/tzdata",
            b"Package: tzdata\nVersion: 2024b-0\nArchitecture: all\n",
        ),
        E::File("var/lib/dpkg/status.d/tzdata.md5sums", b"abc  usr/x\n"),
    ]];
    assert_eq!(purls(l).await, ["pkg:deb/debian/tzdata@2024b-0?arch=all"]);
}

#[tokio::test]
async fn package_lock_v3_parsed() {
    let lock = br#"{"name":"app","version":"1.0.0","lockfileVersion":3,"packages":{
        "":{"name":"app","version":"1.0.0"},
        "node_modules/express":{"version":"4.21.2"},
        "node_modules/@types/node":{"version":"22.1.0","dev":true},
        "node_modules/a/node_modules/ms":{"version":"2.0.0"},
        "node_modules/alias":{"name":"reel","version":"3.0.0"},
        "outils/local":{"version":"0.1.0"},
        "node_modules/local":{"resolved":"outils/local","link":true}}}"#;
    assert_eq!(
        purls(&[&[E::File("app/package-lock.json", lock)]]).await,
        [
            "pkg:npm/%40types/node@22.1.0",
            "pkg:npm/express@4.21.2",
            "pkg:npm/ms@2.0.0",
            "pkg:npm/reel@3.0.0",
        ]
    );
    // Ancien format, emboîté.
    let v1 = br#"{"lockfileVersion":1,"dependencies":{"a":{"version":"1.0.0","dependencies":{"b":{"version":"2.0.0"}}}}}"#;
    assert_eq!(
        purls(&[&[E::File("app/package-lock.json", v1)]]).await,
        ["pkg:npm/a@1.0.0", "pkg:npm/b@2.0.0"]
    );
}

#[tokio::test]
async fn poetry_lock_parsed() {
    let lock = b"[[package]]\nname = \"Flask_Login\"\nversion = \"0.6.3\"\ndescription = \"x\"\n\n[package.dependencies]\nflask = \">=1\"\n\n[[package]]\nname = \"idna\"\nversion = \"3.10\"\n\n[metadata]\nlock-version = \"2.0\"\n";
    assert_eq!(
        purls(&[&[E::File("srv/poetry.lock", lock)]]).await,
        ["pkg:pypi/flask-login@0.6.3", "pkg:pypi/idna@3.10"]
    );
}

#[tokio::test]
async fn composer_lock_parsed() {
    let lock = br#"{"packages":[{"name":"symfony/console","version":"v7.2.1"}],"packages-dev":[{"name":"phpunit/phpunit","version":"11.5.2"}]}"#;
    assert_eq!(
        purls(&[&[E::File("app/composer.lock", lock)]]).await,
        [
            "pkg:composer/phpunit/phpunit@11.5.2",
            "pkg:composer/symfony/console@v7.2.1"
        ]
    );
}

#[tokio::test]
async fn pom_dependencies_parsed() {
    let pom = br#"<?xml version="1.0"?>
<project>
  <properties><jackson.version>2.18.2</jackson.version></properties>
  <dependencyManagement><dependencies><dependency>
    <groupId>pas</groupId><artifactId>direct</artifactId><version>1</version>
  </dependency></dependencies></dependencyManagement>
  <dependencies>
    <!-- <dependency><groupId>en</groupId><artifactId>commentaire</artifactId></dependency> -->
    <dependency>
      <groupId>com.fasterxml.jackson.core</groupId>
      <artifactId>jackson-databind</artifactId>
      <version>${jackson.version}</version>
      <exclusions><exclusion><groupId>x</groupId><artifactId>y</artifactId></exclusion></exclusions>
    </dependency>
    <dependency><groupId>org.slf4j</groupId><artifactId>slf4j-api</artifactId></dependency>
  </dependencies>
</project>"#;
    assert_eq!(
        purls(&[&[E::File("app/pom.xml", pom)]]).await,
        [
            "pkg:maven/com.fasterxml.jackson.core/jackson-databind@2.18.2",
            "pkg:maven/org.slf4j/slf4j-api",
        ]
    );
}

#[tokio::test]
async fn hidden_and_vendored_files_are_not_read() {
    let lock = br#"{"lockfileVersion":3,"packages":{"node_modules/vieux":{"version":"1.0.0"}}}"#;
    let l: &[&[E]] = &[
        &[
            E::File("app/package-lock.json", lock),
            E::File("app/node_modules/x/package-lock.json", lock),
        ],
        &[E::File("app/.wh.package-lock.json", b"")],
    ];
    assert_eq!(purls(l).await, Vec::<String>::new());
}

fn notes(v: &Value) -> Vec<&str> {
    let all = v["metadata"]["properties"].as_array().unwrap().iter();
    all.filter(|p| p["name"] == "ruche:incomplet")
        .map(|p| p["value"].as_str().unwrap())
        .collect()
}

#[tokio::test]
async fn output_is_deterministic() {
    let files: &[E] = &[
        E::File("etc/os-release", ALPINE),
        E::File("lib/apk/db/installed", APK),
    ];
    let a = sbom(&[files]).await.to_cyclonedx();
    let b = sbom(&[files]).await.to_cyclonedx();
    assert!(a == b);
    let v: Value = serde_json::from_slice(&a).unwrap();
    assert_eq!(v["bomFormat"], "CycloneDX");
    assert_eq!(v["specVersion"], "1.5");
    assert_eq!(v["compositions"][0]["aggregate"], "unknown");
    let c = &v["components"][1];
    assert_eq!(c["type"], "library");
    assert_eq!(
        (c["name"].as_str(), c["version"].as_str()),
        (Some("musl"), Some("1.2.5-r8"))
    );
    assert_eq!(c["purl"], c["bom-ref"]);
    assert_eq!(c["properties"][0]["value"], "/lib/apk/db/installed");
    // Une même bibliothèque lue à deux endroits n'est citée qu'une fois.
    let lock = br#"{"lockfileVersion":3,"packages":{"node_modules/a":{"version":"1.0.0"}}}"#;
    let twice = sbom(&[&[
        E::File("x/package-lock.json", lock),
        E::File("y/package-lock.json", lock),
    ]])
    .await;
    assert_eq!(twice.purls().count(), 1);
}

#[tokio::test]
async fn corrupt_database_reported_not_fatal() {
    let v: Value = serde_json::from_slice(
        &sbom(&[&[
            E::File("etc/os-release", ALPINE),
            E::File("lib/apk/db/installed", APK),
            E::File("a/package-lock.json", b"{ pas du json"),
            E::File("b/composer.lock", b"[]"),
            E::File("c/poetry.lock", b"[[package"),
            E::File("d/pom.xml", b"\xff\xfe<proj"),
        ]])
        .await
        .to_cyclonedx(),
    )
    .unwrap();
    assert_eq!(v["components"].as_array().unwrap().len(), 2);
    assert_eq!(v["compositions"][0]["aggregate"], "incomplete");
    let n = notes(&v);
    for f in [
        "/a/package-lock.json",
        "/b/composer.lock",
        "/c/poetry.lock",
        "/d/pom.xml",
    ] {
        assert!(n.iter().any(|x| x.starts_with(f)), "{f} : {n:?}");
    }
}

#[tokio::test]
async fn rpm_marked_incomplete() {
    let v: Value = serde_json::from_slice(
        &sbom(&[&[E::File("var/lib/rpm/rpmdb.sqlite", b"SQLite")]])
            .await
            .to_cyclonedx(),
    )
    .unwrap();
    assert_eq!(v["compositions"][0]["aggregate"], "incomplete");
    assert!(notes(&v)[0].contains("RPM"), "{v}");
}

#[tokio::test]
async fn unlisted_libraries_are_said() {
    let s = sbom(&[&[
        E::File("usr/lib/node_modules/n8n/package.json", b"{}"),
        E::File("usr/lib/python3/site-packages/x-1.dist-info/METADATA", b""),
        E::File("app/app.jar", b"PK"),
    ]])
    .await;
    let v: Value = serde_json::from_slice(&s.to_cyclonedx()).unwrap();
    let n = notes(&v).join("\n");
    for w in ["Node", "Python", "Java"] {
        assert!(n.contains(w), "{w} : {n}");
    }
}

#[tokio::test]
async fn sbom_is_kept_with_its_image() {
    let p = pull(&[&[E::File("lib/apk/db/installed", APK)]]).await;
    let doc = p.store.ensure_sbom(&p.image.digest, &p.layers).unwrap();
    p.store.gc(std::slice::from_ref(&p.image.digest)).unwrap();
    // Couche altérée : une liste refaite serait différente.
    let db = p.layers.lookup("lib/apk/db/installed").unwrap();
    std::fs::write(db, b"").unwrap();
    assert!(p.store.ensure_sbom(&p.image.digest, &p.layers).unwrap() == doc);
    p.store.gc(&[]).unwrap();
    assert!(p.store.ensure_sbom(&p.image.digest, &p.layers).is_err());
}

#[tokio::test]
async fn image_links_never_list_host_directories() {
    let host = tempfile::tempdir().unwrap();
    std::fs::write(host.path().join("autre"), b"").unwrap();
    let to = host.path().to_str().unwrap();
    // Le lien vise l'intérieur de l'image, où un autre fichier existe.
    let other = format!("{}/absent", &to[1..]);
    let list = purls(&[&[
        E::Symlink("var/lib/dpkg/status.d", to),
        E::File(&other, b"Package: x\nVersion: 1\n"),
    ]])
    .await;
    assert_eq!(list, ["pkg:deb/debian/x@1"], "la liste vient de l'image");
}

#[tokio::test]
async fn hostile_pom_stays_fast() {
    let many = 40_000;
    let props: String = (0..many).map(|i| format!("<p{i}>1</p{i}>")).collect();
    let deps: String = (0..many)
        .map(|i| format!("<dependency><groupId>g</groupId><artifactId>a{i}</artifactId><version>${{p{i}}}</version></dependency>"))
        .collect();
    let pom = format!("<project><properties>{props}</properties>{deps}</project>");
    let start = std::time::Instant::now();
    let list = purls(&[&[E::File("pom.xml", pom.as_bytes())]]).await;
    assert_eq!(list.len(), many);
    assert!(start.elapsed().as_secs() < 8, "{:?}", start.elapsed());
}
