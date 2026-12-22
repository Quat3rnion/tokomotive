//! Regressions for the code review of the Providers, Routes, Settings,
//! Guardrails and Audit changes.

use axum::{
    Json, Router,
    routing::{get, post},
};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use serde_json::{Value, json};
use sha2::Digest;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::time::Duration;
use tokomotive::{
    config::Config,
    db,
    guardrails::{Action, Direction, Engine, Kind, Rule, RuleSet},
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
    let owner = r
        .headers()
        .get_all("set-cookie")
        .iter()
        .filter_map(|v| v.to_str().ok())
        .find(|v| v.starts_with("tokomotive_session="))
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_owned();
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
    async fn page(&self, path: &str) -> String {
        let r = self
            .c
            .get(format!("{}{path}", self.url))
            .header("cookie", &self.owner)
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 200, "{path}");
        r.text().await.unwrap()
    }
    async fn send(&self, path: &str, form: &[(&str, &str)], htmx: bool) -> reqwest::Response {
        let mut request = self
            .c
            .post(format!("{}{path}", self.url))
            .header("cookie", &self.owner)
            .form(form);
        if htmx {
            request = request.header("hx-request", "true");
        }
        request.send().await.unwrap()
    }
    /// A successful htmx save. Returns the flash message.
    async fn save(&self, path: &str, form: &[(&str, &str)]) -> String {
        let r = self.send(path, form, true).await;
        let status = r.status();
        let flash = flash(&r);
        let body = r.text().await.unwrap();
        assert!(
            status.is_success() || status.is_redirection(),
            "{path}: {status} {body}"
        );
        assert!(!body.contains("data-field"), "{path}: {body}");
        flash
    }
    async fn provider(&self, name: &str, fields: &[(&str, &str)]) {
        let mut form = vec![("name", name)];
        form.extend_from_slice(fields);
        self.save("/admin/providers", &form).await;
    }
    async fn codex(&self, name: &str) {
        self.provider(
            name,
            &[
                ("kind", "openai"),
                ("auth", "codex"),
                ("base_url", "https://chatgpt.com/backend-api/codex"),
            ],
        )
        .await;
    }
    async fn exec(&self, sql: &'static str) {
        sqlx::query(sql).execute(&self.st.db).await.unwrap();
    }
}

fn flash(r: &reqwest::Response) -> String {
    r.headers()
        .get_all("set-cookie")
        .iter()
        .filter_map(|v| v.to_str().ok())
        .find_map(|v| v.strip_prefix("tokomotive_flash="))
        .and_then(|v| URL_SAFE_NO_PAD.decode(v.split(';').next()?).ok())
        .map(|v| String::from_utf8_lossy(&v).into_owned())
        .unwrap_or_default()
}

