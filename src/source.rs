use std::collections::HashMap;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::http::header::USER_AGENT;
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use bytes::Bytes;
use url::Url;

use crate::error::AppError;

/// Timeout for every upstream request.
pub const UPSTREAM_TIMEOUT: Duration = Duration::from_secs(30);

/// Upstream response headers passed through to the client (design §6).
pub const PASSTHROUGH_HEADERS: [&str; 3] = [
    "subscription-userinfo",
    "profile-update-interval",
    "content-disposition",
];

/// Where a config document (base config or `{p}.yml`) lives.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Source {
    Local(PathBuf),
    Remote(Url),
}

/// Absolute location of a provider, resolved against the document that declared it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    Remote(Url),
    /// `path` must stay inside `root` (the declaring document's directory) after canonicalization;
    /// checked by [`read_local_provider`].
    Local {
        path: PathBuf,
        root: PathBuf,
    },
}

impl Source {
    /// http(s) URL, or a local path resolved against `cwd`.
    pub fn parse(s: &str, cwd: &Path) -> Result<Self, String> {
        match Url::parse(s) {
            Ok(url) if matches!(url.scheme(), "http" | "https") => Ok(Self::Remote(url)),
            Ok(url) => Err(format!("unsupported scheme {:?}", url.scheme())),
            Err(_) => Ok(Self::Local(cwd.join(s))),
        }
    }

    /// Like [`Source::parse`], but a remote directory always ends with `/` so `join` appends.
    pub fn parse_dir(s: &str, cwd: &Path) -> Result<Self, String> {
        Ok(match Self::parse(s, cwd)? {
            Self::Remote(mut url) if !url.path().ends_with('/') => {
                url.set_path(&format!("{}/", url.path()));
                Self::Remote(url)
            }
            other => other,
        })
    }

    /// Directory containing this document.
    pub fn parent_dir(&self) -> Self {
        match self {
            Self::Local(path) => Self::Local(path.parent().unwrap_or(Path::new("")).to_path_buf()),
            Self::Remote(url) => Self::Remote(url.join("./").expect("http(s) URL is a valid base")),
        }
    }

    /// `file` inside this directory source. `file` must be a plain file name.
    pub fn child(&self, file: &str) -> Self {
        match self {
            Self::Local(dir) => Self::Local(dir.join(file)),
            Self::Remote(url) => Self::Remote(url.join(file).expect("http(s) URL is a valid base")),
        }
    }

    /// Resolves a provider `url` declared in this document (design §4.3).
    pub fn resolve_ref(&self, s: &str) -> Result<Target, String> {
        match Url::parse(s) {
            Ok(url) if matches!(url.scheme(), "http" | "https") => Ok(Target::Remote(url)),
            Ok(url) => Err(format!(
                "unsupported provider url scheme {:?}",
                url.scheme()
            )),
            Err(url::ParseError::RelativeUrlWithoutBase) => {
                if s.is_empty() {
                    return Err("empty provider url".to_owned());
                }
                if s.starts_with(['/', '\\']) {
                    return Err(format!("absolute provider url {s:?} is not allowed"));
                }
                match self {
                    Self::Remote(base) => base
                        .join(s)
                        .map(Target::Remote)
                        .map_err(|e| format!("cannot join provider url {s:?}: {e}")),
                    Self::Local(doc) => {
                        let root = doc.parent().unwrap_or(Path::new("")).to_path_buf();
                        Ok(Target::Local {
                            path: root.join(s),
                            root,
                        })
                    }
                }
            }
            Err(e) => Err(format!("invalid provider url {s:?}: {e}")),
        }
    }
}

fn describe(src: &Source) -> String {
    match src {
        Source::Local(p) => p.display().to_string(),
        Source::Remote(u) => u.to_string(),
    }
}

/// Reads a local provider file after verifying it does not escape its root.
pub async fn read_local_provider(path: &Path, root: &Path) -> Result<Vec<u8>, AppError> {
    let io_err = |e: std::io::Error, p: &Path| {
        if e.kind() == ErrorKind::NotFound {
            AppError::not_found("provider file not found", format!("{}: {e}", p.display()))
        } else {
            AppError::internal("cannot read provider", format!("{}: {e}", p.display()))
        }
    };
    let root = tokio::fs::canonicalize(root)
        .await
        .map_err(|e| io_err(e, root))?;
    let real = tokio::fs::canonicalize(path)
        .await
        .map_err(|e| io_err(e, path))?;
    if !real.starts_with(&root) {
        return Err(AppError::bad_request(
            "unsupported provider url",
            format!("{} escapes {}", real.display(), root.display()),
        ));
    }
    tokio::fs::read(&real).await.map_err(|e| io_err(e, &real))
}

