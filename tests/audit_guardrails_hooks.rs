//! Dashboard audit: Guardrails and Hooks (GH-01 to GH-20).
use axum::{Json, extract::State, routing::post};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};
use tokomotive::{
    config::Config,
    guardrails::{Action, Direction, Engine, Kind, Rule, RuleSet},
    state::AppState,
};

const SESSION: &str = "tokomotive_session=audit-session";

#[derive(Default)]
struct Mock {
    calls: Mutex<Vec<Value>>,
    delay_ms: Mutex<u64>,
}
struct App {
    _dir: tempfile::TempDir,
    st: AppState,
    url: String,
    hook: String,
    mock: Arc<Mock>,
    c: reqwest::Client,
}

async fn webhook(State(m): State<Arc<Mock>>, Json(v): Json<Value>) -> Json<Value> {
    m.calls.lock().unwrap().push(v);
    let delay = *m.delay_ms.lock().unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(delay)).await;
    Json(json!({"decision":"continue"}))
}

async fn serve(router: axum::Router) -> std::net::SocketAddr {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    addr
}

async fn app() -> App {
    let dir = tempfile::tempdir().unwrap();
    let mock = Arc::new(Mock::default());
    let mock_addr = serve(
        axum::Router::new()
            .route("/hook", post(webhook))
            .with_state(mock.clone()),
    )
    .await;
    let mut cfg: Config = toml::from_str(
        "[server]\nmode='simple'\nadmin_password='password123'\n[[providers]]\nname='p'\nkind='openai'\nbase_url='http://127.0.0.1:9'\napi_key='test'\n[[models]]\nname='m'\nprovider='p'\ncost={input=1,output=2}\n[[routes]]\nname='chat'\ndeployments=[{provider='p',model='m'}]\n[[users]]\nname='alice'\nkeys=['sk-alice']",
    )
    .unwrap();
    cfg.server.database = format!("sqlite://{}/db.sqlite", dir.path().display());
    let st = tokomotive::init(&cfg, None).await.unwrap();
    tokomotive::db::create_session(&st.db, "audit-session", 1)
        .await
        .unwrap();
    let addr = serve(tokomotive::router(st.clone())).await;
    App {
        _dir: dir,
        st,
        url: format!("http://{addr}"),
        hook: format!("http://{mock_addr}/hook"),
        mock,
        c: reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap(),
    }
}

fn rules_json(prefix: &str, n: usize) -> String {
    let rules: Vec<Value> = (0..n)
        .map(|i| json!({"name":format!("{prefix}{i}"),"kind":{"type":"detector","detector":"email"},"action":"log","direction":"both"}))
        .collect();
    Value::Array(rules).to_string()
}

impl App {
    /// An htmx POST: errors come back as a message, saves as HX-Redirect.
    async fn post(&self, path: &str, form: &[(&str, &str)]) -> (u16, String) {
        let r = self
            .c
            .post(format!("{}{path}", self.url))
            .header("cookie", SESSION)
            .header("origin", &self.url)
            .header("hx-request", "true")
            .form(form)
            .send()
            .await
            .unwrap();
        let status = r.status().as_u16();
        let to = r
            .headers()
            .get("hx-redirect")
            .map(|v| v.to_str().unwrap().to_owned());
        let body = r.text().await.unwrap();
        (status, to.unwrap_or(body))
    }
    async fn get(&self, path: &str) -> String {
        let r = self
            .c
            .get(format!("{}{path}", self.url))
            .header("cookie", SESSION)
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 200, "{path}");
        r.text().await.unwrap()
    }
    async fn exec(&self, sql: &str) -> i64 {
        sqlx::query(sql)
            .execute(&self.st.db)
            .await
            .unwrap()
            .last_insert_rowid()
    }
    async fn count(&self, sql: &str) -> i64 {
        sqlx::query_scalar(sql)
            .fetch_one(&self.st.db)
            .await
            .unwrap()
    }
    async fn set(&self, name: &str, rules: &str) -> i64 {
        sqlx::query("INSERT INTO guardrail_sets(name,rules) VALUES(?,?)")
            .bind(name)
            .bind(rules)
            .execute(&self.st.db)
            .await
            .unwrap()
            .last_insert_rowid()
    }
    async fn hook_row(&self, name: &str, url: &str) -> i64 {
        sqlx::query("INSERT INTO hooks(name,url,pre_request,post_response,event,allow_private,fail_closed,secret) VALUES(?,?,1,1,1,1,1,?)")
            .bind(name)
            .bind(url)
            .bind(self.st.secret_key.encrypt("s").unwrap())
            .execute(&self.st.db)
            .await
            .unwrap()
            .last_insert_rowid()
    }
    async fn save_set(&self, id: Option<i64>, name: &str, rules: &str) -> (u16, String) {
        let id = id.map(|i| i.to_string()).unwrap_or_default();
        self.post(
            "/admin/guardrails",
            &[
                ("id", &id),
                ("name", name),
                ("max_text_bytes", "1048576"),
                ("hook_url", ""),
                ("rules", rules),
            ],
        )
        .await
    }
}

