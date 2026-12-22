//! Ledger page: audit regressions.

use std::{future::IntoFuture, time::Duration};

use futures_util::StreamExt;
use tokomotive::{config::Config, db, state::AppState, usage::Usage};

struct App {
    _dir: tempfile::TempDir,
    st: AppState,
    url: String,
    c: reqwest::Client,
    cookie: String,
}

async fn app() -> App {
    let dir = tempfile::tempdir().unwrap();
    let cfg: Config = toml::from_str(&format!(
        "[server]\ndatabase='sqlite://{}/db'\n[[users]]\nname='alice'\nkeys=['sk-alice']",
        dir.path().display()
    ))
    .unwrap();
    let st = tokomotive::init(&cfg, None).await.unwrap();
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", l.local_addr().unwrap());
    tokio::spawn(axum::serve(l, tokomotive::router(st.clone())).into_future());
    let c = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    let r = c
        .post(format!("{url}/setup"))
        .form(&[("username", "owner"), ("password", "owner-password")])
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 303);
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
    App {
        _dir: dir,
        st,
        url,
        c,
        cookie,
    }
}

impl App {
    async fn get(&self, path: &str) -> reqwest::Response {
        self.c
            .get(format!("{}{path}", self.url))
            .header("cookie", &self.cookie)
            .send()
            .await
            .unwrap()
    }
    async fn page(&self, path: &str) -> String {
        let r = self.get(path).await;
        assert_eq!(r.status(), 200, "{path}");
        r.text().await.unwrap().replace("&#38;", "&")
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
    async fn viewer(&mut self) {
        sqlx::query("INSERT INTO admin_accounts(username,password_hash,role) SELECT 'reader',password_hash,'viewer' FROM admin_accounts LIMIT 1").execute(&self.st.db).await.unwrap();
        let account = tokomotive::admin::by_username(&self.st.db, "reader")
            .await
            .unwrap()
            .unwrap();
        tokomotive::admin::create_session(&self.st.db, "viewer-token", 1, &account)
            .await
            .unwrap();
        self.cookie = "tokomotive_session=viewer-token".into();
    }
    async fn simple(&self) {
        let r = self
            .post("/admin/settings/mode", &[("mode", "simple")])
            .await;
        assert_eq!(r.status(), 303);
    }
    async fn provider(&self, name: &str, base: &str, key: &str) {
        let r = self
            .post(
                "/admin/providers",
                &[
                    ("name", name),
                    ("kind", "openai"),
                    ("base_url", base),
                    ("api_key", key),
                ],
            )
            .await;
        assert_eq!(r.status(), 303, "{}", r.text().await.unwrap());
    }
    async fn insert(&self, e: db::NewEntry) -> i64 {
        db::insert_entry(&self.st.db, &e).await.unwrap().unwrap()
    }
    async fn attempt(&self, id: i64, key: i64, last4: Option<&str>) {
        sqlx::query("INSERT INTO request_attempts(ledger_id,attempt_index,route,deployment,provider,system,provider_key,key_last4,status,error_class,skip_reason,started_ms,latency_ms) VALUES(?,1,'r','d','mock','openai',?,?,200,'','',0,1)")
            .bind(id)
            .bind(key)
            .bind(last4)
            .execute(&self.st.db)
            .await
            .unwrap();
    }
}

fn entry() -> db::NewEntry {
    db::NewEntry {
        route_rule: None,
        cache_hit: false,
        semantic_cache_hit: false,
        semantic_cache_embed: false,
        ts_ms: db::now_ms(),
        user_id: 1,
        key_id: 1,
        team_id: None,
        provider: "mock".into(),
        subscription: false,
        endpoint: "chat_completions".into(),
        requested_model: Some("route".into()),
        model: Some("model".into()),
        status: 200,
        streamed: false,
        usage: Usage {
            input: 12,
            output: 7,
            ..Default::default()
        },
        reported_cost_micros: None,
        quote: tokomotive::catalog::Quote {
            cost_micros: 123_456,
            price_micros: 1_234_567,
            ..Default::default()
        },
        estimated: false,
        latency_ms: 42,
        ttft_ms: None,
        client_aborted: false,
        provider_key: None,
        attempts: 1,
        session_affinity: None,
    }
}

fn unpriced(model: &str) -> db::NewEntry {
    let mut e = entry();
    e.model = Some(model.into());
    e.requested_model = Some(model.into());
    e.quote = tokomotive::catalog::Quote {
        unpriced: true,
        ..Default::default()
    };
    e
}

/// The part of `html` from `start` to the next `end`.
fn part<'a>(html: &'a str, start: &str, end: &str) -> &'a str {
    let from = html
        .find(start)
        .unwrap_or_else(|| panic!("{start}: {html}"));
    let rest = &html[from..];
    &rest[..rest.find(end).map_or(rest.len(), |i| i + end.len())]
}

