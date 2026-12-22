//! Dashboard shell, pickers, sign-in, Overview and Usage: audit regressions.

use tokomotive::{catalog::Quote, config::Config, db, ratelimit::Limits, state::AppState};
use tokomotive::{db::NewEntry, usage::Usage};

struct App {
    _dir: tempfile::TempDir,
    st: AppState,
    url: String,
    c: reqwest::Client,
    cookie: String,
}

async fn start() -> App {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg: Config = toml::from_str("").unwrap();
    cfg.server.database = format!("sqlite://{}/db.sqlite", dir.path().display());
    let st = tokomotive::init(&cfg, None).await.unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let router = tokomotive::router(st.clone());
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let c = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    App {
        _dir: dir,
        st,
        url,
        c,
        cookie: String::new(),
    }
}

fn session(r: &reqwest::Response) -> String {
    r.headers()
        .get_all("set-cookie")
        .iter()
        .filter_map(|v| v.to_str().ok())
        .find(|v| v.starts_with("tokomotive_session="))
        .expect("session cookie")
        .split(';')
        .next()
        .unwrap()
        .to_owned()
}

/// A started app after Setup, logged in as the Owner.
async fn app() -> App {
    let mut a = start().await;
    let r =
        a.c.post(format!("{}/setup", a.url))
            .form(&[("password", "long-password"), ("mode", "full")])
            .send()
            .await
            .unwrap();
    a.cookie = session(&r);
    a
}

impl App {
    async fn get(&self, path: &str) -> (u16, String) {
        let r = self
            .c
            .get(format!("{}{path}", self.url))
            .header("cookie", &self.cookie)
            .send()
            .await
            .unwrap();
        (r.status().as_u16(), r.text().await.unwrap())
    }

    async fn post(&self, path: &str, form: &[(&str, &str)]) -> reqwest::Response {
        self.c
            .post(format!("{}{path}", self.url))
            .header("cookie", &self.cookie)
            .form(form)
            .send()
            .await
            .unwrap()
    }

    async fn team(&self, name: &str) -> i64 {
        sqlx::query_scalar("INSERT INTO teams(name,created_at) VALUES(?,0) RETURNING id")
            .bind(name)
            .fetch_one(&self.st.db)
            .await
            .unwrap()
    }

    async fn user(&self, name: &str, team: Option<i64>) -> (i64, i64) {
        let user: i64 = sqlx::query_scalar(
            "INSERT INTO users(name,team_id,budget_monthly,disabled,created_at) VALUES(?,?,0,0,0) RETURNING id",
        )
        .bind(name)
        .bind(team)
        .fetch_one(&self.st.db)
        .await
        .unwrap();
        let (key, _) = db::create_key_with_limits(&self.st.db, user, "", None, Limits::default())
            .await
            .unwrap();
        (user, key)
    }

    async fn insert(&self, e: NewEntry) {
        db::insert_entry(&self.st.db, &e).await.unwrap().unwrap();
    }

    async fn simple_mode(&self) {
        let r = self
            .post("/admin/settings/mode", &[("mode", "simple")])
            .await;
        assert_eq!(r.status(), 303);
    }
}

fn now_ms() -> i64 {
    db::now_s() * 1000
}

fn entry((user_id, key_id): (i64, i64), model: &str) -> NewEntry {
    NewEntry {
        route_rule: None,
        cache_hit: false,
        semantic_cache_hit: false,
        semantic_cache_embed: false,
        session_affinity: None,
        reported_cost_micros: None,
        ts_ms: now_ms(),
        user_id,
        key_id,
        team_id: None,
        provider: "mock".into(),
        subscription: false,
        endpoint: "chat_completions".into(),
        requested_model: Some(model.into()),
        model: Some(model.into()),
        status: 200,
        streamed: false,
        usage: Usage {
            input: 10,
            output: 5,
            ..Default::default()
        },
        quote: Quote::default(),
        estimated: false,
        latency_ms: 100,
        ttft_ms: None,
        client_aborted: false,
        provider_key: Some(0),
        attempts: 1,
    }
}