#[tokio::test]
async fn combined_rule_limit_is_enforced_on_attach_and_save() {
    let a = app().await;
    let attach = |id: i64| format!("/admin/guardrails/{id}/attach");
    let mut ids = vec![];
    for (i, n) in [64, 64, 64, 63].into_iter().enumerate() {
        let id = a
            .set(&format!("s{i}"), &rules_json(&format!("s{i}-"), n))
            .await;
        assert_eq!(a.post(&attach(id), &[("route_name", "chat")]).await.0, 200);
        ids.push(id);
    }
    let key = a
        .count("SELECT id FROM virtual_keys LIMIT 1")
        .await
        .to_string();
    let one = a.set("one", &rules_json("one-", 1)).await;
    assert_eq!(a.post(&attach(one), &[("key_id", &key)]).await.0, 200);
    let two = a.set("two", &rules_json("two-", 2)).await;
    let (status, body) = a.post(&attach(two), &[("key_id", &key)]).await;
    assert_eq!(status, 400, "{body}");
    assert!(body.contains("256"), "{body}");
    assert_eq!(
        a.count("SELECT count(*) FROM guardrail_attachments").await,
        5
    );
    // 64 + 64 + 64 + 63 + 1 = 256: one more rule in an attached set is refused.
    let (status, body) = a.save_set(Some(ids[3]), "s3", &rules_json("s3-", 64)).await;
    assert_eq!(status, 400, "{body}");
    assert!(body.contains("256"), "{body}");
    assert_eq!(
        a.count("SELECT json_array_length(rules) FROM guardrail_sets WHERE name='s3'")
            .await,
        63
    );
    // A change that does not add rules still saves.
    assert_eq!(
        a.save_set(Some(ids[3]), "s3x", &rules_json("s3-", 63))
            .await
            .0,
        200
    );
}

#[tokio::test]
async fn a_fail_closed_hook_with_a_dead_url_can_be_disabled_but_not_enabled() {
    let a = app().await;
    let url = "https://gone.invalid/hook";
    let id = a.hook_row("dead", url).await.to_string();
    let form = [
        ("id", id.as_str()),
        ("name", "dead"),
        ("expect", "dead"),
        ("url", url),
        ("pre_request", "on"),
        ("fail_closed", "on"),
    ];
    let (status, body) = a.post("/admin/hooks", &form).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(a.count("SELECT enabled FROM hooks").await, 0);
    let mut enable = form.to_vec();
    enable.push(("enabled", "on"));
    assert_eq!(a.post("/admin/hooks", &enable).await.0, 400);
    assert_eq!(a.count("SELECT enabled FROM hooks").await, 0);
}

#[tokio::test]
async fn stale_hook_forms_do_not_touch_a_replacement_hook() {
    let a = app().await;
    let id = a.hook_row("new-hook", &a.hook).await;
    let ids = id.to_string();
    let save = [
        ("id", ids.as_str()),
        ("name", "old-hook"),
        ("expect", "old-hook"),
        ("url", a.hook.as_str()),
        ("pre_request", "on"),
        ("allow_private", "on"),
    ];
    let stale = "This hook changed in another tab. Reload the page and try again.";
    for (path, form) in [
        ("/admin/hooks".to_owned(), &save[..]),
        (
            format!("/admin/hooks/{id}/delete"),
            &[("expect", "old-hook")],
        ),
        (
            format!("/admin/hooks/{id}/rotate"),
            &[("expect", "old-hook")],
        ),
        (
            format!("/admin/hooks/{id}/attach"),
            &[("expect", "old-hook"), ("global", "on")],
        ),
        (
            format!("/admin/hooks/{id}/test"),
            &[("expect", "old-hook"), ("stage", "event")],
        ),
    ] {
        let (status, body) = a.post(&path, form).await;
        assert_eq!(status, 400, "{path}: {body}");
        assert!(body.contains(stale), "{path}: {body}");
    }
    // A missing row is stale too, also without `expect`.
    for (path, form) in [
        ("/admin/hooks/999/delete", &[][..]),
        ("/admin/hooks/999/rotate", &[]),
        ("/admin/hooks/999/attach", &[("global", "on")]),
        ("/admin/hooks/999/test", &[("stage", "event")]),
        ("/admin/hooks/attachments/999/delete", &[]),
    ] {
        let (status, body) = a.post(path, form).await;
        assert_eq!(status, 400, "{path}: {body}");
        assert!(body.contains(stale), "{path}: {body}");
    }
    assert_eq!(
        a.count("SELECT count(*) FROM hooks WHERE name='new-hook' AND secret!=''")
            .await,
        1
    );
    assert_eq!(a.count("SELECT count(*) FROM hook_attachments").await, 0);
    assert!(a.mock.calls.lock().unwrap().is_empty());
    assert!(
        a.get("/admin/hooks")
            .await
            .contains("name=\"expect\" value=\"new-hook\"")
    );
}

