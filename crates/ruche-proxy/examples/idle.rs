//! Mesure de la mémoire du proxy au repos : `cargo run --release --example idle`.
//! Écoute HTTPS sur 127.0.0.1:18443 (hôte `a.test`) vers un amont local,
//! puis affiche le RSS après 100 requêtes servies par un client externe.

use std::sync::Arc;

use ruche_config::HttpMode;
use ruche_proxy::certs::{CertSource, StaticCerts};
use ruche_proxy::table::HttpsRoute;
use ruche_proxy::{IngressConfig, RouteTable, run_ingress};

fn main() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    rt.block_on(async {
        let up = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("amont");
        let up_addr = up.local_addr().expect("adresse");
        tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            while let Ok((mut s, _)) = up.accept().await {
                tokio::spawn(async move {
                    let mut b = [0u8; 2048];
                    let _ = s.read(&mut b).await;
                    let _ = s
                        .write_all(
                            b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                        )
                        .await;
                });
            }
        });
        let key = rcgen::KeyPair::generate().expect("clé");
        let cert = rcgen::CertificateParams::new(vec!["a.test".to_string()])
            .expect("params")
            .self_signed(&key)
            .expect("cert");
        #[allow(deprecated)]
        let provider = rustls::crypto::ring::default_provider();
        let der = rustls::pki_types::PrivateKeyDer::try_from(key.serialize_der()).expect("der");
        let sk = provider
            .key_provider
            .load_private_key(der)
            .expect("clé rustls");
        let certs = StaticCerts::default();
        certs.insert(
            "a.test",
            Arc::new(rustls::sign::CertifiedKey::new(
                vec![cert.der().clone()],
                sk,
            )),
        );
        let certs: Arc<dyn CertSource> = Arc::new(certs);
        let table = RouteTable {
            https: vec![HttpsRoute {
                namespace: "m".into(),
                host: "a.test".into(),
                path: "/".into(),
                http: HttpMode::Refuse,
                upstreams: vec![up_addr],
                machines: vec![],
            }],
            ..RouteTable::default()
        };
        let (_tx, rx) = tokio::sync::watch::channel(Arc::new(table));
        let (_stx, srx) = tokio::sync::watch::channel(false);
        let cfg = IngressConfig {
            https: "127.0.0.1:18443".parse().expect("adresse"),
            http: "127.0.0.1:18080".parse().expect("adresse"),
            tls_bind: "127.0.0.1".parse().expect("adresse"),
        };
        eprintln!("prêt, pid {}", std::process::id());
        let _ = run_ingress(
            cfg,
            rx,
            certs,
            ruche_proxy::aucune_machine(),
            srx,
            Arc::default(),
        )
        .await;
    });
}
