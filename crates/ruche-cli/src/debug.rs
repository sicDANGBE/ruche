//! `ruche debug` : session d'outils à côté d'une instance.

use std::io::{IsTerminal, Read, Write};
use std::process::ExitCode;

use nix::sys::termios::{SetArg, Termios, cfmakeraw, tcgetattr, tcsetattr};
use ruche_api::{ApiClient, SessionStream};
use ruche_debug::trame::{Decodeur, Trame, encode};
use serde_json::{Map, Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::signal::unix::{Signal, SignalKind, signal};
use tokio::sync::mpsc;

use clap_complete::ArgValueCandidates as Noms;

use crate::complete;
use crate::fail;
use crate::mfa::{call, refused};

/// `ruche debug`.
#[derive(Debug, clap::Args)]
#[command(
    args_conflicts_with_subcommands = true,
    subcommand_negates_reqs = true,
    arg_required_else_help = true,
    after_help = "Exemples :
  ruche debug web -n maison/site                        terminal d'outils
  ruche debug env web -n maison/site                    variables du service
  ruche debug web -n maison/site --capture -o web.pcap  trafic réseau
  ruche debug web -n maison/site --copie                strace et gdb sur une copie"
)]
pub struct DebugCommand {
    /// Action sans session.
    #[command(subcommand)]
    pub action: Option<DebugAction>,
    /// Session.
    #[command(flatten)]
    pub session: Option<DebugArgs>,
}

/// Service visé par une action.
#[derive(Debug, clap::Args)]
pub struct Target {
    /// Service.
    #[arg(add = Noms::new(complete::services))]
    pub service: String,
    /// Namespace.
    #[arg(short = 'n', long, add = Noms::new(complete::namespaces))]
    pub namespace: String,
}

impl Target {
    fn path(&self, what: &str) -> String {
        format!("/v1/debug/{}/{}/{what}", self.namespace, self.service)
    }
}

/// Actions de débogage sans session.
#[derive(Debug, clap::Subcommand)]
pub enum DebugAction {
    /// Variables et secrets d'un service, valeurs secrètes masquées.
    Env(Target),
    /// Processus d'un service, sans leurs arguments.
    Ps(Target),
    /// Sessions en cours : les vôtres, et celles de vos namespaces.
    Sessions,
    /// Coupe les sessions d'un service et annule les clés de traçage pas
    /// encore utilisées (administrateur).
    Revoke(Target),
    /// Envoie un signal au programme d'une instance (QUIT seulement).
    Signal {
        /// Service visé.
        #[command(flatten)]
        target: Target,
        /// Signal.
        #[arg(value_name = "SIGNAL", add = Noms::new(|| vec!["QUIT".into()]))]
        signal: String,
        /// Instance visée (la première en marche par défaut).
        #[arg(long, add = Noms::new(complete::instances))]
        instance: Option<String>,
    },
}