#[tokio::test]
async fn stale_rule_set_forms_do_not_touch_a_replacement_set() {
    let a = app().await;
    let id = a.set("new-set", &rules_json("r", 1)).await;
    let ids = id.to_string();
    let stale = "This rule set changed in another tab. Reload the page and try again.";
    let rules = rules_json("x", 1);
    let save = [
        ("id", ids.as_str()),
        ("expect", "old-set"),
        ("name", "old-set"),
        ("max_text_bytes", "1048576"),
        ("hook_url", ""),
        ("rules", rules.as_str()),
    ];
    let expect = format!("expect_{id}");
    for (path, form) in [
        ("/admin/guardrails".to_owned(), &save[..]),
        (
            format!("/admin/guardrails/{id}/delete"),
            &[("expect", "old-set")],
        ),
        (
            format!("/admin/guardrails/{id}/attach"),
            &[("expect", "old-set"), ("route_name", "chat")],
        ),
        (
            "/admin/guardrails/test".to_owned(),
            &[
                ("set_id", ids.as_str()),
                (expect.as_str(), "old-set"),
                ("text", "x"),
                ("direction", "request"),
            ],
        ),
        ("/admin/guardrails/999/delete".to_owned(), &[]),
        (
            "/admin/guardrails/999/attach".to_owned(),
            &[("route_name", "chat")],
        ),
        ("/admin/guardrails/attachments/999/delete".to_owned(), &[]),
    ] {
        let (status, body) = a.post(&path, form).await;
        assert_eq!(status, 400, "{path}: {body}");
        assert!(body.contains(stale), "{path}: {body}");
    }
    let (status, body) = a.save_set(Some(999), "gone", &rules).await;
    assert_eq!(status, 400, "{body}");
    assert!(body.contains(stale), "{body}");
    assert_eq!(
        a.count("SELECT count(*) FROM guardrail_sets WHERE name='new-set'")
            .await,
        1
    );
    assert_eq!(
        a.count("SELECT count(*) FROM guardrail_attachments").await,
        0
    );
    let page = a.get("/admin/guardrails").await;
    assert!(page.contains("name=\"expect\" value=\"new-set\""));
    assert!(page.contains(&format!("name=\"expect_{id}\" value=\"new-set\"")));
}

#[tokio::test]
async fn import_refuses_values_that_the_editor_cannot_keep() {
    let a = app().await;
    for kind in [
        json!({"type":"regex","pattern":"a\nb"}),
        json!({"type":"keywords","words":["two\nlines"]}),
        json!({"type":"keywords","words":[" padded"]}),
        json!({"type":"keywords","words":["padded "]}),
    ] {
        let rules = json!([{"name":"r","kind":kind,"action":"log","direction":"both"}]);
        let (status, body) = a.save_set(None, "imported", &rules.to_string()).await;
        assert_eq!(status, 400, "{rules}: {body}");
        assert!(body.contains("data-field=\"rules\""), "{body}");
        assert!(body.contains("Rule 1"), "{body}");
    }
    assert_eq!(a.count("SELECT count(*) FROM guardrail_sets").await, 0);
}

