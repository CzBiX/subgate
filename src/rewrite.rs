use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
use serde_yaml_ng::{Mapping, Value};
use url::Url;
use url::form_urlencoded;

use crate::config::{DEFAULT_PROFILE, Profile};
use crate::pipeline::{Kind, provider_name, provider_url};

/// Everything except RFC 3986 unreserved characters.
const SEGMENT: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~');

/// `{public}/provider/{kind}/{name}?token=..[&p=..]`.
pub fn provider_link(public: &Url, kind: Kind, name: &str, profile: &Profile) -> String {
    let mut query = form_urlencoded::Serializer::new(String::new());
    query.append_pair("token", &profile.token);
    if profile.name != DEFAULT_PROFILE {
        query.append_pair("p", &profile.name);
    }
    format!(
        "{}/provider/{}/{}?{}",
        public.as_str().trim_end_matches('/'),
        kind.segment(),
        utf8_percent_encode(name, SEGMENT),
        query.finish()
    )
}

/// Points every provider with a string `url` at this service (design §4.5).
pub fn rewrite(config: &mut Mapping, public: &Url, profile: &Profile) {
    for kind in Kind::ALL {
        let Some(Value::Mapping(providers)) = config.get_mut(kind.key()) else {
            continue;
        };
        for (key, provider) in providers.iter_mut() {
            if provider_url(provider).is_none() {
                continue;
            }
            // The pipeline rejects url providers without a scalar name.
            let name = provider_name(key).expect("validated by pipeline");
            provider["url"] = Value::String(provider_link(public, kind, &name, profile));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn profile(name: &str) -> Profile {
        Profile {
            name: name.into(),
            token: "t k&".into(),
            merge: true,
            root: name.into(),
        }
    }

    #[test]
    fn links() {
        let public = Url::parse("https://sub.example.com/clash/").unwrap();
        assert_eq!(
            provider_link(&public, Kind::Rule, "a b/..", &profile("default")),
            "https://sub.example.com/clash/provider/rule/a%20b%2F..?token=t+k%26"
        );
        let public = Url::parse("http://h:8080").unwrap();
        assert_eq!(
            provider_link(&public, Kind::Proxy, "节点", &profile("work")),
            "http://h:8080/provider/proxy/%E8%8A%82%E7%82%B9?token=t+k%26&p=work"
        );
    }

    #[test]
    fn rewrites_only_string_urls() {
        let mut c: Mapping = serde_yaml_ng::from_str(
            "rule-providers:\n  a: {type: http, url: https://secret/a, interval: 1}\n  f: {type: file, path: ./f.yaml}\nproxy-providers:\n  1: {type: http, url: ./p.yaml, health-check: {url: https://hc}}\n",
        )
        .unwrap();
        rewrite(
            &mut c,
            &Url::parse("http://h").unwrap(),
            &profile("default"),
        );
        assert_eq!(
            c["rule-providers"]["a"]["url"],
            Value::from("http://h/provider/rule/a?token=t+k%26")
        );
        assert_eq!(c["rule-providers"]["a"]["interval"], Value::from(1));
        assert_eq!(c["rule-providers"]["f"].get("url"), None);
        assert_eq!(
            c["proxy-providers"][1]["url"],
            Value::from("http://h/provider/proxy/1?token=t+k%26")
        );
        assert_eq!(
            c["proxy-providers"][1]["health-check"]["url"],
            Value::from("https://hc")
        );
    }
}
