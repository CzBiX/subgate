use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;

use axum::Router;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::IntoResponse;
use axum::routing::get;
use subgate::config::Config;
use subgate::server::{AppState, router};
use subgate::source::Loader;

async fn spawn(app: Router) -> SocketAddr {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    addr
}

async fn upstream_provider(headers: HeaderMap) -> impl IntoResponse {
    let ua = headers
        .get(header::USER_AGENT)
        .map(|v| v.to_str().unwrap().to_owned())
        .unwrap_or_default();
    (
        [
            ("content-type", "application/yaml"),
            ("subscription-userinfo", "upload=1; download=2"),
            ("x-internal", "leak"),
        ],
        format!("payload:\n  - ua={ua}\n"),
    )
}

async fn upstream_base(headers: HeaderMap) -> impl IntoResponse {
    assert_eq!(headers[header::USER_AGENT], "clash.meta");
    (
        [
            ("subscription-userinfo", "total=10"),
            ("profile-update-interval", "24"),
            ("x-internal", "leak"),
        ],
        "rule-providers:\n  r: {type: http, behavior: domain, url: rules/r.yaml}\n",
    )
}

async fn mock_upstream() -> SocketAddr {
    spawn(
        Router::new()
            .route("/secret/up.yaml", get(upstream_provider))
            .route(
                "/secret/down.yaml",
                get(|| async { StatusCode::INTERNAL_SERVER_ERROR }),
            )
            .route("/remote/base.yml", get(upstream_base)),
    )
    .await
}

async fn start(dir: &Path, config: &str) -> String {
    let config = Config::parse(config, dir).unwrap();
    let loader = Loader::new(config.user_agent.clone(), config.cache_ttl).unwrap();
    let addr = spawn(router(Arc::new(AppState { config, loader }))).await;
    format!("http://{addr}")
}

fn write(dir: &Path, rel: &str, content: &str) {
    let path = dir.join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, content).unwrap();
}

async fn get_text(url: &str) -> (StatusCode, HeaderMap, String) {
    let resp = reqwest::Client::new()
        .get(url)
        .header("user-agent", "mihomo/1.19")
        .send()
        .await
        .unwrap();
    let status = resp.status();
    let headers = resp.headers().clone();
    (status, headers, resp.text().await.unwrap())
}