#[tokio::test]
async fn reprice_says_that_it_prices_all_entries_and_asks_first() {
    let a = app().await;
    a.insert(unpriced("gpt-missing")).await;
    let html = a.page("/admin/ledger?filter=unpriced&user=alice").await;
    let panel = part(&html, "aria-labelledby=\"reprice-h\"", "</section>");
    assert!(
        panel.contains(">Price all Unpriced Entries</button>"),
        "{panel}"
    );
    assert!(panel.contains("data-confirm="), "{panel}");
    assert!(panel.contains("Filters do not apply"), "{panel}");
}

#[tokio::test]
async fn unpriced_models_are_checked_against_the_current_catalog() {
    let a = app().await;
    a.provider("mock", "http://127.0.0.1:9", "sk-mock-000000000000")
        .await;
    a.insert(unpriced("gpt-missing")).await;
    a.insert(unpriced("gpt-ready")).await;
    let r = a
        .post(
            "/admin/models",
            &[
                ("name", "gpt-ready"),
                ("provider", "mock"),
                ("input", "1"),
                ("output", "2"),
            ],
        )
        .await;
    assert_eq!(r.status(), 303);
    let html = a.page("/admin/ledger?filter=unpriced").await;
    assert!(
        html.contains("Models with no Cost Card: gpt-missing."),
        "{html}"
    );
    assert!(html.contains("Models ready to price: gpt-ready."), "{html}");
}

#[tokio::test]
async fn viewers_get_only_the_list_of_unpriced_models() {
    let mut a = app().await;
    a.insert(unpriced("gpt-missing")).await;
    a.viewer().await;
    let html = a.page("/admin/ledger?filter=unpriced").await;
    assert!(
        html.contains("Models with no Cost Card: gpt-missing."),
        "{html}"
    );
    for hidden in [
        "Price all",
        "/admin/reprice",
        "Add each Model",
        "then price",
    ] {
        assert!(!html.contains(hidden), "{hidden}: {html}");
    }
}

#[tokio::test]
async fn provider_key_filter_matches_entries_without_attempt_records() {
    let a = app().await;
    let mut e = entry();
    e.provider_key = Some(0);
    let without = a.insert(e.clone()).await;
    // Attempt records win over the recorded final key.
    let with = a.insert(e).await;
    a.attempt(with, 1, None).await;
    let html = a.page("/admin/ledger?provider_key=1").await;
    assert!(html.contains(&format!("id=\"e{without}\"")), "{html}");
    assert!(!html.contains(&format!("id=\"e{with}\"")), "{html}");

    let mut s = a
        .get("/admin/ledger/live?provider_key=1")
        .await
        .bytes_stream();
    let mut e = entry();
    e.provider_key = Some(0);
    let live = a.insert(e).await;
    let f = frame(&mut s).await;
    assert!(f.contains(&format!("id=\"e{live}\"")), "{f}");
}

