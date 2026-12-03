use std::collections::BTreeMap;
use std::fmt;
use std::path::Path;
use std::time::Duration;

use axum::http::HeaderValue;
use serde::de::{self, MapAccess, Visitor};
use serde::{Deserialize, Deserializer};
use subtle::ConstantTimeEq;
use url::Url;

use crate::error::AppError;
use crate::source::Source;

pub const CONFIG_FILE: &str = "config.yml";
pub const DEFAULT_PROFILE: &str = "default";
const DEFAULT_LISTEN: &str = "0.0.0.0:8080";
const DEFAULT_CACHE_TTL: u64 = 60;

#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct ConfigError(String);

#[derive(Deserialize)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
struct RawConfig {
    base_config: String,
    listen: Option<String>,
    public_url: Option<String>,
    profile_dir: Option<String>,
    cache_ttl: Option<u64>,
    user_agent: Option<String>,
    #[serde(default)]
    profiles: BTreeMap<String, ProfileEntry>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawProfile {
    token: String,
    merge: Option<bool>,
}

/// A `profiles` entry: either a bare token string or a full `{ token, merge }` map (design §1).
struct ProfileEntry(RawProfile);

impl<'de> Deserialize<'de> for ProfileEntry {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct EntryVisitor;

        impl<'de> Visitor<'de> for EntryVisitor {
            type Value = ProfileEntry;

            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("a token string or a map with `token` and optional `merge`")
            }

            fn visit_str<E: de::Error>(self, s: &str) -> Result<ProfileEntry, E> {
                self.visit_string(s.to_owned())
            }

            fn visit_string<E: de::Error>(self, token: String) -> Result<ProfileEntry, E> {
                Ok(ProfileEntry(RawProfile { token, merge: None }))
            }

            fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<ProfileEntry, A::Error> {
                RawProfile::deserialize(de::value::MapAccessDeserializer::new(map))
                    .map(ProfileEntry)
            }
        }

        d.deserialize_any(EntryVisitor)
    }
}

#[derive(Debug, Clone)]
pub struct Profile {
    pub name: String,
    pub token: String,
    pub merge: bool,
}

#[derive(Debug)]
pub struct Config {
    pub base_config: Source,
    pub listen: String,
    /// Validated http(s) URL without query/fragment.
    pub public_url: Option<Url>,
    pub profile_dir: Source,
    pub cache_ttl: Duration,
    pub user_agent: HeaderValue,
    pub profiles: Vec<Profile>,
}

