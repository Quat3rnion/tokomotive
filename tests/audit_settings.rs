//! Dashboard audit regressions for Settings, exporters, accounts, Secret stores,
//! Single sign-on and My account.

use axum::Router;
use tokomotive::{config::Config, db, settings, state::AppState};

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

async fn app() -> App {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg: Config = toml::from_str("").unwrap();
    cfg.server.database = format!("sqlite://{}/db.sqlite", dir.path().display());
    let database = db::connect(&cfg.server.database).await.unwrap();
    db::seed(&database, &cfg).await.unwrap();
    let st = AppState::new(&cfg, database, None).await.unwrap();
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

/// The result of an htmx POST.
struct Posted {
    status: u16,
    location: String,
    body: String,
}
impl Posted {
    /// A refused save: the message, about `field`.
    fn field(&self, field: &str, text: &str) {
        assert_eq!(self.status, 400, "{}", self.body);
        assert!(
            self.body.contains(&format!("data-field=\"{field}\"")),
            "{field}: {}",
            self.body
        );
        assert!(self.body.contains(text), "{text}: {}", self.body);
    }
    fn saved(&self, location: &str) {
        assert!(self.status < 400, "{}: {}", self.status, self.body);
        assert_eq!(self.location, location, "{}", self.body);
    }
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
    async fn post_as(&self, cookie: &str, path: &str, form: &[(&str, &str)]) -> Posted {
        let r = self
            .c
            .post(format!("{}{path}", self.url))
            .header("cookie", cookie)
            .header("hx-request", "true")
            .form(form)
            .send()
            .await
            .unwrap();
        let status = r.status().as_u16();
        let location = r
            .headers()
            .get("hx-redirect")
            .or_else(|| r.headers().get("location"))
            .map(|v| v.to_str().unwrap().to_owned())
            .unwrap_or_default();
        Posted {
            status,
            location,
            body: r.text().await.unwrap(),
        }
    }
    async fn post(&self, path: &str, form: &[(&str, &str)]) -> Posted {
        self.post_as(&self.owner, path, form).await
    }
    async fn account(&self, username: &str, role: &str) -> String {
        let r = self
            .post(
                "/admin/settings/accounts",
                &[
                    ("username", username),
                    ("role", role),
                    ("password", "account-password"),
                ],
            )
            .await;
        assert!(r.status < 400, "{}", r.body);
        let r = self
            .c
            .post(format!("{}/admin/login", self.url))
            .form(&[("username", username), ("password", "account-password")])
            .send()
            .await
            .unwrap();
        session(&r)
    }
    async fn id(&self, sql: &str) -> i64 {
        sqlx::query_scalar(sql)
            .fetch_one(&self.st.db)
            .await
            .unwrap()
    }
    async fn text(&self, sql: &str) -> String {
        sqlx::query_scalar(sql)
            .fetch_one(&self.st.db)
            .await
            .unwrap()
    }
    async fn run(&self, sql: &str) {
        sqlx::query(sql).execute(&self.st.db).await.unwrap();
    }
    async fn oidc_only(&self, username: &str, role: &str) -> String {
        let cookie = self.account(username, role).await;
        sqlx::query("UPDATE admin_accounts SET local_login=0 WHERE username=?")
            .bind(username)
            .execute(&self.st.db)
            .await
            .unwrap();
        cookie
    }
    async fn webhook(&self, url: &str) -> i64 {
        let r = self
            .post(
                "/admin/settings/alerts",
                &[("url", url), ("format", "generic"), ("enabled", "on")],
            )
            .await;
        assert!(r.status < 400, "{}", r.body);
        self.id("SELECT max(id) FROM alert_webhooks").await
    }
}

/// The HTML of one element: from `marker` to the next `end`.
fn part<'a>(html: &'a str, marker: &str, end: &str) -> &'a str {
    let start = html
        .find(marker)
        .unwrap_or_else(|| panic!("no {marker}: {html}"));
    let rest = &html[start..];
    &rest[..rest.find(end).unwrap_or(rest.len())]
}