#[tokio::test]
async fn the_secret_detector_covers_the_whole_pem_block() {
    let engine = |action| {
        Engine::new(vec![RuleSet {
            rules: vec![Rule {
                name: "key".into(),
                kind: Kind::Detector {
                    detector: "secret".into(),
                },
                action,
                direction: Direction::Both,
            }],
            ..Default::default()
        }])
        .unwrap()
    };
    let pem = "-----BEGIN RSA PRIVATE KEY-----\nMIIEowIBAAKCAQEA\nq1w2e3r4\n-----END RSA PRIVATE KEY-----";
    let text = format!("before\n{pem}\nafter");
    let verdict = engine(Action::Redact)
        .inspect(Direction::Request, &text)
        .await;
    assert_eq!(verdict.text, "before\n[REDACTED:key]\nafter");
    let verdict = engine(Action::Block)
        .inspect(Direction::Request, &text)
        .await;
    assert_eq!(verdict.blocked.as_deref(), Some("key"));
    assert_eq!(verdict.matches[0].end - verdict.matches[0].start, pem.len());
    // Without an END line, the header is still found.
    let verdict = engine(Action::Redact)
        .inspect(Direction::Request, "-----BEGIN PRIVATE KEY-----\nMIIE")
        .await;
    assert_eq!(verdict.text, "[REDACTED:key]\nMIIE");
}

#[tokio::test]
async fn inactive_kind_fields_do_not_make_an_empty_row_a_rule() {
    let a = app().await;
    let (status, body) = a
        .post(
            "/admin/guardrails",
            &[
                ("name", "n"),
                ("max_text_bytes", "1048576"),
                ("hook_url", ""),
                ("rule[0][name]", "EMAIL"),
                ("rule[0][kind]", "detector"),
                ("rule[0][detector]", "email"),
                ("rule[0][action]", "log"),
                ("rule[0][direction]", "both"),
                ("rule[1][name]", ""),
                ("rule[1][kind]", "detector"),
                ("rule[1][detector]", ""),
                ("rule[1][pattern]", "left over"),
                ("rule[1][words]", "left over"),
                ("rule[1][action]", "log"),
                ("rule[1][direction]", "both"),
            ],
        )
        .await;
    assert_eq!(status, 200, "{body}");
}

#[tokio::test]
async fn duplicate_attachments_are_refused() {
    let a = app().await;
    let set = a.set("s", &rules_json("r", 1)).await;
    let hook = a.hook_row("h", &a.hook).await;
    let key = a
        .count("SELECT id FROM virtual_keys LIMIT 1")
        .await
        .to_string();
    a.exec("INSERT INTO teams(name,created_at) VALUES('t',0)")
        .await;
    for (path, targets, what) in [
        (
            format!("/admin/guardrails/{set}/attach"),
            vec![
                ("route_name", "chat"),
                ("team_name", "t"),
                ("key_id", &*key),
            ],
            "This rule set is already attached to that target.",
        ),
        (
            format!("/admin/hooks/{hook}/attach"),
            vec![
                ("route_name", "chat"),
                ("team_name", "t"),
                ("key_id", &*key),
                ("global", "on"),
            ],
            "This hook is already attached to that target.",
        ),
    ] {
        for target in targets {
            assert_eq!(a.post(&path, &[target]).await.0, 200, "{path} {target:?}");
            let (status, body) = a.post(&path, &[target]).await;
            assert_eq!(status, 400, "{path} {target:?}: {body}");
            assert!(body.contains(what), "{body}");
        }
    }
}

#[tokio::test]
async fn migrations_remove_duplicate_attachments_and_keep_the_rest() {
    let dir = tempfile::tempdir().unwrap();
    let old = dir.path().join("old");
    std::fs::create_dir(&old).unwrap();
    for entry in std::fs::read_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/migrations")).unwrap() {
        let entry = entry.unwrap();
        if entry.file_name().to_str().unwrap() < "0039" {
            std::fs::copy(entry.path(), old.join(entry.file_name())).unwrap();
        }
    }
    let url = format!("sqlite://{}/db.sqlite", dir.path().display());
    let pool = sqlx::SqlitePool::connect(&format!("{url}?mode=rwc"))
        .await
        .unwrap();
    sqlx::migrate::Migrator::new(old.as_path())
        .await
        .unwrap()
        .run(&pool)
        .await
        .unwrap();
    sqlx::raw_sql(
        "INSERT INTO routes(name,config_json) VALUES('chat','{}');
         INSERT INTO guardrail_sets(id,name) VALUES(1,'s');
         INSERT INTO guardrail_attachments(id,set_id,route) VALUES(3,1,'chat'),(4,1,'chat');
         INSERT INTO hooks(id,name,url,secret) VALUES(1,'h','u','s');
         INSERT INTO hook_attachments(id,hook_id,route,global) VALUES(5,1,'chat',0),(6,1,'chat',0),(7,1,NULL,1),(8,1,NULL,1);",
    )
    .execute(&pool)
    .await
    .unwrap();
    pool.close().await;
    let db = tokomotive::db::connect(&url).await.unwrap();
    for (sql, want) in [
        ("SELECT group_concat(id) FROM guardrail_attachments", "3"),
        ("SELECT group_concat(id) FROM hook_attachments", "5,7"),
    ] {
        let ids: String = sqlx::query_scalar(sql).fetch_one(&db).await.unwrap();
        assert_eq!(ids, want);
    }
}

