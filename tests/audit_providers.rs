//! Dashboard audit regressions for the Providers page.

use axum::{
    Json, Router,
    routing::{get, post},
};
use serde_json::json;
use std::sync::{
    Arc,
    atomic::{AtomicI64, AtomicUsize, Ordering},
};
use tokomotive::{
    config::Config,
    db,
    oauth::{Flow, OAuthEndpoints, OAuthManager},
    settings::SecretKey,
    state::AppState,
};

struct App {
    _dir: tempfile::TempDir,
    st: AppState,
    url: String,
    c: reqwest::Client,
    owner: String,
}

async fn serve(router: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    url
}

fn session(r: &reqwest::Response) -> String {
    r.headers()
        .get_all("set-cookie")
        .iter()
        .filter_map(|v| v.to_str().ok())
        .find(|v| v.starts_with("tokomotive_session="))
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_owned()
}

async fn app_with(endpoints: OAuthEndpoints) -> App {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg: Config = toml::from_str("").unwrap();
    cfg.server.database = format!("sqlite://{}/db.sqlite", dir.path().display());
    let database = db::connect(&cfg.server.database).await.unwrap();
    db::seed(&database, &cfg).await.unwrap();
    let st = AppState::new_with_oauth_endpoints(&cfg, database, None, endpoints)
        .await
        .unwrap();
    let url = serve(tokomotive::router(st.clone())).await;
    let c = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    let r = c
        .post(format!("{url}/setup"))
        .form(&[("password", "long-password"), ("mode", "full")])
        .send()
        .await
        .unwrap();
    let owner = session(&r);
    App {
        _dir: dir,
        st,
        url,
        c,
        owner,
    }
}

async fn app() -> App {
    app_with(OAuthEndpoints::default()).await
}

impl App {
    async fn page_as(&self, cookie: &str, path: &str) -> String {
        let r = self
            .c
            .get(format!("{}{path}", self.url))
            .header("cookie", cookie)
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 200, "{path}");
        r.text().await.unwrap()
    }
    async fn page(&self, path: &str) -> String {
        self.page_as(&self.owner, path).await
    }
    async fn post_as(&self, cookie: &str, path: &str, form: &[(&str, &str)]) -> reqwest::Response {
        self.c
            .post(format!("{}{path}", self.url))
            .header("cookie", cookie)
            .header("hx-request", "true")
            .form(form)
            .send()
            .await
            .unwrap()
    }
    async fn post(&self, path: &str, form: &[(&str, &str)]) -> reqwest::Response {
        self.post_as(&self.owner, path, form).await
    }
    /// A successful save (htmx answers 200 with HX-Redirect or a redirect).
    async fn save(&self, path: &str, form: &[(&str, &str)]) -> String {
        let r = self.post(path, form).await;
        let status = r.status();
        let location = r
            .headers()
            .get("hx-redirect")
            .or_else(|| r.headers().get("location"))
            .map(|v| v.to_str().unwrap().to_owned());
        let body = r.text().await.unwrap();
        assert!(
            status.is_success() || status.is_redirection(),
            "{path}: {status} {body}"
        );
        location.unwrap_or_default()
    }
    async fn provider(&self, name: &str, fields: &[(&str, &str)]) {
        let mut form = vec![("name", name)];
        form.extend_from_slice(fields);
        self.save("/admin/providers", &form).await;
    }
    async fn openai(&self, name: &str, key: &str) {
        self.provider(
            name,
            &[
                ("kind", "openai"),
                ("base_url", "http://127.0.0.1:9"),
                ("api_key", key),
            ],
        )
        .await;
    }
    async fn account(&self, username: &str, role: &str) -> String {
        self.save(
            "/admin/settings/accounts",
            &[
                ("username", username),
                ("role", role),
                ("password", "account-password"),
            ],
        )
        .await;
        let r = self
            .post_as(
                "",
                "/admin/login",
                &[("username", username), ("password", "account-password")],
            )
            .await;
        session(&r)
    }
}

/// The card of one Provider.
fn card<'a>(html: &'a str, name: &str) -> &'a str {
    let start = html
        .find(&format!("id=\"p-{name}\" aria-labelledby"))
        .unwrap_or_else(|| panic!("no card {name}"));
    let rest = &html[start..];
    &rest[..rest.find("\n</section>").unwrap_or(rest.len())]
}

