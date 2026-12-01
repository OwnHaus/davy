//! `davy healthcheck`: asks a server's `/healthz` and exits 0 when it
//! answers `200`, 1 otherwise. For Docker's `HEALTHCHECK`, as the image has
//! no shell and no curl, and for any supervisor that runs a command.

use super::Settings;
use std::{
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    path::PathBuf,
    time::Duration,
};
use url::Url;

/// How long the server may take to answer.
const TIMEOUT: Duration = Duration::from_secs(5);
/// Where a server listens when nothing says otherwise.
const DEFAULT: &str = "127.0.0.1:8000";

#[derive(clap::Args)]
pub struct Args {
    /// The health endpoint, such as http://127.0.0.1:8000/healthz. Without
    /// it, the listen address of --data's setup.json, or 127.0.0.1:8000.
    pub url: Option<Url>,
    #[arg(long)]
    pub data: Option<PathBuf>,
}

/// The URL to ask: the one given, else `/healthz` on the listen address
/// `davy setup` wrote, else on [`DEFAULT`].
pub fn url(args: &Args) -> anyhow::Result<Url> {
    if let Some(url) = &args.url {
        anyhow::ensure!(
            matches!(url.scheme(), "http" | "https"),
            "the URL must start with http:// or https://"
        );
        return Ok(url.clone());
    }
    let listen = match &args.data {
        Some(data) => Settings::load(data)?.listen,
        None => DEFAULT.to_owned(),
    };
    let addr: SocketAddr = listen.parse()?;
    Ok(Url::parse(&format!("http://{}/healthz", reachable(addr)))?)
}

/// `addr` as a client on this machine reaches it: a server that listens on
/// every address answers on the loopback one of its family.
fn reachable(addr: SocketAddr) -> SocketAddr {
    let ip = match addr.ip() {
        IpAddr::V4(ip) if ip.is_unspecified() => IpAddr::V4(Ipv4Addr::LOCALHOST),
        IpAddr::V6(ip) if ip.is_unspecified() => IpAddr::V6(Ipv6Addr::LOCALHOST),
        ip => ip,
    };
    SocketAddr::new(ip, addr.port())
}

/// Asks the endpoint once. An answer other than `200`, or none within
/// [`TIMEOUT`], is an error, which exits 1.
pub async fn run(args: &Args) -> anyhow::Result<()> {
    let url = url(args)?;
    // A proxy from the environment would answer for a server it cannot
    // see, and redirects lead away from the server asked.
    let client = reqwest::Client::builder()
        .timeout(TIMEOUT)
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .build()?;
    let answer = client
        .get(url.clone())
        .send()
        .await
        .map_err(|e| anyhow::anyhow!("{url} does not answer: {}", crate::net::error_text(e)))?;
    let status = answer.status();
    if status == reqwest::StatusCode::OK {
        return Ok(());
    }
    let body = answer.text().await.unwrap_or_default();
    let body: String = body.chars().take(200).collect();
    anyhow::bail!("{url} answered {}: {body}", status.as_u16())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(url: Option<&str>, data: Option<PathBuf>) -> Args {
        Args {
            url: url.map(|u| Url::parse(u).unwrap()),
            data,
        }
    }

    #[test]
    fn the_url_comes_from_the_argument_the_setup_or_the_default() {
        let given = args(Some("http://10.0.0.5:9000/healthz"), None);
        assert_eq!(
            url(&given).unwrap().as_str(),
            "http://10.0.0.5:9000/healthz"
        );
        assert_eq!(
            url(&args(None, None)).unwrap().as_str(),
            "http://127.0.0.1:8000/healthz"
        );
        for (listen, asked) in [
            ("0.0.0.0:8000", "http://127.0.0.1:8000/healthz"),
            ("[::]:8001", "http://[::1]:8001/healthz"),
            ("192.168.1.5:8002", "http://192.168.1.5:8002/healthz"),
        ] {
            let data = crate::test_support::scratch("healthcheck-setup");
            std::fs::create_dir_all(&data).unwrap();
            let settings = Settings {
                public_url: "https://davy.example.com".to_owned(),
                listen: listen.to_owned(),
                mail_from: None,
                trusted_proxies: vec![],
            };
            let text = serde_json::to_string(&settings).unwrap();
            std::fs::write(data.join(super::super::SETTINGS_FILE), text).unwrap();
            assert_eq!(url(&args(None, Some(data))).unwrap().as_str(), asked);
        }
        assert!(url(&args(Some("ftp://example.com/"), None)).is_err());
    }

    #[tokio::test]
    async fn only_a_200_is_healthy() {
        for (status, healthy) in [(200, true), (503, false), (302, false)] {
            let app = axum::Router::new().route(
                "/healthz",
                axum::routing::get(move || async move {
                    axum::http::StatusCode::from_u16(status).unwrap()
                }),
            );
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let server = tokio::spawn(async move { axum::serve(listener, app).await });
            let asked = format!("http://{addr}/healthz");
            let r = run(&args(Some(&asked), None)).await;
            assert_eq!(r.is_ok(), healthy, "{status}: {r:?}");
            server.abort();
        }
    }
}
