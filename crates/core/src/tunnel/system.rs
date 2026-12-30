//! Read-only view of a separately managed cloudflared. No token, config writes
//! or service control. Only report local destinations for the configured hosts.
use super::*;
use std::net::SocketAddr;

#[derive(Deserialize)]
struct Config {
    metrics: SocketAddr,
    ingress: Vec<Rule>,
}
#[derive(Deserialize)]
struct Rule {
    hostname: Option<String>,
    path: Option<String>,
    service: String,
}

#[derive(Serialize, Default)]
pub struct External {
    pub ready: Option<bool>,
    pub connections: Option<u64>,
    pub version: Option<String>,
    pub routes: Vec<Forward>,
    pub checked_at: u64,
    pub config_read: bool,
}
#[derive(Serialize)]
pub struct Forward {
    pub domain: String,
    pub path: String,
    pub port: u16,
}
impl External {
    pub fn label(&self) -> &'static str {
        match self.ready {
            Some(true) => "已连接",
            Some(false) => "未就绪",
            None => "状态未知",
        }
    }
}

fn config(file: PathBuf) -> Option<Config> {
    use std::io::Read;
    if !file.is_absolute() || !file.is_file() {
        return None;
    }
    let mut data = Vec::new();
    std::fs::File::open(file)
        .ok()?
        .take(65537)
        .read_to_end(&mut data)
        .ok()?;
    if data.len() > 65536 {
        return None;
    }
    let cfg: Config = serde_yaml::from_slice(&data).ok()?;
    (cfg.metrics.ip().is_loopback() && cfg.metrics.port() != 0 && cfg.ingress.len() <= 128)
        .then_some(cfg)
}
fn project(rule: Rule, origins: &[String]) -> Option<Forward> {
    let domain = rule.hostname?.to_ascii_lowercase();
    if !origins.iter().any(|o| o == &format!("https://{domain}")) {
        return None;
    }
    let dest: SocketAddr = rule.service.strip_prefix("http://")?.parse().ok()?;
    if dest.ip() != std::net::Ipv4Addr::LOCALHOST || dest.port() == 0 {
        return None;
    }
    let path = rule.path.unwrap_or_default();
    if path.len() > 400 || path.chars().any(char::is_control) {
        return None;
    }
    Some(Forward {
        domain,
        path,
        port: dest.port(),
    })
}
async fn ready(client: &reqwest::Client, endpoint: SocketAddr) -> Option<(bool, u64)> {
    let res = client
        .get(format!("http://{endpoint}/ready"))
        .send()
        .await
        .ok()?;
    let status = res.status().as_u16();
    if !matches!(status, 200 | 503) {
        return None;
    }
    let mut body = Vec::new();
    let mut res = res;
    while let Some(part) = res.chunk().await.ok()? {
        if body.len() + part.len() > 4096 {
            return None;
        }
        body.extend_from_slice(&part);
    }
    let value: serde_json::Value = serde_json::from_slice(&body).ok()?;
    let connections = value["readyConnections"].as_u64()?;
    if value["status"].as_u64() != Some(status.into()) {
        return None;
    }
    Some((status == 200 && connections > 0, connections))
}
async fn version(client: &reqwest::Client, endpoint: SocketAddr) -> Option<String> {
    let res = client
        .get(format!("http://{endpoint}/metrics"))
        .send()
        .await
        .ok()?;
    let bytes = read_limited(res, 512 * 1024).await.ok()?;
    let line = std::str::from_utf8(&bytes)
        .ok()?
        .lines()
        .find(|l| l.starts_with("build_info{") || l.starts_with("cloudflared_build_info{"))?;
    let value = line
        .split_once('{')?
        .1
        .split(',')
        .find_map(|p| p.trim().strip_prefix("version=\""))?
        .split_once('"')?
        .0;
    (!value.is_empty()
        && value.len() <= 48
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b".-_".contains(&b)))
    .then(|| value.to_owned())
}
pub async fn inspect(file: PathBuf, origins: Vec<String>) -> External {
    let mut out = External {
        checked_at: crate::oauth::unix_time(),
        ..Default::default()
    };
    let Ok(Some(cfg)) = tokio::task::spawn_blocking(move || config(file)).await else {
        return out;
    };
    out.config_read = true;
    out.routes = cfg
        .ingress
        .into_iter()
        .filter_map(|rule| project(rule, &origins))
        .collect();
    let Ok(client) = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_millis(900))
        .build()
    else {
        return out;
    };
    let (state, build) = tokio::join!(ready(&client, cfg.metrics), version(&client, cfg.metrics));
    out.version = build;
    if let Some((ok, n)) = state {
        out.ready = Some(ok);
        out.connections = Some(n);
    }
    out
}