fn service_key() -> String {
    use rsa::{
        RsaPrivateKey,
        pkcs8::{EncodePrivateKey, LineEnding},
    };
    let key = RsaPrivateKey::new(&mut rsa::rand_core::OsRng, 2048).unwrap();
    let pem = key.to_pkcs8_pem(LineEnding::LF).unwrap().to_string();
    json!({"type":"service_account","client_email":"router@test-project.iam.gserviceaccount.com","private_key_id":"test-key","private_key":pem,"token_uri":"https://oauth2.googleapis.com/token"}).to_string()
}

/// A Vertex Provider with a connected service-account key. The token endpoint
/// accepts the first key only.
async fn vertex() -> (App, String) {
    let calls = Arc::new(AtomicUsize::new(0));
    let google = serve(Router::new().route(
        "/token",
        post(move || {
            let n = calls.fetch_add(1, Ordering::SeqCst);
            async move {
                if n == 0 {
                    (
                        axum::http::StatusCode::OK,
                        Json(json!({"access_token":"first","expires_in":3600})),
                    )
                } else {
                    (
                        axum::http::StatusCode::BAD_REQUEST,
                        Json(json!({"error":"invalid_grant"})),
                    )
                }
            }
        }),
    ))
    .await;
    let a = app_with(OAuthEndpoints {
        google_token: format!("{google}/token"),
        ..Default::default()
    })
    .await;
    a.provider(
        "vertex",
        &[
            ("kind", "gemini"),
            ("auth", "google_vertex"),
            ("base_url", "https://aiplatform.googleapis.com"),
            ("project_id", "test-project"),
            ("region", "global"),
        ],
    )
    .await;
    let key = service_key();
    a.save(
        "/admin/providers/vertex/oauth/service-account",
        &[("service_account", &key)],
    )
    .await;
    (a, key)
}

#[tokio::test]
async fn rejected_replacement_service_account_key_keeps_the_saved_login() {
    let (a, key) = vertex().await;
    let r = a
        .post(
            "/admin/providers/vertex/oauth/service-account",
            &[("service_account", &key)],
        )
        .await;
    assert_eq!(r.status(), 400);
    assert!(
        a.st.oauth
            .status("vertex", Flow::GoogleVertex)
            .await
            .unwrap()
            .connected
    );
    assert_eq!(
        a.st.oauth
            .token("vertex", Flow::GoogleVertex, None)
            .await
            .unwrap(),
        "first"
    );
}

#[tokio::test]
async fn service_account_login_offers_no_reconnect_and_confirms_a_replacement() {
    let (a, _) = vertex().await;
    let html = a.page("/admin/providers").await;
    let card = card(&html, "vertex");
    assert!(!card.contains("aria-label=\"Reconnect vertex\""), "{card}");
    assert!(card.contains("aria-label=\"Refresh now for vertex\""));
    assert!(
        card.contains("data-confirm=\"Replace the login of vertex"),
        "{card}"
    );
}

#[tokio::test]
async fn stale_key_delete_is_rejected() {
    let a = app().await;
    a.openai("pool", "sk-first-key-1111").await;
    a.save(
        "/admin/providers/pool/keys",
        &[("api_key", "sk-second-key-2222")],
    )
    .await;
    let html = a.page("/admin/providers").await;
    let form = &html[html.find("/admin/providers/pool/keys/0/delete").unwrap()..];
    let form = &form[..form.find("</form>").unwrap()];
    let fingerprint = form
        .split("name=\"fingerprint\" value=\"")
        .nth(1)
        .expect("fingerprint field")
        .split('"')
        .next()
        .unwrap()
        .to_owned();
    let stale = [("fingerprint", fingerprint.as_str())];
    a.save("/admin/providers/pool/keys/0/delete", &stale).await;
    let r = a.post("/admin/providers/pool/keys/0/delete", &stale).await;
    assert_eq!(r.status(), 400);
    assert!(r.text().await.unwrap().contains("Reload the page"));
    assert!(a.page("/admin/providers").await.contains("****2222"));
}

