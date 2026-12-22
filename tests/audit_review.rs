//! Regressions from the code review of the shell, entity and Ledger changes.

use std::{future::IntoFuture, time::Duration};

use futures_util::StreamExt;
use tokomotive::{catalog::Quote, config::Config, db, state::AppState, usage::Usage};

const CHANGED: &str = "This Model changed in another tab. Reload the page and try again.";

struct App {
    dir: tempfile::TempDir,
    st: AppState,
    url: String,
    c: reqwest::Client,
    cookie: String,
}

fn config(dir: &tempfile::TempDir) -> Config {
    let mut cfg: Config = toml::from_str("").unwrap();
    cfg.server.database = format!("sqlite://{}/db.sqlite", dir.path().display());
    cfg
}

async fn app() -> App {
    let dir = tempfile::tempdir().unwrap();
    let st = tokomotive::init(&config(&dir), None).await.unwrap();
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", l.local_addr().unwrap());
    tokio::spawn(axum::serve(l, tokomotive::router(st.clone())).into_future());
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
    let cookie = r
        .headers()
        .get_all("set-cookie")
        .iter()
        .map(|h| h.to_str().unwrap())
        .find(|h| h.starts_with("tokomotive_session="))
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_owned();
    let a = App {
        dir,
        st,
        url,
        c,
        cookie,
    };
    a.ok(
        "/admin/providers",
        &[
            ("name", "p"),
            ("kind", "openai"),
            ("base_url", "http://127.0.0.1:9"),
            ("api_key", "upstream-key"),
        ],
    )
    .await;
    a.ok("/admin/users", &[("name", "ada")]).await;
    a
}

struct Answer {
    status: u16,
    location: String,
    body: String,
}

impl App {
    async fn page(&self, path: &str) -> String {
        let r = self
            .c
            .get(format!("{}{path}", self.url))
            .header("cookie", &self.cookie)
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 200, "{path}");
        r.text().await.unwrap().replace("&#38;", "&")
    }
    async fn get(&self, path: &str) -> reqwest::Response {
        self.c
            .get(format!("{}{path}", self.url))
            .header("cookie", &self.cookie)
            .send()
            .await
            .unwrap()
    }
    async fn send(&self, path: &str, form: &[(&str, &str)], from: Option<&str>) -> Answer {
        let mut req = self
            .c
            .post(format!("{}{path}", self.url))
            .header("cookie", &self.cookie)
            .header("hx-request", "true")
            .form(form);
        if let Some(from) = from {
            req = req.header("referer", format!("{}{from}", self.url));
        }
        let r = req.send().await.unwrap();
        let location = ["hx-redirect", "location"]
            .iter()
            .find_map(|h| r.headers().get(*h))
            .map(|v| v.to_str().unwrap().to_owned())
            .unwrap_or_default();
        Answer {
            status: r.status().as_u16(),
            location,
            body: r.text().await.unwrap(),
        }
    }
    async fn ok(&self, path: &str, form: &[(&str, &str)]) -> Answer {
        let r = self.send(path, form, None).await;
        assert!(r.status < 400, "{path}: {} {}", r.status, r.body);
        r
    }
    async fn refused(&self, path: &str, form: &[(&str, &str)], field: &str, message: &str) {
        let r = self.send(path, form, None).await;
        assert_eq!(r.status, 400, "{path}: {}", r.body);
        assert!(r.body.contains(message), "{message}: {}", r.body);
        if !field.is_empty() {
            assert!(
                r.body.contains(&format!("data-field=\"{field}\"")),
                "{field}: {}",
                r.body
            );
        }
    }
    async fn number(&self, sql: &str) -> i64 {
        sqlx::query_scalar(sql)
            .fetch_one(&self.st.db)
            .await
            .unwrap()
    }
    async fn model(&self, name: &str) -> i64 {
        self.ok(
            "/admin/models",
            &[
                ("name", name),
                ("provider", "p"),
                ("input", "1"),
                ("output", "2"),
            ],
        )
        .await;
        self.number(&format!("SELECT id FROM models WHERE name='{name}'"))
            .await
    }
    async fn route(&self, name: &str, model: &str, fallbacks: &str) {
        self.ok(
            "/admin/routes",
            &[
                ("name", name),
                ("strategy", "priority"),
                ("deployment_provider", "p"),
                ("deployment_model", model),
                ("deployment_weight", "1"),
                ("fallbacks", fallbacks),
            ],
        )
        .await;
    }
    async fn key(&self, label: &str, extra: &[(&str, &str)]) -> i64 {
        let mut form = vec![("user_name", "ada"), ("label", label)];
        form.extend_from_slice(extra);
        self.ok("/admin/keys", &form).await;
        self.number("SELECT MAX(id) FROM virtual_keys").await
    }
    async fn entry(&self, model: &str) -> db::NewEntry {
        db::NewEntry {
            route_rule: None,
            cache_hit: false,
            semantic_cache_hit: false,
            semantic_cache_embed: false,
            ts_ms: db::now_ms(),
            user_id: self.number("SELECT id FROM users WHERE name='ada'").await,
            key_id: self.number("SELECT MAX(id) FROM virtual_keys").await,
            team_id: None,
            provider: "p".into(),
            subscription: false,
            endpoint: "chat_completions".into(),
            requested_model: Some(model.into()),
            model: Some(model.into()),
            status: 200,
            streamed: false,
            usage: Usage {
                input: 12,
                output: 7,
                ..Default::default()
            },
            reported_cost_micros: None,
            quote: Quote::default(),
            estimated: false,
            latency_ms: 42,
            ttft_ms: None,
            client_aborted: false,
            provider_key: None,
            attempts: 1,
            session_affinity: None,
        }
    }
    /// An entry that was priced before the Model was deleted.
    async fn entry_of_a_deleted_model(&self) -> db::NewEntry {
        self.key("k", &[]).await;
        let id = self.model("gone").await;
        let mut e = self.entry("gone").await;
        e.quote = self.st.catalog().quote(Some("gone"), None, &e.usage);
        e.quote.price_card_id = e.quote.cost_card_id;
        assert_eq!(e.quote.model_id, Some(id));
        assert!(e.quote.cost_micros > 0 && e.quote.cost_card_id.is_some());
        self.ok(&format!("/admin/models/{id}/delete"), &[]).await;
        e
    }
    async fn stored(&self, e: &db::NewEntry) {
        let n = self
            .number(&format!(
                "SELECT COUNT(*) FROM ledger WHERE model_id IS NULL AND cost_card_id IS NULL \
                 AND price_card_id IS NULL AND model='gone' AND cost_micros={} AND price_micros={} AND unpriced=0",
                e.quote.cost_micros, e.quote.price_micros
            ))
            .await;
        assert_eq!(n, 1);
    }
}