/// The row headers of the first table, in order, without markup.
fn row_names(html: &str) -> Vec<String> {
    let table = html.split("</table>").next().unwrap();
    table
        .split("<th scope=\"row\">")
        .skip(1)
        .map(|r| {
            let cell = r.split("</th>").next().unwrap();
            cell.split('<')
                .map(|part| part.split_once('>').map_or(part, |(_, text)| text))
                .collect()
        })
        .collect()
}

// S01
#[tokio::test]
async fn history_stays_with_the_team_of_the_request() {
    let a = app().await;
    let old = a.team("team-then").await;
    let new = a.team("team-now").await;
    let ada = a.user("ada", Some(new)).await;
    let mut e = entry(ada, "m");
    e.team_id = Some(old);
    a.insert(e).await;
    let (_, usage) = a.get("/admin/usage?group=team").await;
    assert_eq!(row_names(&usage), ["team-then"], "{usage}");
    let (_, overview) = a.get("/admin").await;
    let by_team = overview.split("id=\"by-team-h\"").nth(1).unwrap();
    assert_eq!(row_names(by_team), ["team-then"], "{by_team}");
}

// S04
#[tokio::test]
async fn profit_sort_uses_the_profit_of_the_whole_group() {
    let a = app().await;
    let ada = a.user("ada", None).await;
    for (model, price) in [("two-small", 10), ("two-small", 10), ("one-big", 15)] {
        let mut e = entry(ada, model);
        e.quote.price_micros = price * 1_000_000;
        a.insert(e).await;
    }
    let (_, html) = a.get("/admin/usage?sort=profit&direction=desc").await;
    assert_eq!(row_names(&html), ["two-small", "one-big"], "{html}");
}

// S05
#[tokio::test]
async fn a_range_covers_its_whole_advertised_duration() {
    let a = app().await;
    let ada = a.user("ada", None).await;
    for (span, name) in [
        (86_400, "day"),
        (7 * 86_400, "week"),
        (30 * 86_400, "month"),
    ] {
        let mut e = entry(ada, name);
        e.ts_ms = now_ms() - (span - 30) * 1000;
        a.insert(e).await;
        let mut old = entry(ada, "too-old");
        old.ts_ms = now_ms() - (span + 30) * 1000;
        old.requested_model = Some(format!("older-than-{name}"));
        old.model = old.requested_model.clone();
        a.insert(old).await;
    }
    for (range, expected) in [("24h", 1), ("7d", 3), ("30d", 5)] {
        let (_, html) = a.get(&format!("/admin?range={range}")).await;
        // The tile and the chart legend (from rollups) agree with the tables
        // (from the Ledger).
        assert!(
            html.contains(&format!("{expected} errors in"))
                || html.contains(&format!("in {expected} requests")),
            "{range}: {html}"
        );
        assert!(
            html.contains(&format!("Requests <b>{expected}</b>")),
            "{range}: {html}"
        );
        let (_, usage) = a.get(&format!("/admin/usage?range={range}")).await;
        assert_eq!(row_names(&usage).len(), expected, "{range}: {usage}");
    }
}

// S07
#[tokio::test]
async fn usage_model_filter_matches_the_catalog_model_name() {
    let a = app().await;
    let ada = a.user("ada", None).await;
    let model: i64 = sqlx::query_scalar(
        "INSERT INTO models(name,provider,aliases,created_at) VALUES('catalog-name','mock','[]',0) RETURNING id",
    )
    .fetch_one(&a.st.db)
    .await
    .unwrap();
    let mut e = entry(ada, "dated-2026-01-01");
    e.quote.model_id = Some(model);
    a.insert(e).await;
    let (_, html) = a.get("/admin/usage?model=catalog-name").await;
    assert_eq!(row_names(&html), ["catalog-name"], "{html}");
}