const SERVER: &[(&str, &str)] = &[
    ("upstream_timeout_secs", "120"),
    ("session_days", "7"),
    ("failure_threshold", "3"),
    ("cooldown_secs", "30"),
    ("max_attempts", "3"),
];

fn server_with(extra: &[(&'static str, &'static str)]) -> Vec<(&'static str, &'static str)> {
    let mut form = SERVER.to_vec();
    form.extend_from_slice(extra);
    form
}

const EXPORTER: &[(&str, &str)] = &[
    ("name", "sink"),
    ("kind", "datadog"),
    ("site", "US1"),
    ("endpoint", "http://127.0.0.1:9"),
    ("allow_private", "on"),
    ("metrics", "on"),
    ("enabled", "on"),
    ("api_key", "key-one"),
];

fn exporter_with(extra: &[(&'static str, &'static str)]) -> Vec<(&'static str, &'static str)> {
    let mut form: Vec<_> = EXPORTER
        .iter()
        .copied()
        .filter(|(k, _)| !extra.iter().any(|(e, _)| e == k))
        .collect();
    form.extend_from_slice(extra);
    form
}

const VAULT: &[(&str, &str)] = &[
    ("typed", "true"),
    ("name", "main"),
    ("kind", "vault"),
    ("address", "http://127.0.0.1:9"),
    ("allow_private", "on"),
    ("vault_auth", "token"),
    ("vault_token", "fixture-token"),
];

/// ST-01
#[tokio::test]
async fn saving_the_global_proxy_keeps_model_resolution() {
    let a = app().await;
    let r = a
        .post(
            "/admin/providers",
            &[
                ("name", "openai"),
                ("kind", "openai"),
                ("base_url", "http://127.0.0.1:9"),
                ("api_key", "sk-test"),
            ],
        )
        .await;
    assert!(r.status < 400, "{}", r.body);
    // The models.dev identity gives this connected Provider its model ids.
    a.run("UPDATE models_dev_providers SET api='http://127.0.0.1:9' WHERE id='openai'")
        .await;
    a.st.reload_settings().await.unwrap();
    let before = a.post("/admin/route-try", &[("model", "gpt-4o")]).await;
    assert!(
        before.body.contains("Provider: openai. Model: gpt-4o."),
        "{}",
        before.body
    );
    for (path, form) in [
        ("/admin/settings/egress", [("mode", "none")]),
        ("/admin/providers/openai/egress", [("mode", "global")]),
    ] {
        let r = a.post(path, &form).await;
        assert!(r.status < 400, "{}", r.body);
        let after = a.post("/admin/route-try", &[("model", "gpt-4o")]).await;
        assert_eq!(after.body, before.body, "{path}");
    }
}

/// ST-02, V6-01, V6-09
#[tokio::test]
async fn adding_a_store_never_overwrites_one() {
    let a = app().await;
    let mut form = VAULT.to_vec();
    form.push(("new", "true"));
    a.post("/admin/settings/secrets", &form)
        .await
        .saved("/admin/settings/secrets#store-main");
    let mut duplicate = form.clone();
    duplicate[3].1 = "http://127.0.0.1:7777";
    a.post("/admin/settings/secrets", &duplicate)
        .await
        .field("name", "A store with this name exists.");
    assert_eq!(
        a.text("SELECT address FROM secret_stores").await,
        "http://127.0.0.1:9"
    );
    // The edit form sends no `new` field and keeps working.
    a.post("/admin/settings/secrets", VAULT)
        .await
        .saved("/admin/settings/secrets#store-main");
    let page = a.page("/admin/settings/secrets").await;
    assert_eq!(page.matches("name=\"new\" value=\"true\"").count(), 1);
    assert!(page.contains("pattern=\"[A-Za-z0-9_\\-]{1,64}\""), "{page}");
    // V6-20: the confirmation names the store.
    assert!(page.contains("data-confirm=\"Delete secret store main?"));
    assert!(page.contains("id=\"store-main\""));
    // V6-21: shared field markup.
    assert!(!page.contains("<label class=\"field"), "{page}");
}