// RV1-1
#[tokio::test]
async fn an_entry_of_a_deleted_model_is_written_without_the_references() {
    let a = app().await;
    let e = a.entry_of_a_deleted_model().await;
    let id = db::insert_entry(&a.st.db, &e).await.unwrap();
    assert!(id.is_some(), "the entry went to the spool");
    a.stored(&e).await;
}

// RV1-1
#[tokio::test]
async fn startup_replays_a_spooled_entry_of_a_deleted_model() {
    let a = app().await;
    let e = a.entry_of_a_deleted_model().await;
    let spool = a.dir.path().join("ledger-spool.jsonl");
    let line = serde_json::json!({"write_key": "spooled-before-delete", "entry": e});
    std::fs::write(&spool, format!("{line}\n")).unwrap();
    tokomotive::init(&config(&a.dir), None)
        .await
        .expect("startup drains the spool");
    a.stored(&e).await;
}

// RV1-2
#[tokio::test]
async fn a_route_fallback_keeps_its_model() {
    let a = app().await;
    let id = a.model("backup").await;
    a.route("r", "other", "backup").await;
    a.refused(
        &format!("/admin/models/{id}/delete"),
        &[],
        "",
        "Route r uses this Model as a Fallback.",
    )
    .await;
    let update = format!("/admin/models/{id}");
    a.refused(
        &update,
        &[("name", "spare"), ("provider", "p")],
        "name",
        "Route r uses the Fallback backup.",
    )
    .await;
    a.ok(
        &update,
        &[("name", "spare"), ("provider", "p"), ("aliases", "backup")],
    )
    .await;
}

// RV1-2
#[tokio::test]
async fn a_fallback_that_names_a_route_does_not_hold_the_model() {
    let a = app().await;
    let id = a.model("backup").await;
    a.route("backup", "other", "").await;
    a.route("r", "other", "backup").await;
    a.ok(&format!("/admin/models/{id}/delete"), &[]).await;
}