// S08
#[tokio::test]
async fn model_search_has_no_prices_in_simple_mode() {
    let a = app().await;
    let r = a
        .post(
            "/admin/providers",
            &[
                ("name", "mock"),
                ("kind", "openai"),
                ("base_url", "http://127.0.0.1:9"),
                ("api_key", "sk-test-1234"),
            ],
        )
        .await;
    assert_eq!(r.status(), 303);
    let r = a
        .post(
            "/admin/models",
            &[
                ("name", "priced"),
                ("provider", "mock"),
                ("aliases", ""),
                ("input", "7"),
                ("output", "9"),
            ],
        )
        .await;
    assert_eq!(r.status(), 303, "{}", r.text().await.unwrap());
    let json = "/admin/search/models?q=priced&src=model";
    let (_, full) = a.get(json).await;
    assert!(full.contains("$7.00 in"), "{full}");
    a.simple_mode().await;
    let (_, simple) = a.get(json).await;
    assert!(
        simple.contains("priced") && !simple.contains('$'),
        "{simple}"
    );
    let html =
        a.c.get(format!("{}{json}", a.url))
            .header("cookie", &a.cookie)
            .header("accept", "text/html")
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
    assert!(html.contains("priced") && !html.contains('$'), "{html}");
}

// A02
#[tokio::test]
async fn two_mcp_access_chips_save_on_keys_and_teams() {
    let a = app().await;
    let team = a.team("ops").await;
    let (_, key) = a.user("ada", Some(team)).await;
    for path in [
        format!("/admin/keys/{key}/mcp"),
        format!("/admin/teams/{team}/mcp"),
    ] {
        let r = a
            .post(&path, &[("mcp_allow", "one/*"), ("mcp_allow", "two/*")])
            .await;
        let status = r.status();
        let body = r.text().await.unwrap();
        // Unknown servers are refused by the access check, not by the parser.
        assert_ne!(status, 422, "{path}: {body}");
        assert!(!body.contains("The form is incomplete"), "{path}: {body}");
    }
}

// S09
#[tokio::test]
async fn overview_refresh_includes_the_checklist_and_price_alerts() {
    let a = app().await;
    let (_, html) = a.get("/admin").await;
    for id in ["id=\"price-alerts\"", "id=\"setup-steps\""] {
        assert!(html.contains(id), "{id}: {html}");
    }
    assert_eq!(
        html.matches("hx-select-oob=\"#price-alerts,#setup-steps\"")
            .count(),
        2,
        "{html}"
    );
}

// S10
#[tokio::test]
async fn htmx_error_fragments_override_the_selection() {
    let a = app().await;
    let r =
        a.c.get(format!("{}/admin/no-such-page", a.url))
            .header("cookie", &a.cookie)
            .header("hx-request", "true")
            .send()
            .await
            .unwrap();
    assert_eq!(r.status(), 404);
    assert_eq!(r.headers()["hx-reselect"], "p");
}

// S11
#[tokio::test]
async fn flag_links_keep_the_overview_range() {
    let a = app().await;
    let ada = a.user("ada", None).await;
    let mut e = entry(ada, "m");
    e.quote.unpriced = true;
    e.estimated = true;
    a.insert(e).await;
    let day = chrono::DateTime::from_timestamp(db::now_s() - 7 * 86_400, 0)
        .unwrap()
        .format("%Y-%m-%d")
        .to_string();
    let (_, html) = a.get("/admin?range=7d").await;
    for filter in ["unpriced", "estimated"] {
        let link = format!("/admin/ledger?filter={filter}&#38;from={day}");
        let plain = format!("/admin/ledger?filter={filter}&from={day}");
        assert!(html.contains(&link) || html.contains(&plain), "{html}");
    }
    assert!(html.contains(&format!("from {day}")), "{html}");
}

// S14
#[tokio::test]
async fn error_pages_keep_the_viewer_role_and_simple_mode() {
    let mut a = app().await;
    a.simple_mode().await;
    let r = a
        .post(
            "/admin/settings/accounts",
            &[
                ("username", "vera"),
                ("role", "viewer"),
                ("password", "viewer-password"),
            ],
        )
        .await;
    assert_eq!(r.status(), 303, "{}", r.text().await.unwrap());
    let r = a
        .post(
            "/admin/login",
            &[("username", "vera"), ("password", "viewer-password")],
        )
        .await;
    a.cookie = session(&r);
    for path in ["/admin/audit", "/admin/no-such-page"] {
        let (status, html) = a.get(path).await;
        assert!(status == 403 || status == 404);
        assert!(html.contains(">Simple Mode</a>"), "{path}: {html}");
        assert!(!html.contains(">Audit log</a>"), "{path}: {html}");
    }
    // Viewer gating: no Setup checklist.
    let (_, html) = a.get("/admin").await;
    assert!(!html.contains("Get started"), "{html}");
}