#[tokio::test]
async fn migration_makes_batch_provider_keys_zero_based() {
    let a = app().await;
    let mut e = entry();
    e.provider_key = Some(1);
    e.endpoint = "batch".into();
    let batch = a.insert(e.clone()).await;
    e.endpoint = "chat_completions".into();
    let ordinary = a.insert(e).await;
    let sql = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/migrations/0044_batch_provider_key.sql"
    ))
    .unwrap();
    sqlx::raw_sql(&sql).execute(&a.st.db).await.unwrap();
    for (id, want) in [(batch, 0_i64), (ordinary, 1)] {
        let got: i64 = sqlx::query_scalar("SELECT provider_key FROM ledger WHERE id=?")
            .bind(id)
            .fetch_one(&a.st.db)
            .await
            .unwrap();
        assert_eq!(got, want);
    }
}

#[tokio::test]
async fn provider_key_label_comes_from_the_recorded_attempt() {
    let a = app().await;
    a.provider("mock", "http://127.0.0.1:9", "sk-current-0000-wxyz")
        .await;
    let mut e = entry();
    e.provider_key = Some(0);
    let deleted = a.insert(e.clone()).await;
    a.attempt(deleted, 0, Some("abcd")).await;
    let unknown = a.insert(e.clone()).await;
    let current = a.insert(e).await;
    a.attempt(current, 0, Some("wxyz")).await;
    let html = a.page("/admin/ledger").await;
    let key = |id: i64| {
        let details = part(&html, &format!("<tr id=\"d{id}\""), "</tr>").to_owned();
        part(&details, "<dt>Provider Key</dt>", "</dd>").to_owned()
    };
    assert!(key(deleted).contains("Key 1 (...abcd)"), "{}", key(deleted));
    assert!(!key(deleted).contains("wxyz"));
    assert!(key(unknown).ends_with("<dd>Key 1</dd>"), "{}", key(unknown));
    assert!(key(current).contains("****wxyz"), "{}", key(current));
}

#[tokio::test]
async fn timeline_link_keeps_the_filters_and_the_timeline_closes() {
    let a = app().await;
    let id = a.insert(entry()).await;
    let html = a.page("/admin/ledger?provider=mock&limit=5").await;
    assert!(
        html.contains(&format!(
            "href=\"/admin/ledger?provider=mock&limit=5&entry={id}#trace\""
        )),
        "{html}"
    );
    // The entry is not in the list: the head still says which one it is.
    let html = a
        .page(&format!(
            "/admin/ledger?provider=mock&limit=5&before={id}&entry={id}"
        ))
        .await;
    let trace = part(&html, "id=\"trace\"", "</section>");
    assert!(
        trace.contains("alice") && trace.contains("model") && trace.contains("UTC"),
        "{trace}"
    );
    assert!(
        trace.contains(&format!(
            "href=\"/admin/ledger?provider=mock&limit=5&before={id}\">Close timeline</a>"
        )),
        "{trace}"
    );

    let mut s = a
        .get("/admin/ledger/live?provider=mock&limit=5")
        .await
        .bytes_stream();
    let live = a.insert(entry()).await;
    let f = frame(&mut s).await.replace("&#38;", "&");
    assert!(
        f.contains(&format!(
            "href=\"/admin/ledger?provider=mock&limit=5&entry={live}#trace\""
        )),
        "{f}"
    );
}

#[tokio::test]
async fn filters_keep_a_custom_limit() {
    let a = app().await;
    a.insert(entry()).await;
    let html = a.page("/admin/ledger?limit=7&provider=mock").await;
    let form = part(&html, "aria-label=\"Filter the Ledger\"", "</form>");
    assert!(
        form.contains("<input type=\"hidden\" name=\"limit\" value=\"7\">"),
        "{form}"
    );
    assert!(
        form.contains("href=\"/admin/ledger?limit=7\">Clear filters</a>"),
        "{form}"
    );
}