// RV1-3
#[tokio::test]
async fn a_stale_model_form_changes_nothing() {
    let a = app().await;
    let id = a.model("new").await;
    let team = {
        a.ok("/admin/teams", &[("name", "research")]).await;
        a.number("SELECT id FROM teams").await.to_string()
    };
    let cards = a.number("SELECT COUNT(*) FROM cards").await;
    let forms: [(&str, Vec<(&str, &str)>); 6] = [
        ("", vec![("name", "renamed"), ("provider", "p")]),
        ("/models-dev", vec![("cost_pinned", "on")]),
        ("/delete", vec![]),
        ("/cost", vec![("input", "3"), ("output", "4")]),
        ("/price", vec![("mode", "default")]),
        (
            "/team-price",
            vec![
                ("mode", "markup"),
                ("markup_percent", "5"),
                ("team_id", &team),
            ],
        ),
    ];
    for (suffix, mut form) in forms {
        // The row is gone.
        a.refused(&format!("/admin/models/999{suffix}"), &form, "", CHANGED)
            .await;
        // The id now holds another Model.
        form.push(("expect", "old"));
        a.refused(&format!("/admin/models/{id}{suffix}"), &form, "", CHANGED)
            .await;
    }
    assert_eq!(a.number("SELECT COUNT(*) FROM cards").await, cards);
    assert_eq!(
        a.number("SELECT COUNT(*) FROM models WHERE name='new'")
            .await,
        1
    );
    a.ok(
        &format!("/admin/models/{id}/cost"),
        &[("expect", "new"), ("input", "3"), ("output", "4")],
    )
    .await;
    a.ok(&format!("/admin/models/{id}/delete"), &[("expect", "new")])
        .await;
}

// RV1-4
#[tokio::test]
async fn a_rename_keeps_dated_deployment_names_on_the_same_model() {
    let a = app().await;
    let id = a.model("x-long-special").await;
    a.model("x-long").await;
    a.route("r", "x-long-special-2025", "").await;
    a.refused(
        &format!("/admin/models/{id}"),
        &[("name", "x"), ("provider", "p")],
        "name",
        "Route r uses the name x-long-special-2025.",
    )
    .await;
}

// RV1-4
#[tokio::test]
async fn a_rename_keeps_dated_allowlist_names_on_the_same_model() {
    let a = app().await;
    let id = a.model("x-long-special").await;
    a.model("x-long").await;
    a.key("ci", &[("allowed_models", "x-long-special-2025")])
        .await;
    a.refused(
        &format!("/admin/models/{id}"),
        &[("name", "x"), ("provider", "p")],
        "name",
        "Virtual Key ci allows the name x-long-special-2025.",
    )
    .await;
}

// RV1-6
#[tokio::test]
async fn live_ledger_matches_the_catalog_model_of_an_entry() {
    let a = app().await;
    a.key("k", &[]).await;
    a.model("m").await;
    let mut live = a.get("/admin/ledger/live?model=m").await.bytes_stream();
    let mut e = a.entry("m-2025").await;
    e.quote = a.st.catalog().quote(Some("m-2025"), None, &e.usage);
    let id = db::insert_entry(&a.st.db, &e).await.unwrap().unwrap();
    let frame = tokio::time::timeout(Duration::from_secs(5), live.next())
        .await
        .expect("a live row")
        .unwrap()
        .unwrap();
    let frame = String::from_utf8_lossy(&frame);
    assert!(frame.contains(&format!("id=\"e{id}\"")), "{frame}");
}

// RV1-7
#[tokio::test]
async fn usage_row_links_keep_the_model_filter() {
    let a = app().await;
    a.key("k", &[]).await;
    db::insert_entry(&a.st.db, &a.entry("m").await)
        .await
        .unwrap()
        .unwrap();
    for (group, name) in [("user", "ada"), ("provider", "p")] {
        let html = a.page(&format!("/admin/usage?group={group}&model=m")).await;
        let link = html
            .split("href=\"/admin/ledger?")
            .filter_map(|s| s.split('"').next())
            .find(|s| s.starts_with(&format!("{group}={name}&")))
            .expect("row link");
        assert!(link.contains("model=m"), "{link}");
    }
}

// RV1-9
#[tokio::test]
async fn a_removal_that_empties_a_page_goes_to_the_first_page() {
    let a = app().await;
    for i in 0..51 {
        a.key(&format!("k{i}"), &[]).await;
    }
    let last = a.number("SELECT MAX(id) FROM virtual_keys").await;
    let cursor = a
        .number("SELECT id FROM virtual_keys ORDER BY id LIMIT 1 OFFSET 49")
        .await;
    let r = a
        .send(
            &format!("/admin/keys/{last}/revoke"),
            &[],
            Some(&format!("/admin/keys?after={cursor}")),
        )
        .await;
    assert_eq!(r.location, "/admin/keys");

    for i in 0..51 {
        a.ok("/admin/teams", &[("name", &format!("team-{i}"))])
            .await;
    }
    let last = a.number("SELECT MAX(id) FROM teams").await;
    let cursor = a
        .number("SELECT id FROM teams ORDER BY id LIMIT 1 OFFSET 49")
        .await;
    let r = a
        .send(
            &format!("/admin/teams/{last}/delete"),
            &[],
            Some(&format!("/admin/teams?after={cursor}")),
        )
        .await;
    assert_eq!(r.location, "/admin/teams");
}