// S16
#[tokio::test]
async fn route_picker_names_every_strategy() {
    let a = app().await;
    for (name, strategy) in [("q", "quota"), ("ad", "adaptive")] {
        sqlx::query("INSERT INTO routes(name,config_json) VALUES(?,?)")
            .bind(name)
            .bind(format!(
                "{{\"strategy\":\"{strategy}\",\"deployments\":[]}}"
            ))
            .execute(&a.st.db)
            .await
            .unwrap();
    }
    let (_, json) = a.get("/admin/search/routes?q=").await;
    assert!(json.contains("Quota, 0 Deployments"), "{json}");
    assert!(json.contains("Adaptive, 0 Deployments"), "{json}");
}

// S18
#[tokio::test]
async fn failed_login_keeps_the_username() {
    let a = app().await;
    let (_, html) = a.get("/admin/login").await;
    assert!(html.contains("name=\"username\" value=\"admin\""), "{html}");
    let r = a
        .post("/admin/login", &[("username", "vera"), ("password", "no")])
        .await;
    assert_eq!(r.status(), 401);
    let html = r.text().await.unwrap();
    assert!(html.contains("name=\"username\" value=\"vera\""), "{html}");
}

// S24
#[tokio::test]
async fn audit_nav_link_can_be_marked_current() {
    let template = include_str!("../templates/base.html");
    assert!(template.contains("<a href=\"/admin/audit\" {% block nav_audit %}{% endblock %}>"));
}

// S25
#[tokio::test]
async fn setup_error_page_links_back_to_setup() {
    let a = start().await;
    let r =
        a.c.post(format!("{}/setup", a.url))
            .header("referer", format!("{}/setup", a.url))
            .form(&[("password", "short"), ("mode", "full")])
            .send()
            .await
            .unwrap();
    assert_eq!(r.status(), 400);
    let html = r.text().await.unwrap();
    assert!(
        html.contains("<a href=\"/setup\">Go back to the form</a>"),
        "{html}"
    );
}

// V1-17
#[tokio::test]
async fn usage_headers_mark_numbers_and_the_sorted_column() {
    let a = app().await;
    let ada = a.user("ada", None).await;
    a.insert(entry(ada, "m")).await;
    let (_, html) = a.get("/admin/usage").await;
    let head = html
        .split("<thead>")
        .nth(1)
        .unwrap()
        .split("</thead>")
        .next()
        .unwrap();
    assert!(
        head.contains("<th scope=\"col\" class=\"n\" aria-sort=\"descending\">"),
        "{head}"
    );
    assert!(
        head.contains("Requests <span aria-hidden=\"true\">\u{2193}</span>"),
        "{head}"
    );
    assert!(head.contains("<th scope=\"col\"><a "), "{head}");
    let name = head
        .split("sort=key")
        .nth(1)
        .unwrap()
        .split('"')
        .next()
        .unwrap();
    assert!(name.contains("direction=asc"), "{head}");
    let (_, html) = a.get("/admin/usage?sort=key&direction=asc").await;
    assert!(
        html.contains("<th scope=\"col\" aria-sort=\"ascending\">"),
        "{html}"
    );
}

// V1-18
#[tokio::test]
async fn usage_and_overview_rows_link_to_the_ledger() {
    let a = app().await;
    let ada = a.user("ada b", None).await;
    let model: i64 = sqlx::query_scalar(
        "INSERT INTO models(name,provider,aliases,created_at) VALUES('catalog-name','mock','[]',0) RETURNING id",
    )
    .fetch_one(&a.st.db)
    .await
    .unwrap();
    let mut e = entry(ada, "dated&1");
    e.quote.model_id = Some(model);
    a.insert(e).await;
    let from = chrono::DateTime::from_timestamp(db::now_s() - 86_400, 0)
        .unwrap()
        .format("%Y-%m-%d")
        .to_string();
    for (group, query) in [
        ("model", "model=catalog-name"),
        ("provider", "provider=mock"),
        ("user", "user=ada+b"),
    ] {
        let (_, html) = a.get(&format!("/admin/usage?group={group}")).await;
        let link = format!("href=\"/admin/ledger?{query}&#38;from={from}\"");
        assert!(html.contains(&link), "{link}: {html}");
        let (_, overview) = a.get("/admin").await;
        assert!(overview.contains(&link), "{link}: {overview}");
    }
    let (_, ledger) = a.get("/admin/ledger?model=catalog-name").await;
    assert!(ledger.contains("dated&#38;1"), "{ledger}");
}