#[tokio::test]
async fn local_base_with_profile() {
    let up = mock_upstream().await;
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    write(
        dir,
        "conf/base.yml",
        &format!(
            "mode: rule\nrules: ['MATCH,PROXY']\nrule-providers:\n  local: {{type: http, behavior: domain, url: ./rules/local.yaml}}\n  remote: {{type: http, behavior: domain, url: 'http://{up}/secret/up.yaml?key=SECRET'}}\n  down: {{type: http, behavior: domain, url: 'http://{up}/secret/down.yaml'}}\n  inline: {{type: inline, behavior: domain, payload: [a.com]}}\nproxy-providers:\n  sub: {{type: http, url: 'http://{up}/secret/up.yaml', health-check: {{enable: true, url: 'https://hc.example/gen'}}}}\n"
        ),
    );
    write(dir, "conf/rules/local.yaml", "payload: [local.com]\n");
    write(
        dir,
        "profiles/work.yml",
        "prepend-rules: ['DOMAIN-SUFFIX,corp.example.com,DIRECT']\nrule-providers:\n  local: {interval: 60}\n  corp: {type: http, behavior: domain, url: ./corp.yaml}\n  evil: {type: http, behavior: domain, url: ../conf/base.yml}\n",
    );
    write(dir, "profiles/corp.yaml", "payload: [corp.example.com]\n");
    let base = start(
        dir,
        "base-config: conf/base.yml\nprofile-dir: ./profiles\npublic-url: https://sub.example.com/clash\nprofiles:\n  default: {token: dtok}\n  work: {token: wtok, merge: true}\n  guest: {token: gtok}\n",
    )
    .await;

    // /sub (profile work): merged, all provider urls rewritten, no original URL or path leaks.
    let (status, headers, body) = get_text(&format!("{base}/sub?token=wtok&p=work")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers[header::CONTENT_TYPE], "text/yaml; charset=utf-8");
    for leak in ["SECRET", "/secret/", "local.yaml", "corp.yaml", "../conf"] {
        assert!(!body.contains(leak), "{leak} leaked:\n{body}");
    }
    let cfg: serde_yaml_ng::Value = serde_yaml_ng::from_str(&body).unwrap();
    let rp = &cfg["rule-providers"];
    assert_eq!(
        rp["local"]["url"],
        "https://sub.example.com/clash/provider/rule/local?token=wtok&p=work"
    );
    assert_eq!(rp["local"]["interval"], 60);
    assert_eq!(
        rp["corp"]["url"],
        "https://sub.example.com/clash/provider/rule/corp?token=wtok&p=work"
    );
    assert_eq!(rp["inline"].get("url"), None);
    assert_eq!(
        cfg["proxy-providers"]["sub"]["url"],
        "https://sub.example.com/clash/provider/proxy/sub?token=wtok&p=work"
    );
    assert_eq!(
        cfg["proxy-providers"]["sub"]["health-check"]["url"],
        "https://hc.example/gen"
    );
    assert_eq!(cfg["rules"][0], "DOMAIN-SUFFIX,corp.example.com,DIRECT");

    // /provider: local file from base dir, local file relative to profile, traversal rejected.
    let p = |rest: &str| format!("{base}/provider/{rest}");
    assert_eq!(
        get_text(&p("rule/local?token=wtok&p=work")).await.2,
        "payload: [local.com]\n"
    );
    assert_eq!(
        get_text(&p("rule/corp?token=wtok&p=work")).await.2,
        "payload: [corp.example.com]\n"
    );
    assert_eq!(
        get_text(&p("rule/evil?token=wtok&p=work")).await.0,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        get_text(&p("rule/corp?token=dtok")).await.0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        get_text(&p("rule/nope?token=dtok")).await.0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        get_text(&p("bogus/local?token=dtok")).await.0,
        StatusCode::NOT_FOUND
    );

    // Remote provider: client UA forwarded, selected headers passed through, body streamed.
    let (status, headers, body) = get_text(&p("rule/remote?token=dtok")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, "payload:\n  - ua=mihomo/1.19\n");
    assert_eq!(headers[header::CONTENT_TYPE], "application/yaml");
    assert_eq!(headers["subscription-userinfo"], "upload=1; download=2");
    assert!(headers.get("x-internal").is_none());
    assert_eq!(
        get_text(&p("proxy/sub?token=gtok&p=guest")).await.0,
        StatusCode::OK
    );
    let (status, _, body) = get_text(&p("rule/down?token=dtok")).await;
    assert_eq!(status, StatusCode::BAD_GATEWAY);
    assert!(!body.contains("secret"));

    // merge: false behaves like default apart from token/p.
    let (_, _, body) = get_text(&format!("{base}/sub?token=gtok&p=guest")).await;
    assert!(body.contains("provider/rule/local?token=gtok&p=guest"));
    assert!(!body.contains("corp"));
    let (_, _, body) = get_text(&format!("{base}/sub?token=dtok")).await;
    let cfg: serde_yaml_ng::Value = serde_yaml_ng::from_str(&body).unwrap();
    assert_eq!(
        cfg["rule-providers"]["local"]["url"],
        "https://sub.example.com/clash/provider/rule/local?token=dtok"
    );

    // Auth.
    assert_eq!(
        get_text(&format!("{base}/sub")).await.0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        get_text(&format!("{base}/sub?token=nope")).await.0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        get_text(&format!("{base}/sub?token=wtok")).await.0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        get_text(&format!("{base}/sub?token=wtok&p=../x")).await.0,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        get_text(&p("rule/local?token=gtok")).await.0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(get_text(&format!("{base}/healthz")).await.0, StatusCode::OK);
}

#[tokio::test]
async fn remote_base_headers_and_derived_public_url() {
    let up = mock_upstream().await;
    let tmp = tempfile::tempdir().unwrap();
    let base = start(
        tmp.path(),
        &format!("base-config: http://{up}/remote/base.yml\nuser-agent: clash.meta\nprofiles:\n  default: {{token: d}}\n  work: {{token: w, merge: true}}\n"),
    )
    .await;

    let resp = reqwest::Client::new()
        .get(format!("{base}/sub?token=d"))
        .header("x-forwarded-proto", "https")
        .header("x-forwarded-host", "sub.example.org, proxy.internal")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(resp.headers()["subscription-userinfo"], "total=10");
    assert_eq!(resp.headers()["profile-update-interval"], "24");
    assert!(resp.headers().get("x-internal").is_none());
    let cfg: serde_yaml_ng::Value = serde_yaml_ng::from_str(&resp.text().await.unwrap()).unwrap();
    assert_eq!(
        cfg["rule-providers"]["r"]["url"],
        "https://sub.example.org/provider/rule/r?token=d"
    );

    let (_, _, body) = get_text(&format!("{base}/sub?token=d")).await;
    assert!(
        body.contains(&format!("{base}/provider/rule/r?token=d")),
        "{body}"
    );

    // Profile file missing upstream → 404.
    assert_eq!(
        get_text(&format!("{base}/sub?token=w&p=work")).await.0,
        StatusCode::NOT_FOUND
    );
}