/// Arguments d'une session.
#[derive(Debug, clap::Args)]
pub struct DebugArgs {
    /// Service.
    #[arg(add = Noms::new(complete::services))]
    pub service: String,
    /// Namespace.
    #[arg(short = 'n', long, add = Noms::new(complete::namespaces))]
    pub namespace: String,
    /// Image d'outils épinglée, à la place de celle de la policy. Répétable :
    /// la première passe par-dessus les suivantes.
    #[arg(long = "outils", value_name = "IMAGE")]
    pub outils: Vec<String>,
    /// Durée de vie (30m par défaut, 4h au plus).
    #[arg(long, value_name = "DURÉE")]
    pub ttl: Option<String>,
    /// Instance visée (la première en marche par défaut).
    #[arg(long, add = Noms::new(complete::instances))]
    pub instance: Option<String>,
    /// Variable de la session, `NOM=valeur`. Répétable.
    #[arg(long = "env", value_name = "NOM=VALEUR", value_parser = variable)]
    pub env: Vec<(String, String)>,
    /// Secret de débogage (`usage = "debug"`), monté dans `/run/secrets`. Répétable.
    #[arg(long = "secret", value_name = "NOM", add = Noms::new(complete::secrets))]
    pub secrets: Vec<String>,
    /// Réseau : celui de l'instance, ou un jumeau (autre adresse, mêmes règles).
    #[arg(long, value_enum, value_name = "RÉSEAU", default_value_t = Reseau::Partage)]
    pub net: Reseau,
    /// Ouvre au seul réseau jumeau la sortie vers les dépôts de paquets de la policy.
    #[arg(long)]
    pub sortie_paquets: bool,
    /// Trace une copie neuve du service, avec ses secrets de débogage à la
    /// place des vrais et des volumes vides : `strace` et `gdb` y sont permis.
    #[arg(long, conflicts_with_all = ["instance", "net", "capture"])]
    pub copie: bool,
    /// Trace l'instance réelle. Demande le droit `debug-tracer`, l'accord du
    /// service (`trace = "autorise"`) et votre second facteur. Chaque ligne
    /// tapée et chaque programme lancé sont inscrits à l'audit.
    #[arg(long, conflicts_with_all = ["copie", "net", "sortie_paquets", "capture"])]
    pub tracer: bool,
    /// Capture le trafic de l'instance au lieu d'ouvrir un terminal : en-têtes
    /// seulement, au format pcap (1m par défaut).
    #[arg(long, conflicts_with_all = ["outils", "env", "secrets", "net", "sortie_paquets"])]
    pub capture: bool,
    /// Fichier de la capture (sortie standard sinon).
    #[arg(short = 'o', long, requires = "capture", value_name = "FICHIER")]
    pub sortie: Option<std::path::PathBuf>,
}

/// Réseau d'une session.
#[derive(Debug, Clone, Copy, clap::ValueEnum)]
pub enum Reseau {
    /// Celui de l'instance.
    Partage,
    /// Une autre adresse du même projet.
    Jumeau,
}

fn variable(s: &str) -> Result<(String, String), String> {
    s.split_once('=')
        .filter(|(k, _)| !k.is_empty())
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .ok_or_else(|| "forme attendue : NOM=valeur".into())
}

/// Terminal du poste en mode brut, rétabli à la destruction.
pub(crate) struct Raw(Termios);

impl Raw {
    pub(crate) fn enter() -> Option<Self> {
        let stdin = std::io::stdin();
        let before = tcgetattr(&stdin).ok()?;
        let mut t = before.clone();
        cfmakeraw(&mut t);
        tcsetattr(&stdin, SetArg::TCSANOW, &t).ok()?;
        Some(Raw(before))
    }
}

impl Drop for Raw {
    fn drop(&mut self) {
        let _ = tcsetattr(std::io::stdin(), SetArg::TCSADRAIN, &self.0);
    }
}

fn size() -> Option<Trame> {
    let s = rustix::termios::tcgetwinsize(std::io::stdout()).ok()?;
    (s.ws_col > 0).then_some(Trame::Taille {
        cols: s.ws_col,
        rows: s.ws_row,
    })
}

/// Lit la saisie dans un fil à part : une lecture bloquée n'empêche pas de quitter.
fn typed() -> mpsc::Receiver<Trame> {
    let (tx, rx) = mpsc::channel(16);
    std::thread::spawn(move || {
        let mut buf = [0u8; 4096];
        let mut stdin = std::io::stdin().lock();
        loop {
            let t = match stdin.read(&mut buf) {
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Ok(0) | Err(_) => Trame::Fin,
                Ok(n) => Trame::Donnees(buf[..n].to_vec()),
            };
            let end = t == Trame::Fin;
            if tx.blocking_send(t).is_err() || end {
                return;
            }
        }
    });
    rx
}