// V1-21
#[tokio::test]
async fn signing_in_returns_to_the_requested_page() {
    let a = app().await;
    let r =
        a.c.get(format!("{}/admin/ledger?provider=openai&status=200", a.url))
            .header("accept", "text/html")
            .send()
            .await
            .unwrap();
    let next = "%2Fadmin%2Fledger%3Fprovider%3Dopenai%26status%3D200";
    assert_eq!(r.headers()["location"], format!("/admin/login?next={next}"));
    let html = a.get(&format!("/admin/login?next={next}")).await.1;
    assert!(
        html.contains("name=\"next\" value=\"/admin/ledger?provider=openai&#38;status=200\""),
        "{html}"
    );
    let login = |next: &'static str| {
        let a = &a;
        async move {
            let r = a
                .post(
                    "/admin/login",
                    &[("password", "long-password"), ("next", next)],
                )
                .await;
            assert_eq!(r.status(), 303, "{next}");
            r.headers()["location"].to_str().unwrap().to_owned()
        }
    };
    let good = "/admin/ledger?provider=openai&status=200";
    assert_eq!(login(good).await, good);
    // Few attempts here: the login limiter counts them. The unit test of
    // `safe_next` has the other forms.
    for bad in [
        "https://evil.example/admin",
        "//evil.example/admin",
        "/admin\\evil.example",
    ] {
        assert_eq!(login(bad).await, "/admin", "{bad:?}");
        let (_, html) = a.get(&login_with(bad)).await;
        assert!(!html.contains("name=\"next\""), "{bad}: {html}");
    }
}

fn login_with(next: &str) -> String {
    let url = reqwest::Url::parse_with_params("http://x/admin/login", [("next", next)]).unwrap();
    format!("{}?{}", url.path(), url.query().unwrap())
}

// V1-28
#[tokio::test]
async fn a_bad_query_value_gets_an_error_page() {
    let a = app().await;
    for path in [
        "/admin/ledger?entry=abc",
        "/admin/ledger?limit=abc",
        "/admin/usage?limit=abc",
        "/admin/hooks?limit=abc",
    ] {
        let (status, html) = a.get(path).await;
        assert_eq!(status, 400, "{path}");
        assert!(
            html.contains("<h1>This page address is not valid.</h1>"),
            "{path}: {html}"
        );
        assert!(!html.contains("deserialize"), "{html}");
        let page = path.split('?').next().unwrap();
        assert!(html.contains(&format!("<a href=\"{page}\">")), "{html}");
    }
}

// GH-09: without JavaScript the id picker is a select of (id, text) pairs.
#[test]
fn id_picker_is_a_select_that_submits_the_id() {
    use askama::Template;

    #[derive(Template)]
    #[template(
        source = r#"{% import "picker.html" as picker %}{% call picker::entity_id("k", "key_id", "9", "keys", keys, "No Virtual Key", false) %}"#,
        ext = "html"
    )]
    struct Attach {
        keys: Vec<(i64, String)>,
    }

    let keys = (1..=40).map(|id| (id, format!("key <{id}>"))).collect();
    let html = Attach { keys }.render().unwrap();
    assert!(html.contains("data-kind=\"keys\" data-id-value data-endpoint=\"/admin/search/keys\""));
    assert!(html.contains("<select id=\"k\" name=\"key_id\">"), "{html}");
    assert!(html.contains("<option value=\"\">No Virtual Key</option>"));
    assert!(
        html.contains("<option value=\"9\" selected>key &#60;9&#62;</option>"),
        "{html}"
    );
    assert_eq!(html.matches("<option").count(), 41);
    assert!(html.contains("<noscript>"));
}