#[tokio::test]
async fn an_existing_provider_cannot_switch_to_or_from_bedrock() {
    let a = app().await;
    a.provider(
        "aws",
        &[
            ("kind", "bedrock"),
            ("base_url", "x"),
            ("aws_region", "us-east-1"),
            ("aws_access_key", "AKIDEXAMPLE"),
            ("aws_secret_key", "secret"),
        ],
    )
    .await;
    a.openai("plain", "sk-plain-key-1111").await;
    let html = a.page("/admin/providers").await;
    assert!(!card(&html, "plain").contains("value=\"bedrock\""));
    assert!(!card(&html, "aws").contains("<select id=\"p-aws-kind\""));
    for (name, kind) in [("aws", "openai"), ("plain", "bedrock")] {
        let r = a
            .post(
                &format!("/admin/providers/{name}"),
                &[
                    ("name", name),
                    ("kind", kind),
                    ("base_url", "http://127.0.0.1:9"),
                    ("aws_region", "us-east-1"),
                    ("aws_access_key", "AKIDEXAMPLE"),
                    ("aws_secret_key", "secret"),
                ],
            )
            .await;
        assert_eq!(r.status(), 400, "{name}");
        let body = r.text().await.unwrap();
        assert!(body.contains("data-field=\"kind\""), "{body}");
        assert!(body.contains("Add a new Provider"), "{body}");
    }
    let saved: bool = sqlx::query_scalar(
        "SELECT bedrock_credentials IS NOT NULL FROM providers WHERE name='aws'",
    )
    .fetch_one(&a.st.db)
    .await
    .unwrap();
    assert!(saved);
}

#[tokio::test]
async fn clearing_the_bedrock_session_token_recovers_health() {
    let a = app().await;
    a.provider(
        "aws",
        &[
            ("kind", "bedrock"),
            ("base_url", "x"),
            ("aws_region", "us-east-1"),
            ("aws_access_key", "AKIDEXAMPLE"),
            ("aws_secret_key", "secret"),
            ("aws_session_token", "expired"),
        ],
    )
    .await;
    tokomotive::quota::record(&a.st.db, "aws", "default", 403, &Default::default(), 1)
        .await
        .unwrap();
    a.save(
        "/admin/providers/aws",
        &[
            ("name", "aws"),
            ("kind", "bedrock"),
            ("base_url", "x"),
            ("aws_region", "us-east-1"),
            ("aws_clear_token", "true"),
        ],
    )
    .await;
    let state: String =
        sqlx::query_scalar("SELECT state FROM provider_health WHERE provider='aws'")
            .fetch_one(&a.st.db)
            .await
            .unwrap();
    assert_eq!(state, "ok");
}