pub(crate) async fn run(api: &ApiClient, c: &DebugCommand) -> ExitCode {
    let r = match (&c.action, &c.session) {
        (None, Some(a)) if a.capture => return capture(api, a).await,
        (None, Some(a)) => return session(api, a).await,
        (None, None) => {
            return fail("précisez un service, par exemple `ruche debug web -n projet`");
        }
        (Some(DebugAction::Env(t)), _) => call(api, "GET", &t.path("env"), Value::Null)
            .await
            .map(|v| print_env(&v)),
        (Some(DebugAction::Ps(t)), _) => call(api, "GET", &t.path("ps"), Value::Null)
            .await
            .map(|v| print_ps(&v)),
        (Some(DebugAction::Sessions), _) => call(api, "GET", "/v1/debug/sessions", Value::Null)
            .await
            .map(|v| print_sessions(&v)),
        (Some(DebugAction::Revoke(t)), _) => call(api, "POST", &t.path("revocation"), Value::Null)
            .await
            .map(|v| {
                println!(
                    "✓ {} session(s) coupée(s), {} clé(s) annulée(s)",
                    v["sessions"], v["cles"]
                )
            }),
        (
            Some(DebugAction::Signal {
                target,
                signal,
                instance,
            }),
            _,
        ) => {
            let mut body = json!({ "signal": signal });
            if let Some(i) = instance {
                body["instance"] = json!(i);
            }
            call(api, "POST", &target.path("signal"), body)
                .await
                .map(|v| {
                    println!(
                        "✓ signal envoyé à {}",
                        v["instance"].as_str().unwrap_or("?")
                    )
                })
        }
    };
    match r {
        Ok(()) => ExitCode::SUCCESS,
        Err((_, code)) => code,
    }
}

fn print_env(v: &Value) {
    let all = v["env"].as_array().map(Vec::as_slice).unwrap_or_default();
    let name = |e: &Value| e["nom"].as_str().unwrap_or("?").to_owned();
    let width = all.iter().map(|e| name(e).len()).max().unwrap_or(0);
    for e in all {
        let shown = match (e["secret"].as_str(), e["valeur"].as_str()) {
            (Some(s), _) if e["absent"] == true => format!("⚠ secret {s} absent"),
            (Some(s), _) => {
                let when = e["modifie"].as_u64().map(|t| crate::utc(t * 1000));
                let when = when.map(|d| format!(", modifié le {} UTC", &d[..16]));
                format!(
                    "•••••• secret {s}, révision {}{}",
                    e["revision"],
                    when.unwrap_or_default()
                )
            }
            (None, Some(v)) => v.to_owned(),
            (None, None) => "•••••• masquée : ressemble à un secret écrit en clair".to_owned(),
        };
        println!("{:<width$} = {}", name(e), printable(&shown));
    }
}

fn print_ps(v: &Value) {
    for i in v["instances"].as_array().into_iter().flatten() {
        println!("{}", i["instance"].as_str().unwrap_or("?"));
        println!(
            "{:>7} {:>6} {:>10} {:>9}  PROGRAMME",
            "PID", "UID", "CPU (s)", "MÉMOIRE"
        );
        for p in i["processus"].as_array().into_iter().flatten() {
            let n = |k: &str| p[k].as_u64().unwrap_or(0);
            println!(
                "{:>7} {:>6} {:>8}.{:01} {:>5} Mio  {}",
                n("pid"),
                n("uid"),
                n("cpu_ms") / 1000,
                n("cpu_ms") / 100 % 10,
                n("rss") >> 20,
                printable(p["name"].as_str().unwrap_or("?")),
            );
        }
    }
}

fn print_sessions(v: &Value) {
    println!(
        "{:<17} {:<8} {:<12} {:<24} DEPUIS (UTC)",
        "SESSION", "GENRE", "PERSONNE", "SERVICE"
    );
    for s in v["sessions"].as_array().into_iter().flatten() {
        let t = |k: &str| s[k].as_str().unwrap_or("?").to_owned();
        println!(
            "{:<17} {:<8} {:<12} {:<24} {}",
            t("session"),
            t("genre"),
            t("personne"),
            t("service"),
            crate::utc(s["depuis"].as_u64().unwrap_or(0) * 1000)
        );
    }
}

/// Sans séquence de contrôle : ces textes viennent de l'application.
pub fn printable(s: &str) -> String {
    s.chars()
        .map(|c| if c.is_control() { '·' } else { c })
        .collect()
}