/// The picker, field-error and refresh scripts in a real browser. Needs node,
/// playwright-core and Chromium, so it does not run by default.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs node, playwright-core and Chromium"]
async fn browser_scripts() {
    let a = app().await;
    let team = a.team("ops").await;
    for name in ["Alice", "alice", "Bob"] {
        a.user(name, Some(team)).await;
    }
    for n in 0..25 {
        a.team(&format!("team-{n:02}")).await;
    }
    // A Provider, so that Models has its "Add a Model" form.
    let r = a
        .post(
            "/admin/providers",
            &[
                ("name", "mock"),
                ("kind", "openai"),
                ("base_url", "http://127.0.0.1:9"),
                ("api_key", "sk-test-1234"),
            ],
        )
        .await;
    assert_eq!(r.status(), 303);
    // Cards before it, so that the card of `mock` is far down the page.
    for name in ["aaa-1", "aaa-2"] {
        let form = [
            ("name", name),
            ("kind", "openai"),
            ("base_url", "http://127.0.0.1:9"),
            ("api_key", "sk-test-1234"),
        ];
        assert_eq!(a.post("/admin/providers", &form).await.status(), 303);
    }
    // Long lists, so that an edited row is far down the page.
    for n in 0..20 {
        a.user(&format!("zz-{n:02}"), Some(team)).await;
    }
    // A rule set and a Hook for the attach forms.
    for sql in [
        "INSERT INTO guardrail_sets(name,rules) VALUES('shell-set','[]')",
        "INSERT INTO hooks(name,url,pre_request,post_response,event,secret,enabled) VALUES('shell-hook','https://example.invalid/h',1,0,0,'s',0)",
    ] {
        sqlx::query(sql).execute(&a.st.db).await.unwrap();
    }
    let url = a.url.clone();
    let cookie = a.cookie.clone();
    let status = tokio::task::spawn_blocking(move || {
        std::process::Command::new("node")
            .arg(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/tests/audit_shell.browser.cjs"
            ))
            .arg(url)
            .arg(cookie)
            .status()
    })
    .await
    .unwrap()
    .unwrap();
    assert!(status.success());
}

#[tokio::test]
async fn the_search_label_names_what_the_page_searches() {
    let a = app().await;
    for (path, label) in [
        ("/admin/users", "Name search"),
        ("/admin/keys", "Search by label, User or key prefix"),
        ("/admin/mcp/log", "Search server, tool, key or User"),
    ] {
        let (_, html) = a.get(path).await;
        assert!(
            html.contains(&format!("<label for=\"page-search\">{label}</label>")),
            "{path}"
        );
    }
}

// A script that posts an action without a body (no Content-Type) still works
// when every field of the form is optional.
#[tokio::test]
async fn a_post_without_a_body_is_an_empty_form() {
    let a = app().await;
    let id: i64 = sqlx::query_scalar(
        "INSERT INTO guardrail_sets(name,rules) VALUES('bodyless','[]') RETURNING id",
    )
    .fetch_one(&a.st.db)
    .await
    .unwrap();
    let r =
        a.c.post(format!("{}/admin/guardrails/{id}/delete", a.url))
            .header("cookie", &a.cookie)
            .header("origin", &a.url)
            .send()
            .await
            .unwrap();
    assert_eq!(r.status(), 303, "{}", r.text().await.unwrap());
    let left: i64 = sqlx::query_scalar("SELECT count(*) FROM guardrail_sets WHERE id=?")
        .bind(id)
        .fetch_one(&a.st.db)
        .await
        .unwrap();
    assert_eq!(left, 0);

    // A chunked body without a Content-Type is not an empty form.
    let id: i64 = sqlx::query_scalar(
        "INSERT INTO guardrail_sets(name,rules) VALUES('chunked','[]') RETURNING id",
    )
    .fetch_one(&a.st.db)
    .await
    .unwrap();
    let chunks = [Ok::<_, std::io::Error>("expect=other")];
    let r =
        a.c.post(format!("{}/admin/guardrails/{id}/delete", a.url))
            .header("cookie", &a.cookie)
            .header("origin", &a.url)
            .body(reqwest::Body::wrap_stream(futures_util::stream::iter(
                chunks,
            )))
            .send()
            .await
            .unwrap();
    assert_eq!(r.status(), 415);
    let left: i64 = sqlx::query_scalar("SELECT count(*) FROM guardrail_sets WHERE id=?")
        .bind(id)
        .fetch_one(&a.st.db)
        .await
        .unwrap();
    assert_eq!(left, 1);
}