#[tokio::test]
async fn empty_states_say_if_filters_are_the_reason() {
    let a = app().await;
    let html = a.page("/admin/ledger").await;
    assert!(html.contains("No Ledger Entries yet."), "{html}");
    assert!(!html.contains("Clear filters"));
    let html = a.page("/admin/ledger?provider=none").await;
    let empty = part(&html, "class=\"empty\"", "</td>");
    assert!(
        empty.contains("No Ledger Entries match these filters."),
        "{empty}"
    );
    assert!(
        empty.contains("href=\"/admin/ledger\">Clear filters</a>"),
        "{empty}"
    );
}

#[tokio::test]
async fn quick_ranges_set_the_dates_and_keep_the_other_filters() {
    let a = app().await;
    let html = a.page("/admin/ledger?provider=mock").await;
    let now = chrono::Utc::now().date_naive();
    for (label, days) in [("Today", 0), ("7 days", 6), ("30 days", 29)] {
        let from = now - chrono::Days::new(days);
        let link = format!("href=\"/admin/ledger?provider=mock&from={from}&to={now}\">{label}</a>");
        assert!(html.contains(&link), "{link}: {html}");
    }
}

#[tokio::test]
async fn cells_link_to_the_filtered_ledger_and_ids_can_be_copied() {
    let a = app().await;
    let id = a.insert(entry()).await;
    sqlx::query("INSERT INTO hook_calls(request_id,hook,stage,outcome,ms,status,ts_ms,ledger_id) VALUES('req-123','h','pre','allowed',1,200,0,?)")
        .bind(id)
        .execute(&a.st.db)
        .await
        .unwrap();
    let html = a.page("/admin/ledger?status=200").await;
    for (key, value) in [("user", "alice"), ("model", "model"), ("provider", "mock")] {
        let link = format!("href=\"/admin/ledger?status=200&{key}={value}\"");
        assert!(html.contains(&link), "{link}: {html}");
    }
    assert!(html.contains(&format!("data-copy=\"{id}\"")), "{html}");
    assert!(html.contains("data-copy=\"req-123\""), "{html}");
    assert!(
        html.contains("<span class=\"trunc\" title=\"model\">"),
        "{html}"
    );
}

#[tokio::test]
async fn older_pages_do_not_offer_live() {
    let a = app().await;
    a.insert(entry()).await;
    for query in ["before=99", "after=0"] {
        let html = a
            .page(&format!("/admin/ledger?provider=mock&{query}"))
            .await;
        assert!(!html.contains("id=\"ledger-live\""), "{html}");
        assert!(html.contains("Live works on the first page."), "{html}");
        assert!(
            html.contains("href=\"/admin/ledger?provider=mock\">Go to the first page</a>"),
            "{html}"
        );
    }
    let html = a.page("/admin/ledger").await;
    assert!(
        html.contains("<div class=\"toolbar\" aria-label=\"Live Ledger controls\">"),
        "{html}"
    );
}

#[tokio::test]
async fn csv_export_has_the_filtered_rows_with_exact_amounts() {
    let mut a = app().await;
    let mut e = entry();
    e.ts_ms = 1_767_225_600_000;
    e.model = Some("=cmd,\"x\"".into());
    let id = a.insert(e).await;
    let mut other = entry();
    other.provider = "other".into();
    a.insert(other).await;
    let page = a
        .page("/admin/ledger?provider=mock&limit=1&before=99")
        .await;
    assert!(
        page.contains("href=\"/admin/ledger.csv?provider=mock\">Export CSV</a>"),
        "{page}"
    );
    assert!(page.contains("at most 10,000"), "{page}");

    a.viewer().await;
    let r = a
        .get("/admin/ledger.csv?provider=mock&limit=1&before=1")
        .await;
    assert_eq!(r.status(), 200);
    assert_eq!(r.headers()["content-type"], "text/csv; charset=utf-8");
    assert!(
        r.headers()["content-disposition"]
            .to_str()
            .unwrap()
            .contains("ledger.csv")
    );
    let csv = r.text().await.unwrap();
    let lines: Vec<&str> = csv.lines().collect();
    assert_eq!(
        lines[0],
        "Entry,Time (UTC),User,Virtual Key,Model,Provider,Status,Flags,Tokens in,Tokens out,Price (USD),Cost (USD),Latency (ms)"
    );
    assert_eq!(lines.len(), 2, "{csv}");
    assert!(
        lines[1].starts_with(&format!("{id},2026-01-01 00:00:00,alice,")),
        "{csv}"
    );
    assert!(lines[1].contains(",\"'=cmd,\"\"x\"\"\",mock,200,"), "{csv}");
    assert!(lines[1].ends_with(",12,7,1.234567,0.123456,42"), "{csv}");
}

