//! Un vrai serveur Git en HTTPS, et la lecture dans son processus à part.
#![allow(dead_code)]

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;

use ruche_core::CleSsh;
use ruche_git::{Demande, Lecture};
use rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};

pub const JETON: &str = "glpat-essai";

pub struct Serveur {
    pub dir: tempfile::TempDir,
    port: u16,
}

fn lancer(c: &mut Command) -> String {
    let o = c.output().unwrap();
    assert!(o.status.success(), "{c:?} : {o:?}");
    String::from_utf8(o.stdout).unwrap().trim().to_owned()
}

impl Serveur {
    /// Un dépôt vide, `equipe/app.git`, aux numéros `sha1` ou `sha256`.
    pub fn new(hachage: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let nu = dir.path().join("equipe/app.git");
        lancer(
            Command::new("git")
                .args(["init", "-q", "--bare", "-b", "main", "--object-format"])
                .arg(hachage)
                .arg(&nu),
        );
        let c = rcgen::generate_simple_self_signed(["localhost".into()]).unwrap();
        std::fs::write(dir.path().join("ca.pem"), c.cert.pem()).unwrap();
        let cle = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(c.signing_key.serialize_der()));
        #[allow(deprecated)]
        let fournisseur = Arc::new(rustls::crypto::ring::default_provider());
        let tls = rustls::ServerConfig::builder_with_provider(fournisseur)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![c.cert.der().clone()], cle)
            .unwrap();
        let ecoute = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = ecoute.local_addr().unwrap().port();
        let (tls, racine) = (Arc::new(tls), dir.path().to_owned());
        std::thread::spawn(move || {
            for s in ecoute.incoming() {
                let (tls, racine) = (tls.clone(), racine.clone());
                std::thread::spawn(move || servir(s.unwrap(), tls, &racine));
            }
        });
        let s = Serveur { dir, port };
        s.git(&["init", "-q", "-b", "main", "--object-format", hachage]);
        for cle in ["alice", "mallory"] {
            lancer(
                Command::new("ssh-keygen")
                    .args(["-q", "-t", "ed25519", "-N", "", "-C", cle, "-f"])
                    .arg(s.dir.path().join(cle)),
            );
        }
        s
    }

    /// Copie de travail de l'équipe.
    pub fn copie(&self) -> PathBuf {
        let d = self.dir.path().join("copie");
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    pub fn git(&self, args: &[&str]) -> String {
        lancer(
            Command::new("git")
                .args(["-c", "gpg.format=ssh", "-c", "user.name=Alice"])
                .args(["-c", "user.email=alice@exemple.fr"])
                .args(args)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_SYSTEM", "/dev/null")
                .current_dir(self.copie()),
        )
    }

    pub fn ecrire(&self, nom: &str, texte: &str) {
        let f = self.copie().join(nom);
        std::fs::create_dir_all(f.parent().unwrap()).unwrap();
        std::fs::write(f, texte).unwrap();
    }

    /// Enregistre tout, signé ou non, l'envoie et rend son numéro.
    pub fn commit(&self, titre: &str, cle: Option<&str>) -> String {
        self.git(&["add", "-A"]);
        let signe = match cle {
            Some(c) => format!("-S{}", self.dir.path().join(c).display()),
            None => "--no-gpg-sign".into(),
        };
        self.git(&["commit", "-q", "--allow-empty", &signe, "-m", titre]);
        self.pousser();
        self.git(&["rev-parse", "HEAD"])
    }

    pub fn pousser(&self) {
        let vers = self.dir.path().join("equipe/app.git");
        self.git(&["push", "-q", "-f", vers.to_str().unwrap(), "main"]);
    }

    pub fn cle(&self, nom: &str) -> CleSsh {
        let f = self.dir.path().join(format!("{nom}.pub"));
        std::fs::read_to_string(f).unwrap().trim().parse().unwrap()
    }

    pub fn demande(&self) -> Demande {
        Demande {
            url: format!("https://localhost:{}/equipe/app.git", self.port),
            branche: "main".into(),
            dossier: String::new(),
            acces: Some(JETON.into()),
            signatures: vec![self.cle("alice")],
            connu: None,
            base: None,
            travail: PathBuf::new(),
        }
    }

    pub fn lire(&self, d: Demande) -> Result<Lecture, String> {
        let travail = tempfile::tempdir().unwrap();
        let ou = travail.path().join("depot");
        std::fs::create_dir(&ou).unwrap();
        let d = Demande { travail: ou, ..d };
        let exe = std::env::current_exe().unwrap();
        let exe = exe.parent().unwrap().parent().unwrap();
        let mut c = Command::new(exe.join("examples/lecteur"))
            .env_clear()
            .env("SSL_CERT_FILE", self.dir.path().join("ca.pem"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let t = serde_json::to_string(&d).unwrap();
        c.stdin.take().unwrap().write_all(t.as_bytes()).unwrap();
        let o = c.wait_with_output().unwrap();
        serde_json::from_slice(&o.stdout).unwrap_or_else(|e| panic!("{e} : {o:?}"))
    }
}

fn servir(s: TcpStream, tls: Arc<rustls::ServerConfig>, racine: &Path) {
    let c = rustls::ServerConnection::new(tls).unwrap();
    let mut s = BufReader::new(rustls::StreamOwned::new(c, s));
    let mut lignes = vec![];
    loop {
        let mut l = String::new();
        if s.read_line(&mut l).unwrap_or(0) == 0 {
            return;
        }
        match l.trim() {
            "" => break,
            l => lignes.push(l.to_owned()),
        }
    }
    let entete = |nom: &str| {
        lignes.iter().find_map(|l| {
            let (n, v) = l.split_once(':')?;
            n.eq_ignore_ascii_case(nom).then(|| v.trim().to_owned())
        })
    };
    let mut corps = vec![0; entete("content-length").map_or(0, |n| n.parse().unwrap())];
    s.read_exact(&mut corps).unwrap();
    let mut mots = lignes[0].split(' ');
    let (methode, chemin) = (mots.next().unwrap(), mots.next().unwrap());
    let (chemin, question) = chemin.split_once('?').unwrap_or((chemin, ""));
    let admis = format!(
        "Basic {}",
        data_encoding::BASE64.encode(format!("ruche:{JETON}").as_bytes())
    );
    let reponse = if chemin.starts_with("/ancien/") {
        b"HTTP/1.1 301 Moved\r\nConnection: close\r\nLocation: https://ailleurs.fr/app.git/info/refs?service=x\r\n\r\n"
            .to_vec()
    } else if entete("authorization") != Some(admis) {
        b"HTTP/1.1 401 Unauthorized\r\nConnection: close\r\nContent-Length: 0\r\n\r\n".to_vec()
    } else {
        let ou = lancer(Command::new("git").arg("--exec-path"));
        let mut c = Command::new(Path::new(&ou).join("git-http-backend"))
            .env("GIT_PROJECT_ROOT", racine)
            .env("GIT_HTTP_EXPORT_ALL", "1")
            .env("REQUEST_METHOD", methode)
            .env("PATH_INFO", chemin)
            .env("QUERY_STRING", question)
            .env("CONTENT_LENGTH", corps.len().to_string())
            .env("CONTENT_TYPE", entete("content-type").unwrap_or_default())
            .env("GIT_PROTOCOL", entete("git-protocol").unwrap_or_default())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        c.stdin.take().unwrap().write_all(&corps).unwrap();
        let o = c.wait_with_output().unwrap().stdout;
        let fin = o.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
        let tete = String::from_utf8_lossy(&o[..fin]).into_owned();
        let statut = tete.lines().find_map(|l| l.strip_prefix("Status: "));
        let mut r = format!(
            "HTTP/1.1 {}\r\nConnection: close\r\n{tete}\r\nContent-Length: {}\r\n\r\n",
            statut.unwrap_or("200 OK"),
            o.len() - fin - 4
        )
        .into_bytes();
        r.extend(&o[fin + 4..]);
        r
    };
    let s = s.get_mut();
    let _ = s.write_all(&reponse);
    s.conn.send_close_notify();
    let _ = s.flush();
}