/// Écrit la capture au fil de l'eau ; Ctrl-C la termine proprement.
async fn capture(api: &ApiClient, a: &DebugArgs) -> ExitCode {
    let mut out: Box<dyn Write> = match &a.sortie {
        Some(p) => match std::fs::File::create(p) {
            Ok(f) => Box::new(f),
            Err(e) => return fail(format!("{} : {e}", p.display())),
        },
        None if std::io::stdout().is_terminal() => {
            return fail(
                "choisissez un fichier avec `-o capture.pcap`, ou envoyez la sortie à `wireshark -k -i -`",
            );
        }
        None => Box::new(std::io::stdout()),
    };
    let mut body = json!({});
    for (k, v) in [("ttl", &a.ttl), ("instance", &a.instance)] {
        if let Some(v) = v {
            body[k] = json!(v);
        }
    }
    let path = format!("/v1/debug/{}/{}/capture", a.namespace, a.service);
    let mut io = match api.session(&path, &body).await {
        Ok(Ok(io)) => io,
        Ok(Err((_, v))) => return refused(&v),
        Err(e) => return fail(e),
    };
    eprintln!("Capture des en-têtes en cours, Ctrl-C pour finir.");
    let mut d = Decodeur::default();
    let mut buf = vec![0u8; 16 * 1024];
    loop {
        match d.suivante() {
            Ok(Some(Trame::Donnees(o))) => {
                // Le lecteur (Wireshark) est parti : il n'y a plus rien à faire.
                if let Err(e) = out.write_all(&o).and_then(|()| out.flush()) {
                    return fail(e);
                }
                continue;
            }
            Ok(Some(Trame::Cloture { raison, code })) => {
                eprintln!("capture finie : {raison}");
                return ExitCode::from(u8::try_from(code).unwrap_or(1));
            }
            Ok(Some(Trame::Avis(t))) => {
                eprintln!("ruche : {t}");
                continue;
            }
            Ok(Some(_)) => continue,
            Ok(None) => {}
            Err(e) => return fail(e),
        }
        tokio::select! {
            r = io.read(&mut buf) => match r {
                Ok(0) => return fail("la connexion avec Ruche est coupée"),
                Ok(n) => d.push(&buf[..n]),
                Err(e) => return fail(e),
            },
            _ = tokio::signal::ctrl_c() => {
                if let Err(e) = io.write_all(&encode(&Trame::Fin)).await {
                    return fail(e);
                }
            }
        }
    }
}

/// Lit des lignes entières, dans un fil à part.
fn lines() -> mpsc::Receiver<Trame> {
    let (tx, rx) = mpsc::channel(16);
    std::thread::spawn(move || {
        for l in std::io::stdin().lines() {
            let Ok(l) = l else { break };
            if tx.blocking_send(Trame::Ligne(whole_line(&l))).is_err() {
                return;
            }
        }
        let _ = tx.blocking_send(Trame::Fin);
    });
    rx
}

/// Une tabulation ou une flèche changerait la ligne après son inscription.
fn whole_line(l: &str) -> String {
    let l = l.replace('\t', " ");
    l.chars().filter(|c| !c.is_control()).collect()
}