/// ST-03
#[tokio::test]
async fn a_new_vendor_needs_a_new_key() {
    let a = app().await;
    let r = a.post("/admin/settings/exporters", EXPORTER).await;
    r.saved("/admin/settings#exporter-1");
    let maxim = exporter_with(&[
        ("id", "1"),
        ("kind", "maxim"),
        ("repo_id", "repo"),
        ("api_key", ""),
    ]);
    a.post("/admin/settings/exporters", &maxim)
        .await
        .field("api_key", "new vendor");
    assert_eq!(a.text("SELECT kind FROM exporters").await, "datadog");
    let page = a.page("/admin/settings").await;
    assert!(page.contains("data-confirm=\"Delete exporter sink?"));
}

/// ST-09
#[tokio::test]
async fn an_unresolvable_exporter_can_be_disabled() {
    let a = app().await;
    a.post("/admin/settings/exporters", EXPORTER)
        .await
        .saved("/admin/settings#exporter-1");
    a.run("UPDATE exporters SET endpoint='https://gone.invalid',allow_private=0")
        .await;
    let gone = exporter_with(&[
        ("id", "1"),
        ("endpoint", "https://gone.invalid"),
        ("allow_private", ""),
        ("api_key", ""),
    ]);
    // Still enabled: the address is checked and the field is named (V6-13).
    a.post("/admin/settings/exporters", &gone)
        .await
        .field("endpoint", "does not resolve");
    let off: Vec<_> = gone.into_iter().filter(|(k, _)| *k != "enabled").collect();
    a.post("/admin/settings/exporters", &off)
        .await
        .saved("/admin/settings#exporter-1");
    assert_eq!(a.id("SELECT enabled FROM exporters").await, 0);
}

/// ST-04
#[tokio::test]
async fn the_recovery_username_stays_usable() {
    let a = app().await;
    a.oidc_only("sso", "viewer").await;
    a.run("UPDATE admin_accounts SET username='boss' WHERE username='admin'")
        .await;
    let id = a
        .id("SELECT id FROM admin_accounts WHERE username='sso'")
        .await;
    a.post(
        &format!("/admin/settings/accounts/{id}"),
        &[("username", "Admin"), ("role", "viewer")],
    )
    .await
    .field("username", "recovery");
    // An existing conflict: recovery turns password login on again.
    a.run("UPDATE admin_accounts SET username='Admin' WHERE username='sso'")
        .await;
    let hash = settings::hash_password("recovery-password").unwrap();
    settings::put(&a.st.db, "admin_password_hash", &hash)
        .await
        .unwrap();
    assert_eq!(
        a.id("SELECT local_login FROM admin_accounts WHERE username='admin'")
            .await,
        1
    );
    // The same for the trigger that runs on the first insert.
    a.run("DELETE FROM settings WHERE key='admin_password_hash'")
        .await;
    a.run("UPDATE admin_accounts SET local_login=0 WHERE username='admin' AND EXISTS(SELECT 1 FROM admin_accounts WHERE role='owner' AND local_login=1 AND username!='admin')")
        .await;
    settings::put(&a.st.db, "admin_password_hash", &hash)
        .await
        .unwrap();
    assert_eq!(
        a.id("SELECT local_login FROM admin_accounts WHERE username='admin'")
            .await,
        1
    );
}