#[tokio::test]
async fn every_guardrail_attachment_is_listed() {
    let a = app().await;
    let set = a.set("s", &rules_json("r", 1)).await;
    a.exec("WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<1001) INSERT INTO teams(name,created_at) SELECT printf('team-%04d',i),0 FROM n").await;
    a.exec(&format!(
        "INSERT INTO guardrail_attachments(set_id,team_id) SELECT {set},id FROM teams ORDER BY name"
    ))
    .await;
    let page = a.get("/admin/guardrails").await;
    assert!(page.contains("Team: team-1001"));
    assert!(page.contains("<a href=\"/admin/teams\">Team: team-0001</a>"));
}

#[tokio::test]
async fn a_route_with_a_hook_attachment_can_be_renamed() {
    let a = app().await;
    let hook = a.hook_row("h", &a.hook).await;
    assert_eq!(
        a.post(
            &format!("/admin/hooks/{hook}/attach"),
            &[("route_name", "chat")]
        )
        .await
        .0,
        200
    );
    assert!(
        a.get("/admin/hooks")
            .await
            .contains("<a href=\"/admin/routes#r-chat\">Route: chat</a>")
    );
    let (status, body) = a
        .post(
            "/admin/routes/chat",
            &[
                ("name", "talk"),
                ("strategy", "priority"),
                ("deployment_provider", "p"),
                ("deployment_model", "m"),
                ("deployment_weight", "1"),
            ],
        )
        .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(
        a.count("SELECT count(*) FROM hook_attachments WHERE route='talk'")
            .await,
        1
    );
}

#[tokio::test]
async fn hook_timeouts_above_ten_seconds_apply() {
    let a = app().await;
    let hook = a.hook_row("slow", &a.hook).await;
    a.exec("UPDATE hooks SET timeout_ms=15000").await;
    *a.mock.delay_ms.lock().unwrap() = 10_500;
    let (status, body) = a
        .post(&format!("/admin/hooks/{hook}/test"), &[("stage", "event")])
        .await;
    assert_eq!(status, 200);
    assert!(body.contains("accepted the event."), "{body}");
}

#[tokio::test]
async fn signed_samples_have_the_live_data_fields() {
    let a = app().await;
    let hook = a.hook_row("h", &a.hook).await;
    a.exec("UPDATE hooks SET include_bodies=1").await;
    for stage in ["pre_request", "post_response", "event"] {
        let (status, body) = a
            .post(&format!("/admin/hooks/{hook}/test"), &[("stage", stage)])
            .await;
        assert_eq!(status, 200, "{body}");
    }
    let calls = a.mock.calls.lock().unwrap().clone();
    assert!(calls.iter().all(|c| c["data"]["test"] == true));
    let post = &calls[1]["data"];
    assert_eq!(post["request"]["endpoint"], "chat_completions");
    assert!(post["request"]["body"]["messages"].is_array());
    assert_eq!(post["status"], 200);
    let event = &calls[2]["data"];
    assert!(event["ledger_id"].is_i64(), "{event}");
    assert!(event["ledger"]["usage"]["input"].is_number(), "{event}");
    assert!(event["ledger"]["endpoint"].is_string(), "{event}");
    assert!(event["request"]["messages"].is_array(), "{event}");
    assert!(event["response"]["choices"].is_array(), "{event}");
    assert_eq!(event["bodies_omitted_over_cap"], false);
}

#[tokio::test]
async fn the_secret_page_links_to_the_page_that_shows_the_new_hook() {
    let a = app().await;
    for i in 0..50 {
        a.hook_row(&format!("a{i:02}"), &a.hook).await;
    }
    let r =
        a.c.post(format!("{}/admin/hooks", a.url))
            .header("cookie", SESSION)
            .header("origin", &a.url)
            .form(&[
                ("name", "zz-last"),
                ("url", &a.hook),
                ("pre_request", "on"),
                ("allow_private", "on"),
            ])
            .send()
            .await
            .unwrap();
    let html = r.text().await.unwrap();
    let id = a.count("SELECT id FROM hooks WHERE name='zz-last'").await;
    let link = format!("/admin/hooks?created={id}#hook-{id}");
    assert!(html.contains(&format!("href=\"{link}\"")), "{html}");
    let page = a.get(&format!("/admin/hooks?created={id}")).await;
    assert!(page.contains(&format!("id=\"hook-{id}\"")));
    // The pager still moves away from that page.
    assert!(page.contains("page=1\" rel=\"prev\""), "{page}");
}