#[tokio::test]
async fn re_adding_a_secret_reference_recovers_its_key() {
    let vault = serve(Router::new().route(
        "/v1/kv/data/llm",
        get(|| async { Json(json!({"data":{"data":{"key":"sk-from-vault"}}})) }),
    ))
    .await;
    let a = app().await;
    a.save(
        "/admin/settings/secrets",
        &[
            ("name", "test"),
            ("kind", "vault"),
            ("address", &vault),
            ("allow_private", "on"),
            ("credentials", r#"{"token":"fixture"}"#),
        ],
    )
    .await;
    a.openai("pool", "").await;
    let account = tokomotive::quota::key_id("sk-from-vault");
    tokomotive::quota::record(&a.st.db, "pool", &account, 401, &Default::default(), 1)
        .await
        .unwrap();
    a.save(
        "/admin/providers/pool/keys",
        &[("api_key", "vault:kv/llm#key")],
    )
    .await;
    let state: String = sqlx::query_scalar("SELECT state FROM provider_health WHERE account=?")
        .bind(&account)
        .fetch_one(&a.st.db)
        .await
        .unwrap();
    assert_eq!(state, "ok");
}

#[tokio::test]
async fn an_unresolved_reference_does_not_claim_a_kept_value() {
    let a = app().await;
    a.openai("pool", "vault:kv/missing#key").await;
    let html = a.page("/admin/providers").await;
    assert!(!html.contains("kept in memory"), "{html}");
    assert!(html.contains("No value was read yet."), "{html}");
}

#[tokio::test]
async fn keyless_local_provider_is_usable_and_testable() {
    let server = serve(Router::new().route(
        "/v1/models",
        get(|headers: axum::http::HeaderMap| async move {
            if headers.contains_key("authorization") {
                axum::http::StatusCode::UNAUTHORIZED
            } else {
                axum::http::StatusCode::OK
            }
        }),
    ))
    .await;
    let a = app().await;
    a.provider(
        "local",
        &[
            ("kind", "openai"),
            ("base_url", &server),
            ("preset", "local"),
        ],
    )
    .await;
    let html = a.page("/admin/providers").await;
    let local = card(&html, "local");
    assert!(!local.contains("Requests to this Provider fail"), "{local}");
    assert!(local.contains("sends requests without a key"), "{local}");
    let r = a.post("/admin/providers/local/test", &[]).await;
    let status = r.status();
    let body = r.text().await.unwrap();
    assert_eq!(status, 200, "{body}");
    assert!(body.contains("without a Provider Key"), "{body}");

    a.openai("unset", "env:TOKO_AUDIT_SURELY_UNSET").await;
    let r = a.post("/admin/providers/unset/test", &[]).await;
    assert_eq!(r.status(), 400);
}

#[tokio::test]
async fn saving_without_the_usage_field_keeps_the_saved_value() {
    let a = app().await;
    let base = [("kind", "cohere"), ("base_url", "http://127.0.0.1:9")];
    a.provider("co", &[base[0], base[1], ("include_usage", "false")])
        .await;
    a.save("/admin/providers/co", &[("name", "co"), base[0], base[1]])
        .await;
    let include: bool = sqlx::query_scalar("SELECT include_usage FROM providers WHERE name='co'")
        .fetch_one(&a.st.db)
        .await
        .unwrap();
    assert!(!include);
}

#[tokio::test]
async fn admin_can_change_the_priority_of_a_reference_backed_provider() {
    let a = app().await;
    a.openai("env", "env:PATH").await;
    let admin = a.account("admin2", "admin").await;
    let form = [
        ("name", "env"),
        ("kind", "openai"),
        ("base_url", "http://127.0.0.1:9"),
        ("priority", "3"),
    ];
    let mut same = form.to_vec();
    same.push(("key_header", "bearer"));
    let r = a.post_as(&admin, "/admin/providers/env", &same).await;
    let status = r.status();
    assert!(status.is_success(), "{status} {}", r.text().await.unwrap());
    let mut changed = form.to_vec();
    changed.push(("key_header", "x-api-key"));
    let r = a.post_as(&admin, "/admin/providers/env", &changed).await;
    assert_eq!(r.status(), 403);
}

#[tokio::test]
async fn admin_sees_no_owner_only_operations() {
    let a = app().await;
    a.openai("env", "env:PATH").await;
    let admin = a.account("admin2", "admin").await;
    let html = a.page_as(&admin, "/admin/providers").await;
    assert!(!html.contains("/admin/providers/env/delete"));
    assert!(!html.contains("/admin/providers/env/keys/0/delete"));
    assert!(!html.contains("/admin/providers/env/egress"));
    assert!(!html.contains("env:NAME"));
    assert!(html.contains("Egress proxy:"));
    let owner = a.page("/admin/providers").await;
    assert!(owner.contains("/admin/providers/env/delete"));
    assert!(owner.contains("/admin/providers/env/keys/0/delete"));
    assert!(owner.contains("/admin/providers/env/egress"));
}

#[tokio::test]
async fn viewer_sees_no_creation_workflow() {
    let a = app().await;
    let viewer = a.account("viewer", "viewer").await;
    let empty = a.page_as(&viewer, "/admin/providers").await;
    assert!(!empty.contains("add-provider-panel\" aria-labelledby"));
    assert!(!empty.contains("id=\"np-type\""));
    assert!(!empty.contains("Add the first one here"), "{empty}");
    a.openai("one", "sk-one-1111").await;
    let html = a.page_as(&viewer, "/admin/providers").await;
    assert!(!html.contains("class=\"np-open\""));
    assert!(!html.contains("<h2 id=\"add-provider-h\""));
}

#[tokio::test]
async fn key_pool_heading_counts_the_pool() {
    let a = app().await;
    a.openai("pool", "sk-key-number-0000").await;
    for n in 1..51 {
        a.save(
            "/admin/providers/pool/keys",
            &[("api_key", &format!("sk-key-number-{n:04}"))],
        )
        .await;
    }
    for path in [
        "/admin/providers",
        "/admin/providers?pool_page=2&pool_provider=pool",
    ] {
        assert!(a.page(path).await.contains("51 Provider Keys."), "{path}");
    }
}

#[tokio::test]
async fn a_new_provider_beyond_the_first_page_is_on_the_redirected_page() {
    let a = app().await;
    for n in 0..50 {
        a.openai(&format!("a{n:02}"), "").await;
    }
    let location = a
        .save(
            "/admin/providers",
            &[
                ("name", "zzz"),
                ("kind", "openai"),
                ("base_url", "http://127.0.0.1:9"),
                ("then", "card"),
            ],
        )
        .await;
    let html = a.page(location.split('#').next().unwrap()).await;
    assert!(card(&html, "zzz").contains("data-added"));
}

#[tokio::test]
async fn card_head_links_to_ledger_and_routes_and_copies_the_name() {
    let a = app().await;
    a.openai("one", "sk-one-1111").await;
    let html = a.page("/admin/providers").await;
    let card = card(&html, "one");
    assert!(
        card.contains("href=\"/admin/ledger?provider=one\""),
        "{card}"
    );
    assert!(card.contains("href=\"/admin/routes\""));
    assert!(card.contains("data-copy=\"one\""));
}

#[tokio::test]
async fn a_malformed_callback_keeps_the_attempt_and_the_panel_can_restart() {
    let a = app().await;
    a.provider(
        "claude",
        &[
            ("kind", "anthropic"),
            ("auth", "claude"),
            ("base_url", "https://api.anthropic.com"),
        ],
    )
    .await;
    let panel = a
        .post("/admin/providers/claude/oauth/start", &[])
        .await
        .text()
        .await
        .unwrap();
    assert!(panel.contains("Sign in again"), "{panel}");
    assert!(panel.contains("hx-target=\"closest .signin\""));
    for input in ["garbage", "more-garbage", "code#wrong-state"] {
        let body = a
            .post(
                "/admin/providers/claude/oauth/finish",
                &[("callback", input)],
            )
            .await
            .text()
            .await
            .unwrap();
        if input != "code#wrong-state" {
            assert!(body.contains("paste it again"), "{input}: {body}");
        } else {
            assert!(body.contains("different sign-in attempt"), "{body}");
        }
    }
}

#[tokio::test]
async fn hugging_face_cimd_uses_the_paste_flow() {
    let a = app().await;
    a.provider(
        "hf",
        &[
            ("kind", "openai"),
            ("auth", "hugging_face"),
            ("base_url", "https://router.huggingface.co"),
            (
                "client_id",
                "https://proxy.example.test/.well-known/oauth-cimd",
            ),
        ],
    )
    .await;
    let html = a.page("/admin/providers").await;
    assert!(!card(&html, "hf").contains("Sign in with a device code"));
    let panel = a
        .post("/admin/providers/hf/oauth/start", &[])
        .await
        .text()
        .await
        .unwrap();
    assert!(
        panel.contains("/admin/providers/hf/oauth/finish"),
        "{panel}"
    );
}

/// A mock Codex issuer that approves every device poll, with a usage endpoint
/// that reports an exhausted window.
async fn codex_issuer() -> OAuthEndpoints {
    use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
    use sha2::Digest;
    let id = format!(
        "h.{}.s",
        URL_SAFE_NO_PAD.encode(json!({"email":"owner@example.test","https://api.openai.com/auth":{"chatgpt_account_id":"acct","chatgpt_plan_type":"plus"}}).to_string())
    );
    let challenge = URL_SAFE_NO_PAD.encode(sha2::Sha256::digest(b"verifier"));
    let base = serve(
        Router::new()
            .route("/api/accounts/deviceauth/usercode", post(|| async {
                Json(json!({"device_auth_id":"device","user_code":"ABCD-12345","interval":"1"}))
            }))
            .route("/api/accounts/deviceauth/token", post(move || {
                let challenge = challenge.clone();
                async move {
                    Json(json!({"authorization_code":"ok","code_verifier":"verifier","code_challenge":challenge}))
                }
            }))
            .route("/oauth/token", post(move || {
                let id = id.clone();
                async move {
                    Json(json!({"access_token":"access","refresh_token":"refresh","id_token":id,"expires_in":3600}))
                }
            }))
            .route("/usage", get(|| async {
                Json(json!({"rate_limit":{"primary_window":{"used_percent":100,"limit_window_seconds":18000,"reset_after_seconds":3600}}}))
            })),
    )
    .await;
    OAuthEndpoints {
        issuer: base.clone(),
        codex_usage: format!("{base}/usage"),
        ..Default::default()
    }
}

#[tokio::test]
async fn re_enable_is_not_undone_by_the_next_page_load() {
    let a = app_with(codex_issuer().await).await;
    a.provider(
        "codex",
        &[
            ("kind", "openai"),
            ("auth", "codex"),
            ("base_url", "https://chatgpt.com/backend-api/codex"),
        ],
    )
    .await;
    let start = a.st.oauth.start_device("codex", Flow::Codex).await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
    a.st.oauth
        .poll_device("codex", Flow::Codex, &start.attempt)
        .await
        .unwrap();
    assert!(a.page("/admin/providers").await.contains("Re-enable now"));
    a.save("/admin/providers/codex/accounts/signin/reenable", &[])
        .await;
    let html = a.page("/admin/providers").await;
    assert!(!html.contains("Re-enable now"), "{html}");
}

#[tokio::test]
async fn an_idle_device_attempt_can_still_be_checked() {
    let database = db::connect("sqlite::memory:").await.unwrap();
    sqlx::query("INSERT INTO providers(name,kind,auth,base_url) VALUES('c','\"openai\"','codex','https://chatgpt.com/backend-api/codex')").execute(&database).await.unwrap();
    let clock = Arc::new(AtomicI64::new(1_000_000));
    let now = clock.clone();
    let manager = OAuthManager::new(
        database,
        SecretKey::from_bytes([4; 32]),
        codex_issuer().await,
    )
    .unwrap()
    .with_clock(move || now.load(Ordering::SeqCst));
    let start = manager.start_device("c", Flow::Codex).await.unwrap();
    manager
        .set_manual_device("c", Flow::Codex, &start.attempt)
        .await;
    clock.fetch_add(60_000, Ordering::SeqCst);
    // The background poll stops, but the Operator can still check.
    assert!(
        !manager
            .poll_device("c", Flow::Codex, &start.attempt)
            .await
            .unwrap()
    );
    manager
        .check_manual_device("c", Flow::Codex, &start.attempt)
        .await
        .unwrap();
    assert_eq!(
        manager
            .device_status("c", Flow::Codex, &start.attempt)
            .await
            .unwrap()
            .state,
        "connected"
    );
}

#[tokio::test]
async fn device_panel_has_a_status_button_without_javascript() {
    let a = app_with(codex_issuer().await).await;
    a.provider(
        "codex",
        &[
            ("kind", "openai"),
            ("auth", "codex"),
            ("base_url", "https://chatgpt.com/backend-api/codex"),
        ],
    )
    .await;
    let plain = |path: String| {
        let request =
            a.c.post(format!("{}{path}", a.url))
                .header("cookie", &a.owner);
        async move { request.send().await.unwrap() }
    };
    let panel = plain("/admin/providers/codex/oauth/start".into())
        .await
        .text()
        .await
        .unwrap();
    let noscript = panel
        .split("<noscript>")
        .nth(1)
        .expect("noscript form")
        .split("</noscript>")
        .next()
        .unwrap();
    assert!(noscript.contains("Check status"));
    let action = noscript
        .split("action=\"")
        .nth(1)
        .unwrap()
        .split('"')
        .next()
        .unwrap()
        .to_owned();
    tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
    // One click checks with the issuer and reports the result.
    let r = plain(action).await;
    assert_eq!(r.status(), 303, "{}", r.text().await.unwrap());
}

#[test]
fn secret_picker_drops_stale_choices_and_results() {
    const HARNESS: &str = r##"
const fs = require('fs'), assert = require('assert');
const pending = [];
global.fetch = url => new Promise(resolve => pending.push({url, reply: v => resolve({ok: true, json: async () => v})}));
global.Option = function (label, value) { return {label, value}; };
const tick = () => new Promise(r => setImmediate(r));
function el() {
  const on = {};
  return {
    value: '', disabled: false, textContent: '', options: [], dataset: {},
    addEventListener(t, f) { on[t] = f; },
    fire(t) { return on[t] && on[t](); },
    dispatchEvent(e) { this.fire(e.type); },
    replaceChildren(...o) { this.options = o; this.value = ''; },
    add(o) { this.options.push(o); },
    set selectedIndex(i) { this.value = this.options[i].value; },
  };
}
const parts = {};
for (const k of ['stores', 'items', 'fields', 'search', 'reference', 'status', 'next', 'back', 'test']) { parts[k] = el(); }
const picker = {dataset: {}, open: true, querySelector: s => parts[s.slice('[data-secret-'.length, -1)], addEventListener() {}};
global.document = {querySelectorAll: () => [picker], addEventListener() {}};
global.window = {};
eval(fs.readFileSync(process.argv[1], 'utf8'));
const {stores, items, fields, reference, status, test} = parts;
const rows = {items: [{id: 'vault:kv/a', label: 'a'}, {id: 'vault:kv/b', label: 'b'}], next: null};
(async () => {
  stores.value = 'one'; stores.fire('change');
  pending.shift().reply(rows); await tick();
  items.value = 'vault:kv/a'; items.fire('change');
  pending.shift().reply(['x', 'y']); await tick();
  fields.value = 'field:x'; fields.fire('change');
  assert.strictEqual(reference.value, 'vault:kv/a#x');

  // A test answer for an old selection must not be shown.
  test.fire('click');
  const oldTest = pending.shift();
  fields.value = 'field:y'; fields.fire('change');
  oldTest.reply({masked: '****old'}); await tick();
  assert.strictEqual(status.textContent, 'Selected: vault:kv/a#y');

  // Another secret clears the fields at once.
  items.value = 'vault:kv/b'; items.fire('change');
  assert.strictEqual(fields.options.length, 1, 'old fields stay');
  assert.strictEqual(fields.disabled, true);
  assert.strictEqual(reference.value, '');

  // Another store clears both at once, and drops the outstanding field list.
  const oldFields = pending.shift();
  stores.value = 'two'; stores.fire('change');
  assert.strictEqual(items.options.length, 1, 'old secrets stay');
  assert.strictEqual(items.disabled, true);
  assert.strictEqual(fields.disabled, true);
  oldFields.reply(['z']); await tick();
  assert.strictEqual(fields.options.length, 1, 'stale fields arrived');
  pending.shift().reply(rows); await tick();
  assert.strictEqual(items.disabled, false);
})().catch(e => { console.error(e.message); process.exit(1); });
"##;
    let out = std::process::Command::new("node")
        .args(["-e", HARNESS])
        .arg(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/assets/secret-picker.js"
        ))
        .output()
        .expect("node");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[tokio::test]
async fn card_saves_return_to_the_card_and_name_the_provider() {
    let a = app().await;
    a.openai("pool", "sk-first-key-1111").await;
    for (path, form) in [
        (
            "/admin/providers/pool",
            vec![
                ("name", "pool"),
                ("kind", "openai"),
                ("base_url", "http://127.0.0.1:9"),
            ],
        ),
        (
            "/admin/providers/pool/keys",
            vec![("api_key", "sk-second-key-2222")],
        ),
        ("/admin/providers/pool/keys/1/delete", vec![]),
        (
            "/admin/providers/pool/key-strategy",
            vec![("strategy", "quota")],
        ),
        ("/admin/providers/pool/egress", vec![("mode", "none")]),
    ] {
        let r = a.post(path, &form).await;
        let cookie = r
            .headers()
            .get("set-cookie")
            .unwrap_or_else(|| panic!("{path}"))
            .to_str()
            .unwrap();
        let flash = cookie.split(['=', ';']).nth(1).unwrap();
        use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
        let message = String::from_utf8(URL_SAFE_NO_PAD.decode(flash).unwrap()).unwrap();
        assert!(message.contains("pool"), "{path}: {message}");
        assert_eq!(
            r.headers()["hx-redirect"],
            "/admin/providers#p-pool",
            "{path}"
        );
    }
}

#[tokio::test]
async fn provider_errors_name_their_field() {
    let a = app().await;
    a.openai("pool", "sk-first-key-1111").await;
    let base = ("base_url", "http://127.0.0.1:9");
    let kind = ("kind", "openai");
    let vertex = ("auth", "google_vertex");
    for (path, form, field) in [
        (
            "/admin/providers",
            vec![("name", "bad name"), kind, base],
            "name",
        ),
        (
            "/admin/providers",
            vec![("name", "pool"), kind, base],
            "name",
        ),
        (
            "/admin/providers",
            vec![("name", "x"), kind, ("base_url", "nonsense")],
            "base_url",
        ),
        (
            "/admin/providers",
            vec![("name", "v"), vertex, base, ("project_id", "Bad")],
            "project_id",
        ),
        (
            "/admin/providers/pool",
            vec![("name", "pool"), kind, base, ("priority", "high")],
            "priority",
        ),
        (
            "/admin/providers/pool/keys",
            vec![("api_key", "")],
            "api_key",
        ),
        (
            "/admin/providers/pool/egress",
            vec![("mode", "custom"), ("proxy_url", "nonsense")],
            "proxy_url",
        ),
    ] {
        let r = a.post(path, &form).await;
        let body = r.text().await.unwrap();
        assert!(
            body.contains(&format!("data-field=\"{field}\"")),
            "{path} {field}: {body}"
        );
    }
    a.provider(
        "hf",
        &[
            ("kind", "openai"),
            ("auth", "hugging_face"),
            ("base_url", "https://router.huggingface.co"),
        ],
    )
    .await;
    let r = a
        .post("/admin/providers/hf/oauth/configure", &[("client_id", "")])
        .await;
    let body = r.text().await.unwrap();
    assert!(body.contains("data-field=\"client_id\""), "{body}");
}

#[tokio::test]
async fn viewer_reads_the_provider_configuration() {
    let a = app().await;
    a.openai("one", "sk-one-1111").await;
    let viewer = a.account("viewer", "viewer").await;
    let html = a.page_as(&viewer, "/admin/providers").await;
    let card = card(&html, "one");
    assert!(card.contains("<dl class=\"kv\""), "{card}");
    assert!(card.contains("http://127.0.0.1:9"), "{card}");
    assert!(card.contains("<dt>API format</dt>"));
    assert!(card.contains("<dt>Priority</dt>"));
    assert!(card.contains("<dt>Request timeout (ms)</dt>"));
    assert!(!card.contains("<summary>Egress proxy"), "{card}");
}

#[tokio::test]
async fn delete_error_names_the_routes_and_models() {
    let a = app().await;
    a.openai("pool", "sk-first-key-1111").await;
    for n in 0..7 {
        sqlx::query("INSERT INTO models(name,provider,created_at) VALUES(?,'pool',0)")
            .bind(format!("model-{n}"))
            .execute(&a.st.db)
            .await
            .unwrap();
    }
    a.st.reload_catalog().await.unwrap();
    let r = a.post("/admin/providers/pool/delete", &[]).await;
    let body = r.text().await.unwrap();
    assert!(body.contains("model-0"), "{body}");
    assert!(body.contains("and 2 more"), "{body}");
}

#[tokio::test]
async fn card_controls_and_sign_in_panel_follow_the_review() {
    let a = app().await;
    a.openai("one", "sk-one-key-1111").await;
    a.provider(
        "claude",
        &[
            ("kind", "anthropic"),
            ("auth", "claude"),
            ("base_url", "https://api.anthropic.com"),
        ],
    )
    .await;
    let html = a.page("/admin/providers").await;
    let one = card(&html, "one");
    assert!(one.contains("aria-label=\"Add key to one\""), "{one}");
    assert!(one.contains("aria-label=\"Delete key "), "{one}");
    assert!(one.contains("aria-label=\"Test connection of one\""));
    // The secret picker sits on its own line after the Add key button.
    let add = one.find("aria-label=\"Add key to one\"").unwrap();
    assert!(one.find("data-secret-picker").unwrap() > add);
    let panel = a
        .post("/admin/providers/claude/oauth/start", &[])
        .await
        .text()
        .await
        .unwrap();
    assert!(panel.contains(">Cancel</button>"), "{panel}");
    let error = a
        .post(
            "/admin/providers/claude/oauth/finish",
            &[("callback", "code#wrong")],
        )
        .await
        .text()
        .await
        .unwrap();
    assert!(error.contains("Start sign-in again"), "{error}");
    let added = a.page("/admin/providers?added=one").await;
    assert!(added.contains("href=\"/admin/routes#add-route-h\""));
    a.provider(
        "vertex",
        &[
            ("kind", "gemini"),
            ("auth", "google_vertex"),
            ("base_url", "https://aiplatform.googleapis.com"),
            ("project_id", "test-project"),
            ("region", "global"),
        ],
    )
    .await;
    let html = a.page("/admin/providers?add=google-vertex").await;
    assert!(!html.contains("pattern=\"[a-z][a-z0-9-]"), "unescaped -");
}

#[tokio::test]
async fn key_capture_returns_to_its_row() {
    let a = app().await;
    let location = a.save("/admin/keys/7/capture", &[("enabled", "on")]).await;
    assert_eq!(location, "/admin/keys#k7");
}