/// ST-05, ST-19, V6-08, V6-25
#[tokio::test]
async fn single_sign_on_accounts_have_no_password_controls() {
    let a = app().await;
    let sso = a.oidc_only("sso", "viewer").await;
    let id = a
        .id("SELECT id FROM admin_accounts WHERE username='sso'")
        .await;
    let html = a.page("/admin/settings").await;
    let item = part(&html, &format!("id=\"account-{id}\""), "\n</div>");
    assert!(item.contains("Login: Single sign-on"), "{item}");
    assert!(!item.contains("name=\"password\""), "{item}");
    assert!(html.contains("Login: Password"));
    assert!(html.contains("One Owner with a password must remain."));
    a.post(
        &format!("/admin/settings/accounts/{id}"),
        &[
            ("username", "sso"),
            ("role", "viewer"),
            ("password", "another-password"),
        ],
    )
    .await
    .field("password", "Single sign-on");
    a.post_as(
        &sso,
        "/admin/settings/password",
        &[("current_password", "x"), ("password", "another-password")],
    )
    .await
    .field("current_password", "Single sign-on");
    let html = a.page_as(&sso, "/admin/settings").await;
    assert!(!html.contains("id=\"password\""), "{html}");
    assert!(!html.contains("href=\"#password-h\""));
    let account = a.page_as(&sso, "/admin/account").await;
    assert!(!account.contains("Change local password"), "{account}");
    assert!(account.contains("class=\"crumbs\""));
    assert!(account.contains("href=\"/admin/settings\" aria-current=\"page\""));
    // The last Owner with a password cannot go, even with a second Owner.
    a.run("UPDATE admin_accounts SET role='owner' WHERE username='sso'")
        .await;
    let admin = a
        .id("SELECT id FROM admin_accounts WHERE username='admin'")
        .await;
    let r = a
        .post(&format!("/admin/settings/accounts/{admin}/delete"), &[])
        .await;
    assert_eq!(r.status, 400);
    assert!(r.body.contains("Owner with a password"), "{}", r.body);
}

/// ST-06
#[tokio::test]
async fn an_admin_reads_the_proxy_but_cannot_edit_it() {
    let a = app().await;
    let admin = a.account("second", "admin").await;
    let html = a.page_as(&admin, "/admin/settings").await;
    let egress = part(&html, "id=\"egress\"", "</section>");
    assert!(egress.contains("Current proxy"), "{egress}");
    assert!(egress.contains("Only an Owner can change this proxy."));
    assert!(!egress.contains("<form"), "{egress}");
}

/// ST-07, ST-14, V6-17
#[tokio::test]
async fn webhook_actions_are_safe() {
    let a = app().await;
    let first = a.webhook("http://127.0.0.1:9/one").await;
    let second = a.webhook("http://127.0.0.1:9/two").await;
    a.run(&format!(
        "UPDATE alert_webhooks SET enabled=0 WHERE id={second}"
    ))
    .await;
    let r = a
        .post(&format!("/admin/settings/alerts/{second}/test"), &[])
        .await;
    assert_eq!(r.status, 400, "{}", r.body);
    assert!(r.body.contains("Enable this webhook"), "{}", r.body);
    let r = a.post("/admin/settings/alerts/999/test", &[]).await;
    assert_eq!(r.status, 400, "{}", r.body);
    let html = a.page("/admin/settings").await;
    assert!(html.contains(&format!("127.0.0.1 (webhook {first}, Generic JSON)")));
    let off = part(
        &html,
        &format!("id=\"hook-{second}\""),
        "Delete webhook</button>",
    );
    assert!(off.contains(">Disabled</span>"), "{off}");
    assert!(!off.contains("Send test</button>"), "{off}");
    assert!(off.contains("Enable this webhook"), "{off}");
    assert!(html.contains(&format!(
        "data-confirm=\"Delete webhook 127.0.0.1 (webhook {first}, Generic JSON)?"
    )));
}

/// ST-13, V6-05
#[tokio::test]
async fn alert_thresholds_have_one_form() {
    let a = app().await;
    a.webhook("http://127.0.0.1:9/one").await;
    a.webhook("http://127.0.0.1:9/two").await;
    let html = a.page("/admin/settings").await;
    assert_eq!(html.matches("name=\"thresholds\"").count(), 1);
    assert!(html.contains("Alert thresholds (all webhooks)"));
    a.post(
        "/admin/settings/alerts/thresholds",
        &[("thresholds", "66,33")],
    )
    .await
    .saved("/admin/settings#alerts");
    assert_eq!(
        settings::value(&a.st.db, "alert_thresholds").await.unwrap(),
        Some("66,33".into())
    );
    a.post("/admin/settings/alerts/thresholds", &[("thresholds", "0")])
        .await
        .field("thresholds", "from 1 to 100");
}