// RV1-9
#[tokio::test]
async fn a_removal_that_leaves_rows_stays_on_the_page() {
    let a = app().await;
    let first = a.key("first", &[]).await;
    let second = a.key("second", &[]).await;
    a.key("third", &[]).await;
    let from = format!("/admin/keys?after={first}");
    let r = a
        .send(&format!("/admin/keys/{second}/revoke"), &[], Some(&from))
        .await;
    assert_eq!(r.location, from);
}

// RV1-10
#[tokio::test]
async fn an_invalid_ledger_filter_is_reported() {
    let a = app().await;
    for (query, message) in [
        ("status=invalid", "The Status filter must be a number"),
        ("provider_key=abc", "The Provider Key filter must be"),
        ("provider_key=0", "The Provider Key filter must be"),
        ("has_retries=maybe", "The Retries filter must be"),
    ] {
        let r = a.get(&format!("/admin/ledger.csv?{query}")).await;
        assert_eq!(r.status(), 400, "{query}");
        let body = r.text().await.unwrap();
        assert!(body.contains(message), "{query}: {body}");
        let html = a.page(&format!("/admin/ledger?{query}")).await;
        assert!(html.contains(message), "{query}");
    }
}

// RV1-11
#[tokio::test]
async fn a_rename_to_a_route_name_does_not_move_key_access_to_the_route() {
    let a = app().await;
    let id = a.model("old").await;
    a.key("ci", &[("allowed_models", "old")]).await;
    a.route("other", "elsewhere", "").await;
    a.refused(
        &format!("/admin/models/{id}"),
        &[("name", "other"), ("provider", "p")],
        "name",
        "A Route named other exists.",
    )
    .await;
    let allowed: String = sqlx::query_scalar("SELECT allowed_models FROM virtual_keys")
        .fetch_one(&a.st.db)
        .await
        .unwrap();
    assert_eq!(allowed, "[\"old\"]");
}

// RV1-12
#[tokio::test]
async fn a_sync_takes_the_tier_rates_that_models_dev_supplies() {
    use tokomotive::{models_dev, pricing::CardRates};
    let db = db::connect("sqlite::memory:").await.unwrap();
    sqlx::query("INSERT INTO providers(name,kind,base_url,keys_json) VALUES('test','\"openai\"','https://example.org/v1','[]')")
        .execute(&db)
        .await
        .unwrap();
    let id = db::create_model(&db, "m", "test", &[]).await.unwrap();
    let local = models_dev::cost_card(&serde_json::json!({"input":1,"output":1}), false).unwrap();
    db::add_cost_card(&db, id, &local).await.unwrap();
    let data = serde_json::json!({"test": {"id":"test", "name":"Test", "api":"https://example.org/v1", "models": {
        "m": {"id":"m", "name":"Model", "limit":{}, "cost":{"input":2,"output":6,
            "context_over_200k":{"cache_read":2},
            "tiers":[{"cache_write":5,"tier":{"type":"context","size":500000}}]}}
    }}});
    models_dev::import(&db, &serde_json::to_vec(&data).unwrap(), None)
        .await
        .unwrap();
    let spec: String = sqlx::query_scalar("SELECT spec FROM cards ORDER BY id DESC LIMIT 1")
        .fetch_one(&db)
        .await
        .unwrap();
    let card: CardRates = serde_json::from_str(&spec).unwrap();
    assert_eq!(card.base.cache_read, 0);
    assert_eq!(card.tiers[0].rates.cache_read, 2_000_000);
    assert_eq!(card.tiers[1].rates.cache_write_5m, 5_000_000);
    assert_eq!(card.tiers[1].rates.cache_write_1h, 5_000_000);
}

// Every form that changes an existing Model sends the rendered name.
#[tokio::test]
async fn model_forms_send_the_rendered_name() {
    let a = app().await;
    let id = a.model("guarded").await;
    let html = a.page(&format!("/admin/models/{id}")).await;
    let forms = html.matches("<form").count();
    let guarded = html
        .matches(r#"<input type="hidden" name="expect" value="guarded">"#)
        .count();
    // The header has one more form: Log out.
    assert!(forms >= 2, "{forms}");
    assert_eq!(guarded, forms - 1, "{forms} forms, {guarded} guarded");
}
