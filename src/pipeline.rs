use std::collections::{HashMap, HashSet};

use axum::http::HeaderMap;
use serde_yaml_ng::{Mapping, Value};

use crate::config::{Config, Profile};
use crate::error::AppError;
use crate::merge::merge;
use crate::source::{Loader, Source, Target};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Kind {
    Rule,
    Proxy,
}

impl Kind {
    pub const ALL: [Kind; 2] = [Kind::Rule, Kind::Proxy];

    /// Top-level config key holding providers of this kind.
    pub fn key(self) -> &'static str {
        match self {
            Kind::Rule => "rule-providers",
            Kind::Proxy => "proxy-providers",
        }
    }

    /// Path segment in `/provider/{kind}/{name}`.
    pub fn segment(self) -> &'static str {
        match self {
            Kind::Rule => "rule",
            Kind::Proxy => "proxy",
        }
    }

    pub fn from_segment(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|k| k.segment() == s)
    }
}

type Targets = HashMap<(Kind, String), Target>;

/// Merged config whose providers' `url`s all have a resolved [`Target`].
#[derive(Debug)]
pub struct Resolved {
    pub config: Mapping,
    /// Passthrough headers of the remote base config (empty when local).
    pub base_headers: HeaderMap,
    pub targets: Targets,
}

/// Provider name as used in URLs; scalar keys are stringified.
pub fn provider_name(key: &Value) -> Option<String> {
    match key {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(b.to_string()),
        _ => None,
    }
}

/// The provider's `url` if it is a string; other providers are left alone.
pub fn provider_url(provider: &Value) -> Option<&str> {
    provider.get("url").and_then(Value::as_str)
}

/// load base → expand `<<` → resolve → [load profile → expand → resolve → merge] (design §4).
pub async fn run(
    config: &Config,
    loader: &Loader,
    profile: &Profile,
) -> Result<Resolved, AppError> {
    let base = loader.load(&config.base_config).await?;
    let mut doc = parse_doc(&base.body, "base config")?;
    let mut candidates = resolve_doc(&doc, &config.base_config)?;

    if profile.merge {
        let src = config.profile_dir.child(&format!("{}.yml", profile.root));
        let fetched = loader.load(&src).await?;
        let pdoc = parse_doc(&fetched.body, "profile")?;
        // Only providers whose `url` the profile sets are re-resolved; others keep the base's.
        candidates.extend(resolve_doc(&pdoc, &src)?);
        doc = merge(doc, pdoc).map_err(|e| {
            AppError::internal("cannot merge profile", format!("{}: {e}", profile.name))
        })?;
    }

    let mut targets = Targets::new();
    for (kind, name, _) in url_providers(&doc)? {
        let target = candidates.remove(&(kind, name.clone())).ok_or_else(|| {
            AppError::internal(
                "cannot resolve provider",
                format!("{} {name}: no candidate", kind.key()),
            )
        })?;
        let target = target.map_err(|e| AppError::bad_request("unsupported provider url", e))?;
        targets.insert((kind, name), target);
    }
    Ok(Resolved {
        config: doc,
        base_headers: base.headers.clone(),
        targets,
    })
}

/// `(kind, name, url)` of every provider with a string `url`.
fn url_providers(doc: &Mapping) -> Result<Vec<(Kind, String, &str)>, AppError> {
    let mut out = Vec::new();
    for kind in Kind::ALL {
        let Some(Value::Mapping(providers)) = doc.get(kind.key()) else {
            continue;
        };
        for (key, provider) in providers {
            let Some(url) = provider_url(provider) else {
                continue;
            };
            let name = provider_name(key).ok_or_else(|| {
                AppError::internal(
                    "invalid provider name",
                    format!("{}: non-scalar key", kind.key()),
                )
            })?;
            out.push((kind, name, url));
        }
    }
    Ok(out)
}

/// Per-document resolution; errors are kept so a provider overridden by the profile does not
/// fail on the base's unusable url.
type Candidates = HashMap<(Kind, String), Result<Target, String>>;

fn resolve_doc(doc: &Mapping, src: &Source) -> Result<Candidates, AppError> {
    Ok(url_providers(doc)?
        .into_iter()
        .map(|(kind, name, url)| ((kind, name), src.resolve_ref(url)))
        .collect())
}