#[tokio::test]
async fn duplicate_rule_errors_count_the_empty_rows() {
    let a = app().await;
    let mut form = vec![
        ("name", "n"),
        ("max_text_bytes", "1048576"),
        ("hook_url", ""),
        ("rule[0][name]", ""),
        ("rule[0][kind]", "detector"),
    ];
    form.extend([
        ("rule[1][name]", "EMAIL"),
        ("rule[1][kind]", "detector"),
        ("rule[1][detector]", "email"),
        ("rule[1][action]", "log"),
        ("rule[1][direction]", "both"),
        ("rule[2][name]", "EMAIL"),
        ("rule[2][kind]", "detector"),
        ("rule[2][detector]", "email"),
        ("rule[2][action]", "log"),
        ("rule[2][direction]", "both"),
    ]);
    let (status, body) = a.post("/admin/guardrails", &form).await;
    assert_eq!(status, 400);
    assert!(
        body.contains("Rule 3 (EMAIL): Rule 2 has the same name."),
        "{body}"
    );
}

#[tokio::test]
async fn saves_return_to_the_edited_item_and_confirmations_name_it() {
    let a = app().await;
    let set = a.set("s", &rules_json("r", 1)).await;
    let hook = a.hook_row("h", &a.hook).await;
    let h = hook.to_string();
    let at_hook = format!("/admin/hooks#hook-{hook}");
    let at_set = format!("/admin/guardrails#set-{set}");
    let (_, to) = a
        .post(
            "/admin/hooks",
            &[
                ("id", &h),
                ("name", "h"),
                ("url", &a.hook),
                ("event", "on"),
                ("allow_private", "on"),
            ],
        )
        .await;
    assert_eq!(to, at_hook);
    let (_, to) = a
        .post(
            &format!("/admin/hooks/{hook}/attach"),
            &[("route_name", "chat")],
        )
        .await;
    assert_eq!(to, at_hook);
    let (_, to) = a
        .post(
            &format!("/admin/guardrails/{set}/attach"),
            &[("route_name", "chat")],
        )
        .await;
    assert_eq!(to, at_set);
    let page = a.get("/admin/hooks").await;
    for text in [
        "data-confirm=\"Delete the attachment Route: chat of hook h?\"",
        "data-confirm=\"Rotate the signing secret of hook h? Update your receiver after this step.\"",
        "data-confirm=\"Delete hook h and its attachments?\"",
    ] {
        assert!(page.contains(text), "{text}");
    }
    for (path, want) in [
        ("/admin/hooks/attachments", &at_hook),
        ("/admin/guardrails/attachments", &at_set),
    ] {
        let table = if path.contains("hooks") {
            "hook_attachments"
        } else {
            "guardrail_attachments"
        };
        let id = a.count(&format!("SELECT id FROM {table}")).await;
        let (_, to) = a.post(&format!("{path}/{id}/delete"), &[]).await;
        assert_eq!(&to, want);
    }
}