/// ST-15
#[tokio::test]
async fn saving_a_deleted_webhook_is_refused() {
    let a = app().await;
    let id = a.webhook("http://127.0.0.1:9/one").await;
    a.run("DELETE FROM alert_webhooks").await;
    for url in ["", "http://127.0.0.1:9/two"] {
        let r = a
            .post(
                "/admin/settings/alerts",
                &[
                    ("id", &id.to_string()),
                    ("url", url),
                    ("format", "generic"),
                    ("thresholds", "10"),
                ],
            )
            .await;
        assert_eq!(r.status, 400, "{}", r.body);
        assert!(r.body.contains("Reload the page"), "{}", r.body);
    }
    assert_eq!(
        settings::value(&a.st.db, "alert_thresholds").await.unwrap(),
        None
    );
}

/// ST-20
#[tokio::test]
async fn a_new_webhook_url_has_no_delivery_status() {
    let a = app().await;
    let id = a.webhook("http://127.0.0.1:9/one").await;
    a.run("UPDATE alert_webhooks SET last_status='HTTP 204',last_delivery_at=1700000000")
        .await;
    let html = a.page("/admin/settings").await;
    assert!(html.contains("2023-11-14 22:13 UTC"), "{html}");
    let id = id.to_string();
    let form = [("id", id.as_str()), ("format", "slack"), ("url", "")];
    a.post("/admin/settings/alerts", &form)
        .await
        .saved(&format!("/admin/settings#hook-{id}"));
    assert_eq!(
        a.text("SELECT last_status FROM alert_webhooks").await,
        "HTTP 204"
    );
    let form = [
        ("id", id.as_str()),
        ("format", "slack"),
        ("url", "http://127.0.0.1:9/two"),
    ];
    a.post("/admin/settings/alerts", &form)
        .await
        .saved(&format!("/admin/settings#hook-{id}"));
    assert_eq!(
        a.text("SELECT last_status FROM alert_webhooks").await,
        "Not sent"
    );
    assert_eq!(
        a.id("SELECT count(*) FROM alert_webhooks WHERE last_delivery_at IS NULL")
            .await,
        1
    );
}

/// ST-08
#[tokio::test]
async fn a_metrics_token_must_fit_a_header() {
    let a = app().await;
    for token in [" secret", "secret ", "sec\u{e9}t", "sec\tret"] {
        let mut form = SERVER.to_vec();
        form.push(("metrics_token", token));
        a.post("/admin/settings", &form)
            .await
            .field("metrics_token", "spaces at the start or end");
    }
    assert!(a.st.settings().metrics_token.is_none());
}

/// ST-16
#[tokio::test]
async fn late_cache_maintenance_does_not_fail_the_save() {
    let a = app().await;
    a.run("INSERT INTO response_cache(key,body,body_bytes,created_ms,expires_ms) VALUES('k','b',1,0,0)")
        .await;
    a.run("CREATE TRIGGER fail_prune BEFORE DELETE ON response_cache BEGIN SELECT RAISE(ABORT,'busy'); END")
        .await;
    a.post("/admin/settings", SERVER)
        .await
        .saved("/admin/settings#server");
    assert_eq!(a.st.settings().upstream_timeout_secs, 120);
}