async fn session(api: &ApiClient, a: &DebugArgs) -> ExitCode {
    let env: Map<String, Value> = a.env.iter().map(|(k, v)| (k.clone(), json!(v))).collect();
    let mut body = json!({ "outils": a.outils, "env": env, "secrets": a.secrets });
    if matches!(a.net, Reseau::Jumeau) {
        body["net"] = json!("jumeau");
    }
    body["sortie_paquets"] = json!(a.sortie_paquets);
    if a.copie {
        body["copie"] = json!(true);
        eprintln!(
            "Copie de `{}` en préparation : secrets de débogage, volumes vides.",
            a.service
        );
    }
    for (k, v) in [("ttl", &a.ttl), ("instance", &a.instance)] {
        if let Some(v) = v {
            body[k] = json!(v);
        }
    }
    if a.tracer {
        if let Err(code) = crate::mfa::pas_a_travers(api) {
            return code;
        }
        let code = crate::mfa::read_hidden("Code affiché par l'application : ").await;
        let mut ask = json!({ "code": code });
        if let Some(i) = &a.instance {
            ask["instance"] = json!(i);
        }
        let path = format!("/v1/debug/{}/{}/cle", a.namespace, a.service);
        match call(api, "POST", &path, ask).await {
            Ok(v) => {
                body["tracer"] = json!(true);
                body["cle"] = v["cle"].clone();
                body["instance"] = v["instance"].clone();
            }
            Err((_, code)) => return code,
        }
    }
    let path = format!("/v1/debug/{}/{}/session", a.namespace, a.service);
    let io = match api.session(&path, &body).await {
        Ok(Ok(io)) => io,
        Ok(Err((_, v))) => return refused(&v),
        Err(e) => return fail(e),
    };
    let interactive = std::io::stdin().is_terminal();
    if interactive && !a.tracer {
        eprintln!(
            "Session ouverte à côté de `{}`. L'application est sous /cible, en lecture seule ; \
             tout le reste disparaît à la fin.",
            a.service
        );
    }
    // En traçage, le poste saisit des lignes entières : il garde son terminal.
    let raw = (interactive && !a.tracer).then(Raw::enter).flatten();
    let keys = if a.tracer { lines() } else { typed() };
    let end = attach(io, keys, raw.is_some(), a.tracer).await;
    drop(raw);
    match end {
        Ok((raison, code)) => {
            eprintln!("session finie : {raison}");
            if a.tracer {
                eprintln!(
                    "secrets du service à changer : `ruche secret rotate --service {} -n {}`",
                    a.service, a.namespace
                );
            }
            ExitCode::from(u8::try_from(code).unwrap_or(1))
        }
        Err(e) => fail(e),
    }
}

async fn pressed(int: &mut Option<Signal>) {
    if let Some(s) = int
        && s.recv().await.is_some()
    {
        return;
    }
    std::future::pending().await
}

/// Relaie le terminal jusqu'à la clôture.
async fn attach(
    io: SessionStream,
    mut keys: mpsc::Receiver<Trame>,
    raw: bool,
    lines: bool,
) -> std::io::Result<(String, i32)> {
    let mut resized = signal(SignalKind::window_change())?;
    let mut term = signal(SignalKind::terminate())?;
    let mut hup = signal(SignalKind::hangup())?;
    // En traçage, Ctrl-C vise le programme de la session, pas ce poste.
    let mut int = lines.then(|| signal(SignalKind::interrupt())).transpose()?;
    let (mut rx, mut tx) = tokio::io::split(io);
    let up = async move {
        if let Some(t) = size() {
            tx.write_all(&encode(&t)).await?;
        }
        loop {
            let t = tokio::select! {
                k = keys.recv() => k,
                () = pressed(&mut int) => Some(Trame::Interruption),
                _ = resized.recv() => match size() {
                    Some(t) => Some(t),
                    None => continue,
                },
            };
            match t {
                Some(t) => tx.write_all(&encode(&t)).await?,
                // Saisie finie : la session continue d'afficher.
                None => return std::future::pending::<std::io::Result<()>>().await,
            }
        }
    };
    let down = async {
        let mut d = Decodeur::default();
        let mut buf = vec![0u8; 16 * 1024];
        loop {
            while let Some(t) = d.suivante().map_err(std::io::Error::other)? {
                match t {
                    Trame::Donnees(o) => {
                        let mut out = std::io::stdout().lock();
                        out.write_all(&o)?;
                        out.flush()?;
                    }
                    Trame::Avis(a) => eprint!("ruche : {a}{}", eol(raw)),
                    Trame::Cloture { raison, code } => return Ok((raison, code)),
                    _ => {}
                }
            }
            let n = rx.read(&mut buf).await?;
            if n == 0 {
                return Err(std::io::Error::other("la connexion avec Ruche est coupée"));
            }
            d.push(&buf[..n]);
        }
    };
    tokio::pin!(up, down);
    tokio::select! {
        r = &mut down => r,
        // Plus rien ne part, mais la clôture est peut-être déjà en route.
        _ = &mut up => down.await,
        _ = term.recv() => Err(std::io::Error::other("interrompue")),
        _ = hup.recv() => Err(std::io::Error::other("terminal fermé")),
    }
}

fn eol(raw: bool) -> &'static str {
    if raw { "\r\n" } else { "\n" }
}