/// A mock Codex issuer. Device polls succeed while `approved` is set, and the
/// usage endpoint reports an exhausted window.
async fn codex_issuer(approved: Arc<AtomicBool>, ttl: i64) -> OAuthEndpoints {
    let id = format!(
        "h.{}.s",
        URL_SAFE_NO_PAD.encode(json!({"email":"owner@example.test","https://api.openai.com/auth":{"chatgpt_account_id":"acct","chatgpt_plan_type":"plus"}}).to_string())
    );
    let challenge = URL_SAFE_NO_PAD.encode(sha2::Sha256::digest(b"verifier"));
    let base = serve(
        Router::new()
            .route("/api/accounts/deviceauth/usercode", post(move || async move {
                Json(json!({"device_auth_id":"device","user_code":"ABCD-12345","interval":"1","expires_in":ttl}))
            }))
            .route("/api/accounts/deviceauth/token", post(move || {
                let challenge = challenge.clone();
                let approved = approved.load(Ordering::SeqCst);
                async move {
                    if approved {
                        (axum::http::StatusCode::OK, Json(json!({"authorization_code":"ok","code_verifier":"verifier","code_challenge":challenge})))
                    } else {
                        (axum::http::StatusCode::FORBIDDEN, Json(json!({})))
                    }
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

/// Start a manual device sign-in, run `replace`, then approve the old code.
/// The Provider that now has the name `codex` must stay disconnected.
async fn stale_device_attempt(replace: impl AsyncFnOnce(&App)) {
    let approved = Arc::new(AtomicBool::new(false));
    let a = app_with(codex_issuer(approved.clone(), 900).await).await;
    a.codex("codex").await;
    let panel = a
        .send("/admin/providers/codex/oauth/start", &[], false)
        .await
        .text()
        .await
        .unwrap();
    let action = panel
        .split("<noscript>")
        .nth(1)
        .and_then(|s| s.split("action=\"").nth(1))
        .and_then(|s| s.split('"').next())
        .expect("status form")
        .to_owned();
    replace(&a).await;
    approved.store(true, Ordering::SeqCst);
    tokio::time::sleep(Duration::from_millis(2200)).await;
    a.send(&action, &[], false).await;
    let status = a.st.oauth.status("codex", Flow::Codex).await.unwrap();
    assert!(!status.connected, "the old code connected the new Provider");
}

#[tokio::test]
async fn a_deleted_provider_drops_its_device_attempt() {
    stale_device_attempt(async |a: &App| {
        a.save("/admin/providers/codex/delete", &[]).await;
        a.codex("codex").await;
    })
    .await;
}

#[tokio::test]
async fn a_renamed_provider_drops_its_device_attempt() {
    stale_device_attempt(async |a: &App| {
        a.save(
            "/admin/providers/codex",
            &[
                ("name", "moved"),
                ("kind", "openai"),
                ("auth", "codex"),
                ("base_url", "https://chatgpt.com/backend-api/codex"),
            ],
        )
        .await;
        a.codex("codex").await;
    })
    .await;
}

#[tokio::test]
async fn a_deleted_provider_drops_its_paste_attempt() {
    let token = serve(Router::new().route(
        "/token",
        post(|| async {
            Json(json!({"access_token":"a","refresh_token":"r","expires_in":3600,"scope":"user:inference"}))
        }),
    ))
    .await;
    let a = app_with(OAuthEndpoints {
        claude_token: format!("{token}/token"),
        claude_resource: token.clone(),
        ..Default::default()
    })
    .await;
    let claude = [
        ("kind", "anthropic"),
        ("auth", "claude"),
        ("base_url", "https://api.anthropic.com"),
    ];
    a.provider("claude", &claude).await;
    let started = a.st.oauth.start("claude", Flow::Claude).await.unwrap();
    let state = reqwest::Url::parse(&started.authorize_url)
        .unwrap()
        .query_pairs()
        .find(|(k, _)| k == "state")
        .unwrap()
        .1
        .into_owned();
    a.save("/admin/providers/claude/delete", &[]).await;
    a.provider("claude", &claude).await;
    let code = format!("code#{state}");
    a.send(
        "/admin/providers/claude/oauth/finish",
        &[("callback", &code)],
        true,
    )
    .await;
    let status = a.st.oauth.status("claude", Flow::Claude).await.unwrap();
    assert!(!status.connected, "the old code connected the new Provider");
}

#[tokio::test]
async fn a_manual_device_attempt_ends_without_a_status_check() {
    let database = db::connect("sqlite::memory:").await.unwrap();
    sqlx::query("INSERT INTO providers(name,kind,auth,base_url) VALUES('c','\"openai\"','codex','https://chatgpt.com/backend-api/codex')").execute(&database).await.unwrap();
    let manager = OAuthManager::new(
        database,
        SecretKey::from_bytes([4; 32]),
        codex_issuer(Arc::new(AtomicBool::new(false)), 1).await,
    )
    .unwrap();
    let start = manager.start_device("c", Flow::Codex).await.unwrap();
    manager
        .set_manual_device("c", Flow::Codex, &start.attempt)
        .await;
    tokio::time::sleep(Duration::from_millis(1400)).await;
    let left = manager
        .device_status("c", Flow::Codex, &start.attempt)
        .await;
    assert!(left.is_err(), "the expired attempt is still held");
}

/// The Route form's strategy and `rev` must describe the same stored row.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_route_form_revision_matches_its_fields() {
    let a = app().await;
    a.provider(
        "p",
        &[
            ("kind", "openai"),
            ("base_url", "http://127.0.0.1:9"),
            ("api_key", "sk-test-1111"),
        ],
    )
    .await;
    a.save(
        "/admin/routes",
        &[
            ("name", "r"),
            ("strategy", "priority"),
            ("deployment_provider", "p"),
            ("deployment_model", "m"),
            ("deployment_weight", "1"),
        ],
    )
    .await;
    fn shown(html: &str) -> (String, String) {
        let form = &html[html.find("aria-label=\"Edit Route r\"").expect("form")..];
        let form = &form[..form.find("</form>").unwrap()];
        let rev = form
            .split("name=\"rev\" value=\"")
            .nth(1)
            .and_then(|s| s.split('"').next())
            .unwrap();
        let strategy = form
            .split("\" selected>")
            .next()
            .and_then(|s| s.rsplit("value=\"").next())
            .unwrap();
        (rev.to_owned(), strategy.to_owned())
    }
    const PRIORITY: &str = "UPDATE routes SET config_json=json_set(config_json,'$.strategy','priority') WHERE name='r'";
    const ROUND_ROBIN: &str = "UPDATE routes SET config_json=json_set(config_json,'$.strategy','round_robin') WHERE name='r'";
    let first = shown(&a.page("/admin/routes").await);
    a.exec(ROUND_ROBIN).await;
    let second = shown(&a.page("/admin/routes").await);
    assert_ne!(first.0, second.0);
    assert_eq!(
        (first.1.as_str(), second.1.as_str()),
        ("priority", "round_robin")
    );
    let stop = Arc::new(AtomicBool::new(false));
    let writer = tokio::spawn({
        let db = a.st.db.clone();
        let stop = stop.clone();
        let updates = [PRIORITY, ROUND_ROBIN];
        async move {
            for sql in updates.iter().cycle() {
                if stop.load(Ordering::SeqCst) {
                    break;
                }
                sqlx::query(sql).execute(&db).await.unwrap();
                tokio::time::sleep(Duration::from_micros(300)).await;
            }
        }
    });
    let mut mixed = None;
    for _ in 0..300 {
        let page = shown(&a.page("/admin/routes").await);
        if page != first && page != second {
            mixed = Some(page);
            break;
        }
    }
    stop.store(true, Ordering::SeqCst);
    writer.await.unwrap();
    assert_eq!(mixed, None, "{first:?} {second:?}");
}

#[tokio::test]
async fn a_replaced_vertex_key_is_reported_when_the_health_update_fails() {
    let google = serve(Router::new().route(
        "/token",
        post(|| async { Json(json!({"access_token":"token","expires_in":3600})) }),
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
    let key = {
        use rsa::{
            RsaPrivateKey,
            pkcs8::{EncodePrivateKey, LineEnding},
        };
        let key = RsaPrivateKey::new(&mut rsa::rand_core::OsRng, 2048).unwrap();
        let pem = key.to_pkcs8_pem(LineEnding::LF).unwrap().to_string();
        json!({"type":"service_account","client_email":"router@test-project.iam.gserviceaccount.com","private_key_id":"test-key","private_key":pem,"token_uri":"https://oauth2.googleapis.com/token"}).to_string()
    };
    let path = "/admin/providers/vertex/oauth/service-account";
    a.save(path, &[("service_account", &key)]).await;
    a.exec("CREATE TRIGGER fail_health BEFORE INSERT ON provider_health BEGIN SELECT RAISE(ABORT,'busy'); END")
        .await;
    let message = a.save(path, &[("service_account", &key)]).await;
    assert!(message.contains("vertex saved"), "{message}");
    assert!(message.contains("Re-enable now"), "{message}");
}

#[tokio::test]
async fn a_quota_observation_that_was_not_saved_is_read_again() {
    let approved = Arc::new(AtomicBool::new(true));
    let a = app_with(codex_issuer(approved, 900).await).await;
    a.codex("codex").await;
    let start = a.st.oauth.start_device("codex", Flow::Codex).await.unwrap();
    tokio::time::sleep(Duration::from_millis(1100)).await;
    a.st.oauth
        .poll_device("codex", Flow::Codex, &start.attempt)
        .await
        .unwrap();
    a.exec("CREATE TRIGGER fail_quota BEFORE INSERT ON provider_quota BEGIN SELECT RAISE(ABORT,'busy'); END")
        .await;
    let failed =
        a.c.get(format!("{}/admin/providers", a.url))
            .header("cookie", &a.owner)
            .send()
            .await
            .unwrap();
    assert_eq!(failed.status(), 500);
    a.exec("DROP TRIGGER fail_quota").await;
    a.page("/admin/providers").await;
    let saved: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM provider_quota WHERE provider='codex'")
            .fetch_one(&a.st.db)
            .await
            .unwrap();
    assert_eq!(saved, 1);
}

/// Guards the behaviour of the duplicate check on a Route above one page.
#[tokio::test]
async fn a_paged_route_refuses_only_the_duplicates_that_a_save_adds() {
    let a = app().await;
    a.provider(
        "p",
        &[
            ("kind", "openai"),
            ("base_url", "http://127.0.0.1:9"),
            ("api_key", "sk-test-1111"),
        ],
    )
    .await;
    let mut deployments: Vec<Value> = (0..60)
        .map(|i| json!({"provider":"p","model":format!("m{i}"),"weight":1}))
        .collect();
    deployments.push(deployments[0].clone());
    let config = json!({"name":"big","strategy":"priority","deployments":deployments});
    sqlx::query("INSERT INTO routes(name,config_json) VALUES('big',?)")
        .bind(config.to_string())
        .execute(&a.st.db)
        .await
        .unwrap();
    a.st.reload_settings().await.unwrap();
    let edit = |model: &'static str| {
        vec![
            ("name", "big"),
            ("strategy", "priority"),
            ("deployment_offset", "1"),
            ("deployment_count", "1"),
            ("deployment_provider", "p"),
            ("deployment_model", model),
            ("deployment_weight", "1"),
        ]
    };
    a.save("/admin/routes/big", &edit("new")).await;
    let body = a
        .send("/admin/routes/big", &edit("m5"), true)
        .await
        .text()
        .await
        .unwrap();
    assert!(body.contains("p / m5 is in the list twice."), "{body}");
}

#[tokio::test]
async fn a_consumed_attempt_does_not_ask_for_another_paste() {
    let issuer = serve(Router::new().route(
        "/api/accounts/oauth/token",
        post(|| async {
            Json(json!({"access_token":"a","refresh_token":"r","expires_in":3600,"scope":"chatgpt.tokens.use.direct"}))
        }),
    ))
    .await;
    let a = app_with(OAuthEndpoints {
        issuer,
        ..Default::default()
    })
    .await;
    a.provider(
        "gpt",
        &[
            ("kind", "openai"),
            ("auth", "chatgpt"),
            ("base_url", "https://api.openai.com"),
        ],
    )
    .await;
    let started = a.st.oauth.start("gpt", Flow::Chatgpt).await.unwrap();
    let state = reqwest::Url::parse(&started.authorize_url)
        .unwrap()
        .query_pairs()
        .find(|(k, _)| k == "state")
        .unwrap()
        .1
        .into_owned();
    let path = "/admin/providers/gpt/oauth/finish";
    // A paste that is not a sign-in result keeps the attempt.
    let body = a
        .send(path, &[("callback", "nonsense")], true)
        .await
        .text()
        .await
        .unwrap();
    assert!(body.contains("paste it again"), "{body}");
    let callback =
        format!("http://localhost:1455/auth/callback?state={state}&code=c&client_id=issued");
    let body = a
        .send(path, &[("callback", &callback)], true)
        .await
        .text()
        .await
        .unwrap();
    assert!(!body.contains("paste it again"), "{body}");
    assert!(body.contains("Start sign-in again"), "{body}");
}

#[tokio::test]
async fn a_store_named_new_has_its_own_element_ids() {
    let a = app().await;
    a.save(
        "/admin/settings/secrets",
        &[
            ("typed", "true"),
            ("new", "true"),
            ("name", "new"),
            ("kind", "vault"),
            ("address", "http://127.0.0.1:9"),
            ("allow_private", "on"),
            ("vault_auth", "token"),
            ("vault_token", "fixture-token"),
        ],
    )
    .await;
    let page = a.page("/admin/settings/secrets").await;
    let mut seen = std::collections::HashSet::new();
    let twice: Vec<&str> = page
        .split(" id=\"")
        .skip(1)
        .filter_map(|s| s.split('"').next())
        .filter(|id| !seen.insert(*id))
        .collect();
    assert!(twice.is_empty(), "{twice:?}");
}

#[tokio::test]
async fn a_rule_limit_refusal_of_a_plain_form_returns_the_page() {
    let a = app().await;
    let rules = |prefix: &str, n: usize| {
        Value::Array(
            (0..n)
                .map(|i| json!({"name":format!("{prefix}{i}"),"kind":{"type":"detector","detector":"email"},"action":"log","direction":"both"}))
                .collect(),
        )
        .to_string()
    };
    a.provider(
        "p",
        &[
            ("kind", "openai"),
            ("base_url", "http://127.0.0.1:9"),
            ("api_key", "sk-test-1111"),
        ],
    )
    .await;
    a.save(
        "/admin/routes",
        &[
            ("name", "chat"),
            ("strategy", "priority"),
            ("deployment_provider", "p"),
            ("deployment_model", "m"),
            ("deployment_weight", "1"),
        ],
    )
    .await;
    let mut ids = vec![];
    for (i, n) in [64, 64, 64, 64].into_iter().enumerate() {
        // The last set starts with one rule less than the limit allows.
        let n = if i == 3 { 63 } else { n };
        sqlx::query("INSERT INTO guardrail_sets(name,rules) VALUES(?,?)")
            .bind(format!("s{i}"))
            .bind(rules(&format!("s{i}-"), n))
            .execute(&a.st.db)
            .await
            .unwrap();
        let id: i64 = sqlx::query_scalar("SELECT id FROM guardrail_sets WHERE name=?")
            .bind(format!("s{i}"))
            .fetch_one(&a.st.db)
            .await
            .unwrap();
        sqlx::query("INSERT INTO guardrail_attachments(set_id,route) VALUES(?,'chat')")
            .bind(id)
            .execute(&a.st.db)
            .await
            .unwrap();
        ids.push(id);
    }
    sqlx::query("INSERT INTO guardrail_sets(name,rules) VALUES('one',?)")
        .bind(rules("one-", 1))
        .execute(&a.st.db)
        .await
        .unwrap();
    a.exec("INSERT INTO guardrail_attachments(set_id,route) SELECT id,'chat' FROM guardrail_sets WHERE name='one'")
        .await;
    let id = ids[3].to_string();
    let r = a
        .send(
            "/admin/guardrails",
            &[
                ("id", &id),
                ("name", "s3"),
                ("max_text_bytes", "1048576"),
                ("hook_url", ""),
                ("rules", &rules("s3-", 64)),
            ],
            false,
        )
        .await;
    assert_eq!(r.status(), 400);
    let body = r.text().await.unwrap();
    assert!(body.contains("256 rules"), "{body}");
}

#[tokio::test]
async fn unfinished_key_headers_match_the_header_only() {
    let engine = Engine::new(vec![RuleSet {
        rules: vec![Rule {
            name: "key".into(),
            kind: Kind::Detector {
                detector: "secret".into(),
            },
            action: Action::Redact,
            direction: Direction::Both,
        }],
        max_text_bytes: 16 * 1024 * 1024,
        ..Default::default()
    }])
    .unwrap();
    let header = "-----BEGIN PRIVATE KEY-----";
    // 1,000 unfinished headers, each followed by 8 KiB of body.
    let text = format!("{header}\n{}\n", "A".repeat(8192)).repeat(1000);
    let verdict = engine.inspect(Direction::Request, &text).await;
    assert_eq!(verdict.matches.len(), 1000);
    assert!(
        verdict
            .matches
            .iter()
            .all(|m| m.end - m.start == header.len())
    );
    // Blocks, a token after a block and a last unfinished header.
    let end = "-----END PRIVATE KEY-----";
    let token = format!("ghp_{}", "a".repeat(30));
    let text = format!("{header}\n{token}\n{header}\n{end}\n{token}\n{header}\n{end} {header}\nA");
    let verdict = engine.inspect(Direction::Request, &text).await;
    assert_eq!(
        verdict.text,
        "[REDACTED:key]\n[REDACTED:key]\n[REDACTED:key] [REDACTED:key]\nA"
    );
}

#[tokio::test]
async fn audit_shows_changes_of_ordered_configuration() {
    let a = app().await;
    let route = |weight: u32, first: &str, second: &str| {
        json!({"routes":[{"name":"chat","config_json":{"deployments":[
            {"provider":"p","model":"a","weight":weight},
            {"provider":"p","model":"b","weight":1}]},
            "rules":[{"id":first},{"id":second}]}]})
        .to_string()
    };
    let logins = |codex: bool| {
        let mut rows = vec![json!({"provider":"p","flow":"chatgpt"})];
        if codex {
            rows.insert(0, json!({"provider":"p","flow":"codex"}));
        }
        json!({ "oauth_credentials": rows }).to_string()
    };
    for (before, after) in [
        (route(1, "r1", "r2"), route(7, "r1", "r2")),
        (route(1, "r1", "r2"), route(1, "r2", "r1")),
        (logins(false), logins(true)),
    ] {
        sqlx::query("INSERT INTO admin_audit(account,action,target_type,target_id,summary,before_json,after_json) VALUES('chief','POST /admin/routes/{name}','routes','chat','HTTP 303.',?,?)")
            .bind(before)
            .bind(after)
            .execute(&a.st.db)
            .await
            .unwrap();
    }
    let page = a.page("/admin/audit").await;
    for line in [
        "routes chat config_json deployments 1 weight: 1 -&#62; 7",
        "routes chat rules 1 id: &#34;r1&#34; -&#62; &#34;r2&#34;",
        "oauth_credentials p codex: added",
    ] {
        assert!(page.contains(line), "{line}: {page}");
    }
}
