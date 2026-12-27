//! `ruche logs` sans service : ce que fait Ruche lui-même.

use std::io::Write;
use std::path::Path;
use std::process::ExitCode;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use ruche_api::{ApiClient, ClientError};
use ruche_journal::{Entry, Level, Reader};

use crate::mfa::refused;
use crate::rendu::{Journal, Screen, zone};
use crate::{LogsArgs, fail};

/// Messages montrés sans autre demande, et au plus.
const LINES: u32 = 100;
const MAX: u32 = 10_000;
/// Rythme du suivi quand le journal est lu sur le disque.
const POLL: Duration = Duration::from_millis(500);

/// Messages arrivés à moins de cet écart : affichés ensemble, donc regroupés.
const BURST: Duration = Duration::from_millis(100);

/// Écrit les messages ; `false` si le lecteur est parti (`| head`).
fn show(j: &mut Journal, entries: &[Entry]) -> bool {
    let mut stdout = std::io::stdout().lock();
    stdout
        .write_all(j.render(entries).as_bytes())
        .and_then(|()| stdout.flush())
        .is_ok()
}

/// Ce que demande la ligne de commande.
struct Wanted {
    level: Level,
    lines: u32,
    /// Plus ancien message voulu, en millisecondes depuis 1970.
    since_ms: u64,
}

impl Wanted {
    fn new(a: &LogsArgs) -> Wanted {
        let now = SystemTime::now().duration_since(UNIX_EPOCH);
        let since = |d| now.unwrap_or_default().saturating_sub(d).as_millis() as u64;
        Wanted {
            level: a.niveau.unwrap_or(Level::Info),
            // Une période se montre en entier.
            lines: a
                .lignes
                .unwrap_or(if a.depuis.is_some() { MAX } else { LINES }),
            since_ms: a.depuis.map_or(0, since),
        }
    }

    /// Dit pourquoi rien ne s'affiche, ou qu'il en manque.
    fn explain(&self, a: &LogsArgs, received: usize, shown: usize) {
        if shown == 0 && self.lines > 0 {
            let when = if a.depuis.is_some() {
                " depuis ce moment"
            } else {
                ""
            };
            eprintln!("(aucun message de ce niveau ou plus grave{when})");
        } else if a.depuis.is_some()
            && a.lignes.is_none()
            && received == shown
            && shown == MAX as usize
        {
            eprintln!("({MAX} derniers messages ; réduisez avec --depuis ou --niveau)");
        }
    }
}

pub(crate) async fn run(api: &ApiClient, a: &LogsArgs) -> ExitCode {
    let w = Wanted::new(a);
    let screen = Screen::new(a.couleur);
    let mut path = format!("/v1/journal?lignes={}&niveau={}", w.lines, w.level.as_str());
    if a.suivre {
        path += "&suivre=1";
    }
    let mut events = match api.stream(&path).await {
        Ok(Ok(l)) => l,
        Ok(Err((_, v))) => return refused(&v),
        // Démon arrêté : c'est là que son journal sert le plus.
        Err(e @ ClientError::Connect { .. }) => return on_disk(a, &w, screen, &e).await,
        Err(e) => return fail(e),
    };
    screen.title(&format!("── journal de Ruche (heure locale, {})", zone()));
    let mut journal = Journal::new(screen);
    let (mut received, mut shown) = (0, 0);
    let mut batch: Vec<Entry> = Vec::new();
    loop {
        // Le suivi n'attend pas la fin pour montrer ce qu'il a.
        let next = match a.suivre && !batch.is_empty() {
            true => tokio::time::timeout(BURST, events.next_line()).await,
            false => Ok(events.next_line().await),
        };
        if let Ok(Ok(Some(l))) = next {
            received += 1;
            let e = serde_json::from_str::<Entry>(&l).ok();
            batch.extend(e.filter(|e| e.at_ms >= w.since_ms));
            continue;
        }
        shown += batch.len();
        if !show(&mut journal, &std::mem::take(&mut batch)) {
            return ExitCode::SUCCESS;
        }
        if next.is_ok() {
            break;
        }
    }
    if a.suivre {
        screen.title("── suivi terminé : démon arrêté ou droit retiré");
    } else {
        w.explain(a, received, shown);
    }
    ExitCode::SUCCESS
}

async fn on_disk(a: &LogsArgs, w: &Wanted, screen: Screen, why: &ClientError) -> ExitCode {
    let dir: &Path = &a.data;
    // Sans journal ni droit de le lire, reste la raison de départ.
    let exists = std::fs::metadata(dir.join(ruche_journal::MAIN)).is_ok();
    let (mut last, mut reader) = match Reader::open(dir, w.level, w.lines as usize) {
        Ok(r) if exists => r,
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
            fail(why);
            eprintln!("   = aide : root peut lire le journal de Ruche même démon arrêté");
            return ExitCode::FAILURE;
        }
        Ok(_) => {
            fail(why);
            eprintln!(
                "   = aide : aucun journal dans {} ; autre dossier : `--data`",
                dir.display()
            );
            return ExitCode::FAILURE;
        }
        Err(e) => return fail(format!("{} : {e}", dir.display())),
    };
    screen.title(&format!(
        "── le démon ne répond pas : journal lu dans {} (heure locale, {})",
        dir.display(),
        zone()
    ));
    let mut journal = Journal::new(screen);
    let received = last.len();
    last.retain(|e| e.at_ms >= w.since_ms);
    if !show(&mut journal, &last) {
        return ExitCode::SUCCESS;
    }
    if !a.suivre {
        w.explain(a, received, last.len());
        return ExitCode::SUCCESS;
    }
    loop {
        tokio::time::sleep(POLL).await;
        let new = reader.more();
        if !new.is_empty() && !show(&mut journal, &new) {
            return ExitCode::SUCCESS;
        }
    }
}