/// Copies the listed headers from an upstream response.
pub fn pick_headers(from: &HeaderMap, names: &[&'static str]) -> HeaderMap {
    let mut out = HeaderMap::new();
    for &name in names {
        for value in from.get_all(name) {
            out.append(name, value.clone());
        }
    }
    out
}

/// A loaded document plus the passthrough headers of its upstream response (empty for local).
#[derive(Debug)]
pub struct Fetched {
    pub body: Bytes,
    pub headers: HeaderMap,
}

struct CacheEntry {
    at: Instant,
    data: Arc<Fetched>,
}

/// Loads base/profile documents; remote ones are cached per URL for `ttl`.
pub struct Loader {
    client: reqwest::Client,
    user_agent: HeaderValue,
    ttl: Duration,
    cache: Mutex<HashMap<Url, CacheEntry>>,
}

impl Loader {
    pub fn new(user_agent: HeaderValue, ttl: Duration) -> reqwest::Result<Self> {
        let client = reqwest::Client::builder()
            .timeout(UPSTREAM_TIMEOUT)
            .build()?;
        Ok(Self {
            client,
            user_agent,
            ttl,
            cache: Mutex::new(HashMap::new()),
        })
    }

    pub fn client(&self) -> &reqwest::Client {
        &self.client
    }

    pub async fn load(&self, src: &Source) -> Result<Arc<Fetched>, AppError> {
        match src {
            Source::Local(path) => match tokio::fs::read(path).await {
                Ok(body) => Ok(Arc::new(Fetched {
                    body: body.into(),
                    headers: HeaderMap::new(),
                })),
                Err(e) if e.kind() == ErrorKind::NotFound => Err(AppError::not_found(
                    "config not found",
                    format!("{}: {e}", describe(src)),
                )),
                Err(e) => Err(AppError::internal(
                    "cannot read config",
                    format!("{}: {e}", describe(src)),
                )),
            },
            Source::Remote(url) => {
                if let Some(hit) = self.cached(url) {
                    return Ok(hit);
                }
                let data = Arc::new(self.fetch(url).await?);
                if !self.ttl.is_zero() {
                    let now = Instant::now();
                    let mut cache = self.cache.lock().unwrap();
                    cache.retain(|_, e| now.duration_since(e.at) < self.ttl);
                    cache.insert(
                        url.clone(),
                        CacheEntry {
                            at: now,
                            data: data.clone(),
                        },
                    );
                }
                Ok(data)
            }
        }
    }

    fn cached(&self, url: &Url) -> Option<Arc<Fetched>> {
        if self.ttl.is_zero() {
            return None;
        }
        let cache = self.cache.lock().unwrap();
        cache
            .get(url)
            .filter(|e| e.at.elapsed() < self.ttl)
            .map(|e| e.data.clone())
    }

    async fn fetch(&self, url: &Url) -> Result<Fetched, AppError> {
        let resp = self
            .client
            .get(url.clone())
            .header(USER_AGENT, &self.user_agent)
            .send()
            .await
            .map_err(|e| AppError::bad_gateway(format!("{url}: {e}")))?;
        let status = resp.status();
        if status == StatusCode::NOT_FOUND {
            return Err(AppError::not_found(
                "config not found",
                format!("{url}: upstream 404"),
            ));
        }
        if !status.is_success() {
            return Err(AppError::bad_gateway(format!(
                "{url}: upstream status {status}"
            )));
        }
        let headers = pick_headers(resp.headers(), &PASSTHROUGH_HEADERS);
        let body = resp
            .bytes()
            .await
            .map_err(|e| AppError::bad_gateway(format!("{url}: {e}")))?;
        Ok(Fetched { body, headers })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn remote(s: &str) -> Source {
        Source::Remote(Url::parse(s).unwrap())
    }

    #[test]
    fn remote_relative_join() {
        let doc = remote("https://e.com/clash/base.yaml?k=v");
        assert_eq!(
            doc.resolve_ref("./rules/a.yaml").unwrap(),
            Target::Remote(Url::parse("https://e.com/clash/rules/a.yaml").unwrap())
        );
        assert_eq!(
            doc.resolve_ref("b.yaml").unwrap(),
            Target::Remote(Url::parse("https://e.com/clash/b.yaml").unwrap())
        );
        assert_eq!(
            doc.resolve_ref("https://x.com/r").unwrap(),
            Target::Remote(Url::parse("https://x.com/r").unwrap())
        );
    }

    #[test]
    fn local_relative_join() {
        let doc = Source::Local("/srv/conf/base.yml".into());
        assert_eq!(
            doc.resolve_ref("rules/a.yaml").unwrap(),
            Target::Local {
                path: "/srv/conf/rules/a.yaml".into(),
                root: "/srv/conf".into()
            }
        );
    }

    #[test]
    fn rejects_unsupported_forms() {
        for doc in [
            remote("https://e.com/base.yaml"),
            Source::Local("/srv/base.yml".into()),
        ] {
            for bad in [
                "/etc/passwd",
                "//evil.com/x",
                "file:///etc/passwd",
                "ftp://e.com/x",
                "",
            ] {
                assert!(
                    doc.resolve_ref(bad).is_err(),
                    "{bad:?} accepted for {doc:?}"
                );
            }
        }
    }

    #[test]
    fn child_and_parent() {
        assert_eq!(
            Source::parse_dir("https://e.com/p", Path::new("/"))
                .unwrap()
                .child("work.yml"),
            remote("https://e.com/p/work.yml")
        );
        assert!(Source::parse("file:///x", Path::new("/")).is_err());
    }

    #[tokio::test]
    async fn local_traversal() {
        let tmp = tempfile::tempdir().unwrap();
        let conf = tmp.path().join("conf");
        std::fs::create_dir_all(conf.join("rules")).unwrap();
        std::fs::write(conf.join("rules/a.yaml"), "payload: []").unwrap();
        std::fs::write(tmp.path().join("secret"), "s").unwrap();
        let doc = Source::Local(conf.join("base.yml"));

        let read = |rel: &'static str| {
            let Target::Local { path, root } = doc.resolve_ref(rel).unwrap() else {
                unreachable!()
            };
            async move { read_local_provider(&path, &root).await }
        };
        assert_eq!(read("rules/a.yaml").await.unwrap(), b"payload: []");
        assert_eq!(read("rules/../rules/a.yaml").await.unwrap(), b"payload: []");
        assert_eq!(
            read("../secret").await.unwrap_err().status,
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            read("missing.yaml").await.unwrap_err().status,
            StatusCode::NOT_FOUND
        );

        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(tmp.path().join("secret"), conf.join("link")).unwrap();
            assert_eq!(
                read("link").await.unwrap_err().status,
                StatusCode::BAD_REQUEST
            );
        }
    }
}