fn parse_doc(body: &[u8], what: &'static str) -> Result<Mapping, AppError> {
    let invalid = |e: String| AppError::internal("invalid yaml", format!("{what}: {e}"));
    let mut value: Value = serde_yaml_ng::from_slice(body).map_err(|e| invalid(e.to_string()))?;
    expand_merge_keys(&mut value).map_err(invalid)?;
    match value {
        Value::Mapping(m) => Ok(m),
        Value::Null => Ok(Mapping::new()),
        _ => Err(invalid("top level is not a mapping".to_owned())),
    }
}

/// Expands `<<` merge keys in place. Unlike `Value::apply_merge`, this preserves key order
/// (merged keys take the position of `<<`) and handles merge sources that themselves use `<<`.
fn expand_merge_keys(value: &mut Value) -> Result<(), String> {
    match value {
        Value::Mapping(map) => {
            for child in map.values_mut() {
                expand_merge_keys(child)?;
            }
            if !map.contains_key("<<") {
                return Ok(());
            }
            let old = std::mem::take(map);
            let explicit: HashSet<Value> = old
                .keys()
                .filter(|k| k.as_str() != Some("<<"))
                .cloned()
                .collect();
            for (key, value) in old {
                if key.as_str() != Some("<<") {
                    map.insert(key, value);
                    continue;
                }
                let sources = match value {
                    Value::Mapping(m) => vec![m],
                    Value::Sequence(seq) => seq
                        .into_iter()
                        .map(|v| match v {
                            Value::Mapping(m) => Ok(m),
                            _ => Err("merge sequence element is not a mapping".to_owned()),
                        })
                        .collect::<Result<_, _>>()?,
                    _ => return Err("merge value is not a mapping".to_owned()),
                };
                // Earlier sources win over later ones; explicit keys win over all.
                for (k, v) in sources.into_iter().flatten() {
                    if !explicit.contains(&k) && !map.contains_key(&k) {
                        map.insert(k, v);
                    }
                }
            }
        }
        Value::Sequence(seq) => {
            for v in seq {
                expand_merge_keys(v)?;
            }
        }
        Value::Tagged(t) => expand_merge_keys(&mut t.value)?,
        _ => {}
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use axum::Router;
    use axum::extract::{Path as UrlPath, State};
    use axum::http::StatusCode;
    use url::Url;

    #[test]
    fn expand_merge_preserves_order() {
        let mut v: Value = serde_yaml_ng::from_str(
            "base: &b {type: http, interval: 3600}\nmore: &m {<<: *b, behavior: domain}\nx:\n  name: a\n  <<: *m\n  interval: 60\n",
        )
        .unwrap();
        expand_merge_keys(&mut v).unwrap();
        let x = v["x"].as_mapping().unwrap();
        let keys: Vec<_> = x.keys().map(|k| k.as_str().unwrap()).collect();
        assert_eq!(keys, ["name", "type", "behavior", "interval"]);
        assert_eq!(x["interval"], Value::from(60));
        assert!(!serde_yaml_ng::to_string(&v).unwrap().contains("<<"));
    }

    #[derive(Default)]
    struct Hits(std::sync::Mutex<HashMap<String, usize>>, AtomicUsize);

    async fn serve_file(
        State(hits): State<Arc<Hits>>,
        UrlPath(file): UrlPath<String>,
    ) -> (StatusCode, String) {
        hits.1.fetch_add(1, Ordering::SeqCst);
        *hits.0.lock().unwrap().entry(file.clone()).or_default() += 1;
        match file.as_str() {
            "base.yml" => (
                StatusCode::OK,
                "rules: ['MATCH,DIRECT']\nrule-providers:\n  r: {type: http, behavior: domain, url: rules/r.yaml, interval: 3600}\n".into(),
            ),
            "work.yml" => (
                StatusCode::OK,
                "prepend-rules: ['DOMAIN,a.com,DIRECT']\nrule-providers:\n  r: {interval: 60}\n  corp: {type: http, url: ./p/corp.yaml}\n".into(),
            ),
            "default.yml" => (StatusCode::OK, "mode: global\n".into()),
            _ => (StatusCode::NOT_FOUND, String::new()),
        }
    }

    async fn upstream() -> (Url, Arc<Hits>) {
        let hits = Arc::new(Hits::default());
        let app = Router::new()
            .route("/c/{file}", axum::routing::get(serve_file))
            .with_state(hits.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (
            Url::parse(&format!("http://{addr}/c/base.yml")).unwrap(),
            hits,
        )
    }

    fn config(base: &Url, ttl: u64) -> (Config, Loader) {
        let text = format!(
            "base-config: {base}\ncache-ttl: {ttl}\nprofiles:\n  default: {{token: d}}\n  work: {{token: w, merge: true}}\n  team: {{extends: work}}\n  guest: {{token: g}}\n  missing: {{token: m, merge: true}}\n"
        );
        let config = Config::parse(&text, Path::new("/")).unwrap();
        let loader = Loader::new(config.user_agent.clone(), config.cache_ttl).unwrap();
        (config, loader)
    }

    fn profile<'a>(c: &'a Config, name: &str) -> &'a Profile {
        c.profiles.iter().find(|p| p.name == name).unwrap()
    }

    #[tokio::test]
    async fn merge_false_never_reads_profile() {
        let (base, hits) = upstream().await;
        let (c, loader) = config(&base, 0);
        let out = run(&c, &loader, profile(&c, "guest")).await.unwrap();
        assert_eq!(hits.0.lock().unwrap().get("guest.yml"), None);
        assert_eq!(hits.1.load(Ordering::SeqCst), 1);
        assert_eq!(out.targets.len(), 1);
        run(&c, &loader, profile(&c, "default")).await.unwrap();
        assert_eq!(hits.0.lock().unwrap().get("default.yml"), None);
    }

    #[tokio::test]
    async fn default_with_merge_true_reads_default_file() {
        let (base, hits) = upstream().await;
        let text =
            format!("base-config: {base}\nprofiles:\n  default: {{token: d, merge: true}}\n");
        let c = Config::parse(&text, Path::new("/")).unwrap();
        let loader = Loader::new(c.user_agent.clone(), c.cache_ttl).unwrap();
        let out = run(&c, &loader, profile(&c, "default")).await.unwrap();
        assert_eq!(hits.0.lock().unwrap()["default.yml"], 1);
        assert_eq!(out.config["mode"], Value::from("global"));
    }

    #[tokio::test]
    async fn merges_and_resolves_against_each_document() {
        let (base, hits) = upstream().await;
        let (c, loader) = config(&base, 60);
        let out = run(&c, &loader, profile(&c, "work")).await.unwrap();
        let root = base.join("./").unwrap();
        assert_eq!(
            out.targets[&(Kind::Rule, "r".into())],
            Target::Remote(root.join("rules/r.yaml").unwrap())
        );
        assert_eq!(
            out.targets[&(Kind::Rule, "corp".into())],
            Target::Remote(root.join("p/corp.yaml").unwrap())
        );
        assert_eq!(
            out.config["rule-providers"]["r"]["interval"],
            Value::from(60)
        );
        assert_eq!(out.config["rules"].as_sequence().unwrap().len(), 2);

        // Second run is served from the TTL cache.
        run(&c, &loader, profile(&c, "work")).await.unwrap();
        assert_eq!(hits.0.lock().unwrap()["base.yml"], 1);
        assert_eq!(hits.0.lock().unwrap()["work.yml"], 1);
    }

    #[tokio::test]
    async fn extends_reads_parent_profile_file() {
        let (base, hits) = upstream().await;
        let (c, loader) = config(&base, 0);
        let out = run(&c, &loader, profile(&c, "team")).await.unwrap();
        assert_eq!(hits.0.lock().unwrap()["work.yml"], 1);
        assert_eq!(hits.0.lock().unwrap().get("team.yml"), None);
        assert_eq!(out.config["rules"].as_sequence().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn missing_profile_file_is_404() {
        let (base, _) = upstream().await;
        let (c, loader) = config(&base, 0);
        let err = run(&c, &loader, profile(&c, "missing")).await.unwrap_err();
        assert_eq!(err.status, StatusCode::NOT_FOUND);
    }
}
