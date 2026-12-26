//! Dans son propre processus : ce test épuise les descripteurs.
mod common;

use std::time::Duration;

use common::*;
use ruche_api::ApiClient;
use rustix::process::{Resource, Rlimit, getrlimit, setrlimit};

/// Plus de descripteur libre : l'API attend, elle ne s'arrête pas.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn api_survives_running_out_of_descriptors() {
    let env = start(admin(), false).await;
    let c = ApiClient::new(&env.socket);
    assert_eq!(
        c.request("GET", "/v1/status", None, &[]).await.unwrap().0,
        200
    );
    let max = getrlimit(Resource::Nofile).maximum;
    let low = Rlimit {
        current: Some(256),
        maximum: max,
    };
    setrlimit(Resource::Nofile, low).unwrap();
    let mut all = Vec::new();
    while let Ok(f) = std::fs::File::open("/dev/null") {
        all.push(f);
    }
    // Un descripteur pour le poste, aucun pour le démon.
    all.pop();
    let post = std::os::unix::net::UnixStream::connect(&env.socket).unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;
    drop((all, post));
    tokio::time::sleep(Duration::from_millis(500)).await;
    let r = c.request("GET", "/v1/status", None, &[]).await;
    assert_eq!(r.expect("API arrêtée").0, 200);
}
