//! Compare against the operator's public model-list endpoint, never using
//! credentials, URLs or redirect targets supplied by a browser.
use super::*;
use kurouter_core::{cpa::Comparison, oauth::unix_time, plugins::Info};
use serde_json::{Value, json};
use std::{
    collections::BTreeSet,
    time::{Duration, Instant},
};

#[derive(Default)]
pub(super) struct Catalog {
    sample: AsyncMutex<Option<(Instant, Sample)>>,
}
#[derive(Clone)]
struct Sample {
    at: u64,
    models: Option<BTreeSet<String>>,
}
pub(super) struct Report {
    pub counts: Comparison,
    pub imported: usize,
    pub sampled_at: Option<u64>,
    pub unavailable: bool,
}
impl Report {
    pub fn data(&self) -> Value {
        let mut v = json!(&self.counts);
        v["source"] = json!(if self.sampled_at.is_some() {
            "live"
        } else {
            "import"
        });
        v["imported"] = json!(self.imported);
        v["checked_at"] = json!(self.sampled_at);
        v["available"] = json!(!self.unavailable && self.counts.expected > 0);
        if self.unavailable || self.counts.expected == 0 || self.counts.published.is_none() {
            for k in ["missing", "extra", "missing_count", "extra_count"] {
                v[k] = Value::Null;
            }
            if self.unavailable {
                v["expected"] = Value::Null;
            }
        }
        v
    }
}
#[derive(Deserialize)]
struct PublicList {
    data: Vec<Model>,
}
#[derive(Deserialize)]
struct Model {
    id: String,
}

async fn fetch(source: &str) -> Option<BTreeSet<String>> {
    let url = reqwest::Url::parse(source.trim()).ok()?;
    if !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return None;
    }
    let ip = url
        .host_str()?
        .trim_matches(['[', ']'])
        .parse::<std::net::IpAddr>()
        .ok()?;
    // Deployment-only local, LAN or Tailscale address. No proxy, redirects or DNS.
    let private = match ip {
        std::net::IpAddr::V4(v) => {
            v.is_private() || (v.octets()[0] == 100 && (64..128).contains(&v.octets()[1]))
        }
        std::net::IpAddr::V6(v) => v.is_unique_local(),
    };
    if !(ip.is_loopback() || private)
        || url.scheme() != "http"
        || !matches!(url.path(), "/api/models" | "/v1/models")
    {
        return None;
    }
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_millis(2200))
        .build()
        .ok()?;
    // cpa-keys serves its public catalog to web clients and treats SDK
    // clients on /api/models as authenticated inference clients.
    let mut request = client.get(url.clone()).header("accept", "application/json");
    if url.path() == "/api/models" {
        request = request.header(
            "user-agent",
            "Mozilla/5.0 (compatible; Kurouter/0.1; public catalog)",
        );
    }
    let mut res = request.send().await.ok()?;
    if res.status() != StatusCode::OK {
        return None;
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = res.chunk().await.ok()? {
        if bytes.len() + chunk.len() > 2 * 1024 * 1024 {
            return None;
        }
        bytes.extend_from_slice(&chunk);
    }
    let list: PublicList = serde_json::from_slice(&bytes).ok()?;
    // cpa-keys also emits {"data":[]} when its upstream is unreachable.
    if list.data.is_empty() || list.data.len() > 4096 {
        return None;
    }
    let mut models = BTreeSet::new();
    for model in list.data {
        let name = model.id;
        if name.trim().is_empty() || name.len() > 256 || name.chars().any(char::is_control) {
            return None;
        }
        models.insert(name);
    }
    Some(models)
}
impl Web {
    pub(super) async fn comparison(
        &self,
        gateway: Option<&kurouter_core::Gateway>,
        plugins: &[Info],
        refresh: bool,
    ) -> Option<Report> {
        let inventory = &self.service.inventory;
        if !inventory.imported {
            return None;
        }
        let sample = if let Some(raw) = kurouter_core::config::env("CPA_CATALOG_URL") {
            let requested = Instant::now();
            let mut guard = self.catalog.sample.lock().await;
            if let Some((when, s)) = &*guard
                && (*when >= requested || (!refresh && when.elapsed() < Duration::from_secs(3)))
            {
                Some(s.clone())
            } else {
                let sample = Sample {
                    models: fetch(&raw.to_string_lossy()).await,
                    at: unix_time(),
                };
                *guard = Some((Instant::now(), sample.clone()));
                Some(sample)
            }
        } else {
            None
        };
        let models = match gateway {
            Some(g) => g.published_models().await.ok(),
            None => None,
        };
        let imported = inventory.expected_count();
        let baseline = sample.as_ref().and_then(|s| s.models.as_ref());
        let mut counts = inventory.compare_with(models, plugins, baseline);
        let unavailable = sample.is_some() && baseline.is_none();
        if unavailable {
            counts.missing.clear();
            counts.extra.clear();
            counts.missing_count = 0;
            counts.extra_count = 0;
        }
        Some(Report {
            counts,
            imported,
            sampled_at: sample.map(|s| s.at),
            unavailable,
        })
    }
}