/// ST-17, V6-07
#[tokio::test]
async fn link_controls_need_single_sign_on() {
    let a = app().await;
    let html = a.page("/admin/settings").await;
    assert!(!html.contains("/admin/oidc/link"), "{html}");
    assert!(!html.contains("Link your account"), "{html}");
    let r = a.post("/admin/oidc/link", &[("account_id", "1")]).await;
    assert_eq!(r.status, 401);
    assert!(
        r.body.contains("Single sign-on is not enabled."),
        "{}",
        r.body
    );
    settings::put(&a.st.db, "dashboard_oidc", r#"{"enabled":true}"#)
        .await
        .unwrap();
    let html = a.page("/admin/settings").await;
    assert!(
        html.contains("aria-label=\"Link OIDC identity to admin\">Link OIDC identity</button>")
    );
}

/// ST-18
#[tokio::test]
async fn the_store_form_uses_the_browse_project_rule() {
    let a = app().await;
    let form = [
        ("typed", "true"),
        ("name", "g"),
        ("kind", "gcp-sm"),
        ("address", "http://127.0.0.1:9"),
        ("allow_private", "on"),
        ("gcp_auth", "metadata"),
        ("gcp_project", "my_project"),
    ];
    a.post("/admin/settings/secrets", &form)
        .await
        .field("gcp_project", "letters, digits or hyphens");
}

/// ST-22, V6-11
#[tokio::test]
async fn saves_return_to_the_edited_place() {
    let a = app().await;
    a.post("/admin/settings", SERVER)
        .await
        .saved("/admin/settings#server");
    a.post("/admin/settings/mode", &[("mode", "simple")])
        .await
        .saved("/admin/settings#mode");
    a.account("second", "admin").await;
    let id = a.id("SELECT max(id) FROM admin_accounts").await;
    a.post(
        &format!("/admin/settings/accounts/{id}"),
        &[("username", "second"), ("role", "admin")],
    )
    .await
    .saved(&format!("/admin/settings#account-{id}"));
}

/// ST-23, V6-18
#[tokio::test]
async fn every_toc_link_resolves_in_page_order() {
    let a = app().await;
    let html = a.page("/admin/settings").await;
    let toc = part(&html, "<nav class=\"toc\"", "</nav>");
    let links: Vec<&str> = toc
        .split("href=\"")
        .skip(1)
        .map(|s| s.split('"').next().unwrap())
        .collect();
    for wanted in ["#cache-h", "#metrics-h"] {
        assert!(links.contains(&wanted), "{links:?}");
    }
    let pages = links.iter().position(|l| !l.starts_with('#')).unwrap();
    assert!(
        links[pages..].iter().all(|l| l.starts_with("/admin/")),
        "{links:?}"
    );
    let places: Vec<usize> = links[..pages]
        .iter()
        .map(|l| {
            html.find(&format!("id=\"{}\"", &l[1..]))
                .unwrap_or_else(|| panic!("no target {l}"))
        })
        .collect();
    assert!(places.is_sorted(), "{links:?} {places:?}");
}

/// ST-24, V6-16
#[tokio::test]
async fn a_viewer_reads_the_values_and_sees_no_add_forms() {
    let a = app().await;
    let viewer = a.account("reader", "viewer").await;
    let html = a.page_as(&viewer, "/admin/settings").await;
    for absent in ["Add a webhook", "Add an exporter", "Not tested."] {
        assert!(!html.contains(absent), "{absent}");
    }
    assert!(part(&html, "id=\"server\"", "</section>").contains("<dt>Upstream timeout</dt>"));
    assert!(part(&html, "id=\"observability\"", "</section>").contains("<dt>Sample ratio</dt>"));
    assert!(part(&html, "id=\"models-dev\"", "</section>").contains("<dt>Model data URL</dt>"));
    assert!(part(&html, "id=\"alerts\"", "</section>").contains("<dt>Thresholds</dt>"));
    assert!(html.contains("No exporters yet."));
    assert!(html.contains("No webhooks yet."));
    a.webhook("http://127.0.0.1:9/one").await;
    a.post("/admin/settings/exporters", EXPORTER)
        .await
        .saved("/admin/settings#exporter-1");
    let html = a.page_as(&viewer, "/admin/settings").await;
    assert!(part(&html, "id=\"alerts\"", "</section>").contains("<dt>Format</dt>"));
    assert!(part(&html, "id=\"exporter-1\"", "</section>").contains("<dt>Sample rate</dt>"));
}

/// V6-12
#[tokio::test]
async fn an_exporter_test_answers_in_a_sentence() {
    let a = app().await;
    a.post("/admin/settings/exporters", EXPORTER)
        .await
        .saved("/admin/settings#exporter-1");
    let r = a.post("/admin/settings/exporters/1/test", &[]).await;
    assert_eq!(r.status, 200);
    assert_eq!(
        r.body,
        "Test failed. No response from the endpoint. Check the site and network."
    );
    // Scripts still get the JSON result.
    let r =
        a.c.post(format!("{}/admin/settings/exporters/1/test", a.url))
            .header("cookie", &a.owner)
            .send()
            .await
            .unwrap();
    assert_eq!(
        r.json::<serde_json::Value>().await.unwrap()["outcome"],
        "failed"
    );
    let html = a.page("/admin/settings").await;
    assert!(html.contains("data-busy=\"Testing...\">Test sample</button>"));
}

/// V6-13, V6-22, V6-23, V6-25
#[tokio::test]
async fn single_sign_on_errors_name_the_field() {
    let a = app().await;
    let form = [
        ("public_base_url", "https://gone.invalid"),
        ("token_auth", "client_secret_basic"),
        ("default_role", "deny"),
        ("groups_claim", "groups"),
        ("button_label", "SSO"),
        ("scopes", "openid"),
    ];
    let r = a.post("/admin/settings/oidc", &form).await;
    r.field("public_base_url", "does not resolve");
    assert!(!r.body.contains("store"), "{}", r.body);
    let mut issuer = form;
    issuer[0].1 = "";
    let mut issuer = issuer.to_vec();
    issuer.extend([
        ("enabled", "on"),
        ("client_id", "id"),
        ("client_secret", "secret"),
        ("public_base_url", "http://127.0.0.1:9"),
        ("allow_private", "on"),
        ("issuer", "http://127.0.0.1:9"),
    ]);
    issuer.remove(0);
    a.post("/admin/settings/oidc", &issuer)
        .await
        .field("issuer", "Cannot connect");
    let html = a.page("/admin/settings/oidc").await;
    assert!(!html.contains("data-kind=\"role\""), "{html}");
    assert!(html.contains("href=\"/admin/settings\" aria-current=\"page\""));
    assert!(html.contains("class=\"crumbs\""));
    assert!(
        a.page("/admin/settings/secrets")
            .await
            .contains("class=\"crumbs\"")
    );
}

/// V6-14
#[tokio::test]
async fn errors_about_one_field_name_it() {
    let a = app().await;
    a.post(
        "/admin/settings",
        &server_with(&[
            ("unknown_model_policy", "route"),
            ("unknown_model_route", "nope"),
        ]),
    )
    .await
    .field("unknown_model_route", "Choose an existing Route");
    a.post(
        "/admin/settings/password",
        &[("current_password", "wrong"), ("password", "long-enough-2")],
    )
    .await
    .field("current_password", "Incorrect current password.");
    a.post(
        "/admin/settings/password",
        &[("current_password", "long-password"), ("password", "short")],
    )
    .await
    .field("password", "at least 8");
    for endpoint in ["ftp://collector", ""] {
        a.post(
            "/admin/settings/observability",
            &[
                ("enabled", "on"),
                ("endpoint", endpoint),
                ("headers", ""),
                ("service_name", "t"),
                ("sample_ratio", "1"),
                ("body_cap", "10"),
                ("retention_days", "1"),
            ],
        )
        .await
        .field("endpoint", "collector URL");
    }
    a.post(
        "/admin/settings/accounts",
        &[
            ("username", "admin"),
            ("role", "viewer"),
            ("password", "long-enough"),
        ],
    )
    .await
    .field("username", "already in use");
}

/// V6-09: browsers compile `pattern` with the `v` flag, where a `-` in a class
/// must be a range or escaped.
#[test]
fn patterns_escape_a_literal_hyphen() {
    for name in [
        "secret_store_fields.html",
        "providers.html",
        "provider_add.html",
    ] {
        let path = format!("{}/templates/{name}", env!("CARGO_MANIFEST_DIR"));
        let html = std::fs::read_to_string(path).unwrap();
        for pattern in html.split("pattern=\"").skip(1) {
            let pattern = pattern.split('"').next().unwrap();
            for bad in ["_-]", "(-", "}-["] {
                assert!(!pattern.contains(bad), "{name}: {pattern}");
            }
        }
    }
}