#[tokio::test]
async fn errors_about_one_field_name_it_and_success_messages_name_the_object() {
    let a = app().await;
    let set = a.set("pii", &rules_json("r", 1)).await;
    let hook = a.hook_row("audit", &a.hook).await;
    a.hook_row("other", &a.hook).await;
    let h = hook.to_string();
    let hook_form = |name: &'static str, url: &'static str, timeout: &'static str| {
        vec![
            ("id", h.clone()),
            ("name", name.to_owned()),
            ("url", url.to_owned()),
            ("timeout_ms", timeout.to_owned()),
            ("event", "on".to_owned()),
            ("allow_private", "on".to_owned()),
        ]
    };
    for (form, field) in [
        (hook_form("", "http://127.0.0.1:9", "1"), "name"),
        (hook_form("other", "http://127.0.0.1:9", "1"), "name"),
        (hook_form("audit", "not a url", "1"), "url"),
        (hook_form("audit", "https://gone.invalid", "1"), "url"),
        (hook_form("audit", "http://127.0.0.1:9", "0"), "timeout_ms"),
    ] {
        let mut form: Vec<(&str, &str)> = form.iter().map(|(k, v)| (*k, v.as_str())).collect();
        form.push(("enabled", "on"));
        let (status, body) = a.post("/admin/hooks", &form).await;
        assert_eq!(status, 400, "{body}");
        assert!(body.contains(&format!("data-field=\"{field}\"")), "{body}");
    }
    for (path, form, field) in [
        (
            format!("/admin/hooks/{hook}/attach"),
            ("team_name", "nobody"),
            "team_name",
        ),
        (
            format!("/admin/guardrails/{set}/attach"),
            ("key_id", "999"),
            "key_id",
        ),
        (
            format!("/admin/guardrails/{set}/attach"),
            ("route_name", "nowhere"),
            "route_name",
        ),
    ] {
        let (status, body) = a.post(&path, &[form]).await;
        assert_eq!(status, 400, "{body}");
        assert!(body.contains(&format!("data-field=\"{field}\"")), "{body}");
    }
    for (path, form, message) in [
        (
            format!("/admin/guardrails/{set}/attach"),
            vec![("route_name", "chat")],
            "Rule set pii attached to Route chat.",
        ),
        (
            format!("/admin/hooks/{hook}/attach"),
            vec![("global", "on")],
            "Hook audit attached to all requests (Global).",
        ),
        (
            format!("/admin/hooks/{hook}/delete"),
            vec![],
            "Hook audit deleted.",
        ),
        (
            format!("/admin/guardrails/{set}/delete"),
            vec![],
            "Guardrail rule set pii deleted.",
        ),
    ] {
        let r =
            a.c.post(format!("{}{path}", a.url))
                .header("cookie", SESSION)
                .header("origin", &a.url)
                .form(&form)
                .send()
                .await
                .unwrap();
        let cookie = r.headers()["set-cookie"].to_str().unwrap();
        let flash = cookie.split(['=', ';']).nth(1).unwrap();
        use base64::Engine as _;
        let flash = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(flash)
            .unwrap();
        assert_eq!(String::from_utf8(flash).unwrap(), message);
    }
}

#[tokio::test]
async fn viewers_can_read_rule_sets_and_hooks() {
    let a = app().await;
    a.set(
        "pii",
        r#"[{"name":"ticket","kind":{"type":"regex","pattern":"PRJ-[0-9]+"},"action":"block","direction":"request"}]"#,
    )
    .await;
    a.hook_row(
        "audit",
        "https://hooks.example.com/secret-path?token=hidden",
    )
    .await;
    a.exec("INSERT INTO admin_accounts(username,password_hash,role) SELECT 'reader',password_hash,'viewer' FROM admin_accounts LIMIT 1").await;
    let account = tokomotive::admin::by_username(&a.st.db, "reader")
        .await
        .unwrap()
        .unwrap();
    tokomotive::admin::create_session(&a.st.db, "viewer-token", 1, &account)
        .await
        .unwrap();
    let get = |path: &'static str| {
        let request =
            a.c.get(format!("{}{path}", a.url))
                .header("cookie", "tokomotive_session=viewer-token");
        async move { request.send().await.unwrap().text().await.unwrap() }
    };
    let page = get("/admin/guardrails").await;
    for text in [
        "ticket",
        "PRJ-[0-9]+",
        "Block the message",
        "Requests only",
        "1048576",
    ] {
        assert!(page.contains(text), "{text}: {page}");
    }
    assert!(!page.contains("Add a rule set") && !page.contains("Test a rule"));
    let page = get("/admin/hooks").await;
    for text in ["https://hooks.example.com", "pre_request", "2000 ms"] {
        assert!(page.contains(text), "{text}: {page}");
    }
    assert!(!page.contains("secret-path") && !page.contains("token=hidden"));
    assert!(!page.contains("Add a hook"));
}

#[tokio::test]
async fn a_repeated_create_says_that_the_hook_exists_and_links_to_it() {
    let a = app().await;
    let id = a.hook_row("audit", &a.hook).await;
    let form = [
        ("name", "audit"),
        ("url", a.hook.as_str()),
        ("event", "on"),
        ("allow_private", "on"),
    ];
    let r =
        a.c.post(format!("{}/admin/hooks", a.url))
            .header("cookie", SESSION)
            .header("origin", &a.url)
            .form(&form)
            .send()
            .await
            .unwrap();
    assert_eq!(r.status(), 400);
    let html = r.text().await.unwrap();
    assert!(
        html.contains("A hook named audit already exists."),
        "{html}"
    );
    assert!(
        html.contains(&format!("href=\"/admin/hooks?created={id}#hook-{id}\"")),
        "{html}"
    );
    let (_, body) = a.post("/admin/hooks", &form).await;
    assert!(body.contains("data-field=\"name\""), "{body}");
    let (_, body) = a
        .post(
            "/admin/hooks",
            &[("name", "x"), ("url", &a.hook), ("event", "on")],
        )
        .await;
    assert!(
        body.contains("Allow private addresses and private HTTP"),
        "{body}"
    );
}