#[tokio::test]
async fn csv_export_stops_at_ten_thousand_rows_and_hides_money_in_simple_mode() {
    let a = app().await;
    a.insert(entry()).await;
    sqlx::query("WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<10005) INSERT INTO ledger(ts_ms,user_id,key_id,provider,endpoint,status,streamed,input,output,cache_read,cache_write_5m,cache_write_1h,cost_micros,price_micros,unpriced,estimated,latency_ms,client_aborted) SELECT 0,1,1,'mock','other',200,0,0,0,0,0,0,0,0,0,0,0,0 FROM n")
        .execute(&a.st.db)
        .await
        .unwrap();
    a.simple().await;
    let csv = a.page("/admin/ledger.csv").await;
    assert_eq!(csv.lines().count(), 10_001);
    assert_eq!(
        csv.lines().next().unwrap(),
        "Entry,Time (UTC),User,Virtual Key,Model,Provider,Status,Flags,Tokens in,Tokens out,Latency (ms)"
    );
    assert!(!csv.contains("1.234567") && !csv.contains("USD"));
}

async fn frame(
    s: &mut (impl futures_util::Stream<Item = Result<bytes::Bytes, reqwest::Error>> + Unpin),
) -> String {
    tokio::time::timeout(Duration::from_secs(3), async {
        let mut text = String::new();
        loop {
            text.push_str(std::str::from_utf8(&s.next().await.unwrap().unwrap()).unwrap());
            if text.contains("\n\n") {
                return text;
            }
        }
    })
    .await
    .expect("SSE frame")
}

#[tokio::test]
async fn live_rows_are_sent_again_when_the_late_flags_are_written() {
    use axum::{Json, Router, routing::post};
    use serde_json::json;
    let a = app().await;
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream = format!("http://{}", l.local_addr().unwrap());
    tokio::spawn(axum::serve(l, Router::new().route("/v1/chat/completions", post(|| async { Json(json!({"model":"mock-model","choices":[],"usage":{"prompt_tokens":12,"completion_tokens":7}})) }))).into_future());
    a.provider("mock", &upstream, "s3cr").await;
    sqlx::query("UPDATE virtual_keys SET capture_bodies=1")
        .execute(&a.st.db)
        .await
        .unwrap();
    let mut s = a.get("/admin/ledger/live").await.bytes_stream();
    let r =
        a.c.post(format!("{}/v1/chat/completions", a.url))
            .bearer_auth("sk-alice")
            .json(&json!({"model":"mock/mock-model","messages":[]}))
            .send()
            .await
            .unwrap();
    assert_eq!(r.status(), 200);
    let mut text = String::new();
    while !text.contains("event: update") {
        text.push_str(&frame(&mut s).await);
    }
    let (first, update) = text.split_once("event: update").unwrap();
    assert!(
        first.contains("event: ledger") && !first.contains(">captured<"),
        "{first}"
    );
    assert!(
        update.contains("id=\"e1\"") && update.contains(">captured<"),
        "{update}"
    );
}