pub fn valid_profile_name(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn err(msg: impl Into<String>) -> ConfigError {
    ConfigError(msg.into())
}

impl Config {
    pub fn load(path: &Path, cwd: &Path) -> Result<Self, ConfigError> {
        let text = std::fs::read_to_string(path)
            .map_err(|e| err(format!("cannot read {}: {e}", path.display())))?;
        Self::parse(&text, cwd)
    }

    pub fn parse(text: &str, cwd: &Path) -> Result<Self, ConfigError> {
        let raw: RawConfig =
            serde_yaml_ng::from_str(text).map_err(|e| err(format!("invalid config: {e}")))?;

        if raw.base_config.is_empty() {
            return Err(err("base-config must not be empty"));
        }
        let base_config =
            Source::parse(&raw.base_config, cwd).map_err(|e| err(format!("base-config: {e}")))?;
        let profile_dir = match raw.profile_dir {
            Some(dir) => {
                Source::parse_dir(&dir, cwd).map_err(|e| err(format!("profile-dir: {e}")))?
            }
            None => base_config.parent_dir(),
        };
        let public_url = raw
            .public_url
            .as_deref()
            .map(parse_public_url)
            .transpose()?;
        let user_agent = match raw.user_agent {
            Some(ua) => {
                HeaderValue::try_from(ua).map_err(|_| err("user-agent: invalid header value"))?
            }
            None => HeaderValue::from_static(concat!("subgate/", env!("CARGO_PKG_VERSION"))),
        };

        let mut profiles: Vec<Profile> = Vec::with_capacity(raw.profiles.len());
        for (name, ProfileEntry(p)) in raw.profiles {
            if !valid_profile_name(&name) {
                return Err(err(format!(
                    "profile {name:?}: name must match ^[A-Za-z0-9_-]{{1,64}}$"
                )));
            }
            if p.token.trim().is_empty() {
                return Err(err(format!("profile {name:?}: token must not be empty")));
            }
            if let Some(other) = profiles.iter().find(|q| q.token == p.token) {
                return Err(err(format!(
                    "profile {name:?}: token duplicates profile {:?}",
                    other.name
                )));
            }
            let merge = if name == DEFAULT_PROFILE {
                if p.merge.is_some() {
                    return Err(err("profile \"default\": `merge` must not be set"));
                }
                false
            } else {
                p.merge.unwrap_or(true)
            };
            profiles.push(Profile {
                name,
                token: p.token,
                merge,
            });
        }

        Ok(Self {
            base_config,
            listen: raw.listen.unwrap_or_else(|| DEFAULT_LISTEN.to_owned()),
            public_url,
            profile_dir,
            cache_ttl: Duration::from_secs(raw.cache_ttl.unwrap_or(DEFAULT_CACHE_TTL)),
            user_agent,
            profiles,
        })
    }

    /// Steps of design §3.1: missing token → 401; unknown token → 403; malformed `p` → 400;
    /// `p` (default: `default`) not matching the token's profile → 403.
    pub fn authorize(&self, token: Option<&str>, p: Option<&str>) -> Result<&Profile, AppError> {
        let token = token
            .filter(|t| !t.is_empty())
            .ok_or_else(AppError::unauthorized)?;
        let profile = self
            .find_by_token(token)
            .ok_or_else(|| AppError::forbidden("invalid token"))?;
        let name = p.unwrap_or(DEFAULT_PROFILE);
        if !valid_profile_name(name) {
            return Err(AppError::bad_request(
                "invalid profile name",
                "invalid profile name",
            ));
        }
        if profile.name != name {
            return Err(AppError::forbidden("profile mismatch"));
        }
        Ok(profile)
    }

    /// Compares against every token without short-circuiting.
    fn find_by_token(&self, token: &str) -> Option<&Profile> {
        let mut found = None;
        for p in &self.profiles {
            if bool::from(p.token.as_bytes().ct_eq(token.as_bytes())) {
                found = Some(p);
            }
        }
        found
    }
}

fn parse_public_url(s: &str) -> Result<Url, ConfigError> {
    let url = Url::parse(s).map_err(|e| err(format!("public-url: {e}")))?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(err("public-url: scheme must be http or https"));
    }
    if url.query().is_some() || url.fragment().is_some() {
        return Err(err("public-url: must not contain query or fragment"));
    }
    Ok(url)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::StatusCode;

    fn parse(profiles: &str) -> Result<Config, ConfigError> {
        let text = format!("base-config: ./base.yml\nprofiles:\n{profiles}");
        Config::parse(&text, Path::new("/srv"))
    }

    fn status(r: Result<&Profile, AppError>) -> StatusCode {
        r.map(|_| ()).unwrap_err().status
    }

    #[test]
    fn defaults() {
        let c = parse("  default:\n    token: a\n  work:\n    token: b\n  guest:\n    token: c\n    merge: false\n").unwrap();
        assert_eq!(c.listen, "0.0.0.0:8080");
        assert_eq!(c.cache_ttl, Duration::from_secs(60));
        assert_eq!(c.base_config, Source::Local("/srv/./base.yml".into()));
        assert_eq!(c.profile_dir, Source::Local("/srv/.".into()));
        let merge = |n: &str| c.profiles.iter().find(|p| p.name == n).unwrap().merge;
        assert!(!merge("default"));
        assert!(merge("work"));
        assert!(!merge("guest"));
    }

    #[test]
    fn remote_profile_dir_defaults_to_base_url_dir() {
        let c = Config::parse(
            "base-config: https://e.com/clash/base.yaml?k=1\nprofile-dir: https://e.com/p\n",
            Path::new("/"),
        )
        .unwrap();
        assert_eq!(
            c.profile_dir,
            Source::Remote(Url::parse("https://e.com/p/").unwrap())
        );
        let c = Config::parse(
            "base-config: https://e.com/clash/base.yaml?k=1\n",
            Path::new("/"),
        )
        .unwrap();
        assert_eq!(
            c.profile_dir,
            Source::Remote(Url::parse("https://e.com/clash/").unwrap())
        );
    }

    #[test]
    fn rejects_duplicate_token() {
        assert!(parse("  a:\n    token: x\n  b:\n    token: x\n").is_err());
    }

    #[test]
    fn rejects_invalid_name() {
        assert!(parse("  ../x:\n    token: x\n").is_err());
        assert!(parse(&format!("  {}:\n    token: x\n", "a".repeat(65))).is_err());
    }

    #[test]
    fn rejects_empty_token() {
        assert!(parse("  a:\n    token: ''\n").is_err());
    }

    #[test]
    fn rejects_explicit_merge_on_default() {
        assert!(parse("  default:\n    token: x\n    merge: false\n").is_err());
        assert!(parse("  default:\n    token: x\n    merge: true\n").is_err());
    }

    #[test]
    fn accepts_shorthand_token_mixed_with_map() {
        let c =
            parse("  default: a\n  work: b\n  guest:\n    token: c\n    merge: false\n").unwrap();
        let get = |n: &str| c.profiles.iter().find(|p| p.name == n).unwrap();
        assert_eq!(get("default").token, "a");
        assert!(!get("default").merge);
        assert_eq!(get("work").token, "b");
        assert!(get("work").merge);
        assert!(!get("guest").merge);
        assert_eq!(c.authorize(Some("b"), Some("work")).unwrap().name, "work");
    }

    #[test]
    fn rejects_bad_shorthand_entries() {
        assert!(parse("  a: ''\n").is_err());
        assert!(parse("  a:\n").is_err());
        assert!(parse("  a: [x]\n").is_err());
        assert!(parse("  a: x\n  b:\n    token: x\n").is_err());
        assert!(parse("  a:\n    token: x\n    tokn: y\n").is_err());
    }

    #[test]
    fn authorize() {
        let c = parse("  default:\n    token: a\n  work:\n    token: b\n").unwrap();
        assert_eq!(c.authorize(Some("a"), None).unwrap().name, "default");
        assert_eq!(c.authorize(Some("b"), Some("work")).unwrap().name, "work");
        assert_eq!(status(c.authorize(None, None)), StatusCode::UNAUTHORIZED);
        assert_eq!(
            status(c.authorize(Some("zzz"), None)),
            StatusCode::FORBIDDEN
        );
        assert_eq!(status(c.authorize(Some("b"), None)), StatusCode::FORBIDDEN);
        assert_eq!(
            status(c.authorize(Some("a"), Some("work"))),
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            status(c.authorize(Some("b"), Some("../work"))),
            StatusCode::BAD_REQUEST
        );
    }

    #[test]
    fn no_default_rejects_requests_without_p() {
        let c = parse("  work:\n    token: b\n").unwrap();
        assert_eq!(status(c.authorize(Some("b"), None)), StatusCode::FORBIDDEN);
    }
}