#[tokio::test]
async fn a_new_rule_set_opens_at_its_card_and_an_empty_one_says_so() {
    let a = app().await;
    let r =
        a.c.post(format!("{}/admin/guardrails", a.url))
            .header("cookie", SESSION)
            .header("origin", &a.url)
            .form(&[
                ("name", "empty"),
                ("max_text_bytes", "1048576"),
                ("hook_url", ""),
            ])
            .send()
            .await
            .unwrap();
    let id = a.count("SELECT id FROM guardrail_sets").await;
    assert_eq!(
        r.headers()["location"],
        format!("/admin/guardrails#set-{id}")
    );
    let cookie = r.headers()["set-cookie"].to_str().unwrap();
    use base64::Engine as _;
    let flash = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(cookie.split(['=', ';']).nth(1).unwrap())
        .unwrap();
    assert_eq!(
        String::from_utf8(flash).unwrap(),
        "Guardrail rule set empty added. It has no rules, so it does nothing."
    );
}

#[tokio::test]
async fn a_signed_sample_says_why_it_failed() {
    let a = app().await;
    let good = a.hook_row("good", &a.hook).await;
    let closed = a.hook_row("closed", "http://127.0.0.1:1/hook").await;
    let wrong = a.hook_row("wrong", &format!("{}/admin/login", a.url)).await;
    for (id, tag, sentence) in [
        (
            good,
            "tag good",
            "The receiver answered 200 with a valid decision.",
        ),
        (closed, "tag bad", "No connection."),
        (wrong, "tag bad", "The receiver answered "),
    ] {
        let (status, body) = a
            .post(
                &format!("/admin/hooks/{id}/test"),
                &[("stage", "pre_request")],
            )
            .await;
        assert_eq!(status, 200, "{body}");
        for text in [tag, sentence, "<details>", "outcome"] {
            assert!(body.contains(text), "{text}: {body}");
        }
    }
}

#[tokio::test]
async fn the_hooks_page_gives_an_overview_and_says_that_an_unattached_hook_does_not_run() {
    let a = app().await;
    let id = a.hook_row("audit", &a.hook).await;
    a.exec("UPDATE hooks SET enabled=0").await;
    let page = a.get("/admin/hooks").await;
    for text in [
        "class=\"toc\"",
        &format!("<a href=\"#hook-{id}\">audit</a>"),
        "<span class=\"tag\">Disabled</span>",
        "Not attached. The hook does not run until you attach it.",
        "<div class=\"checks\">",
    ] {
        assert!(page.contains(text), "{text}");
    }
}

// LIMIT-01: a move to a Team must not combine more rules than the Proxy accepts.
#[tokio::test]
async fn a_user_cannot_move_to_a_team_that_exceeds_the_rule_limit() {
    let a = app().await;
    let attach = |id: i64| format!("/admin/guardrails/{id}/attach");
    let key = a
        .count("SELECT id FROM virtual_keys LIMIT 1")
        .await
        .to_string();
    for i in 0..4 {
        let id = a
            .set(&format!("k{i}"), &rules_json(&format!("k{i}-"), 64))
            .await;
        assert_eq!(a.post(&attach(id), &[("key_id", &key)]).await.0, 200);
    }
    a.exec("INSERT INTO teams(name,created_at) VALUES('crowded',0)")
        .await;
    let one = a.set("team-set", &rules_json("t-", 1)).await;
    let (status, body) = a.post(&attach(one), &[("team_name", "crowded")]).await;
    assert_eq!(status, 200, "{body}");
    let user = a.count("SELECT id FROM users WHERE name='alice'").await;
    let (status, body) = a
        .post(
            &format!("/admin/users/{user}"),
            &[
                ("name", "alice"),
                ("team_name", "crowded"),
                ("rendered_mode", "simple"),
            ],
        )
        .await;
    assert_eq!(status, 400, "{body}");
    assert!(body.contains("256"), "{body}");
    assert_eq!(
        a.count("SELECT count(*) FROM users WHERE name='alice' AND team_id IS NULL")
            .await,
        1
    );
}
