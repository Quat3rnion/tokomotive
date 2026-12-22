//! Dashboard audit: MCP servers, MCP tool call log, Audit log and disabled
//! Guardrail rule sets.
use axum::{Json, response::IntoResponse, routing::post};
use base64::Engine as _;
use serde_json::{Value, json};
use tokomotive::{config::Config, state::AppState};

const SESSION: &str = "tokomotive_session=audit-session";

struct App {
    _dir: tempfile::TempDir,
    st: AppState,
    url: String,
    mcp: String,
    c: reqwest::Client,
}

struct Reply {
    status: u16,
    /// The error fragment.
    body: String,
    /// HX-Redirect of a save.
    to: String,
    /// The flash message of a save.
    flash: String,
}

async fn upstream(Json(v): Json<Value>) -> axum::response::Response {
    let result = match v["method"].as_str().unwrap_or("") {
        "initialize" => {
            json!({"protocolVersion":"2025-06-18","capabilities":{"tools":{}},"serverInfo":{"name":"mock","version":"1"}})
        }
        "tools/list" => json!({"tools":[{"name":"echo","inputSchema":{"type":"object"}}]}),
        _ => return axum::http::StatusCode::ACCEPTED.into_response(),
    };
    Json(json!({"jsonrpc":"2.0","id":v["id"],"result":result})).into_response()
}

async fn serve(router: axum::Router) -> std::net::SocketAddr {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    addr
}

async fn app() -> App {
    let dir = tempfile::tempdir().unwrap();
    let mcp_addr = serve(axum::Router::new().route("/mcp", post(upstream))).await;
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
        mcp: format!("http://{mcp_addr}/mcp"),
        c: reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap(),
    }
}

impl App {
    /// An htmx POST: errors come back as a message, saves as HX-Redirect.
    async fn post(&self, path: &str, form: &[(&str, &str)]) -> Reply {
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
        let header = |name: &str| {
            r.headers()
                .get(name)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .to_owned()
        };
        let to = header("hx-redirect");
        let flash = header("set-cookie")
            .split(';')
            .next()
            .and_then(|c| c.strip_prefix("tokomotive_flash="))
            .map(|v| {
                String::from_utf8(
                    base64::engine::general_purpose::URL_SAFE_NO_PAD
                        .decode(v)
                        .unwrap(),
                )
                .unwrap()
            })
            .unwrap_or_default();
        Reply {
            status,
            body: r.text().await.unwrap(),
            to,
            flash,
        }
    }
    async fn get_as(&self, cookie: &str, path: &str) -> (u16, String) {
        let r = self
            .c
            .get(format!("{}{path}", self.url))
            .header("cookie", cookie)
            .send()
            .await
            .unwrap();
        (r.status().as_u16(), r.text().await.unwrap())
    }
    async fn get(&self, path: &str) -> String {
        let (status, body) = self.get_as(SESSION, path).await;
        assert_eq!(status, 200, "{path}: {body}");
        body
    }
    async fn viewer(&self) -> &'static str {
        self.exec("INSERT INTO admin_accounts(username,password_hash,role) SELECT 'reader',password_hash,'viewer' FROM admin_accounts LIMIT 1").await;
        let account = tokomotive::admin::by_username(&self.st.db, "reader")
            .await
            .unwrap()
            .unwrap();
        tokomotive::admin::create_session(&self.st.db, "viewer-token", 1, &account)
            .await
            .unwrap();
        "tokomotive_session=viewer-token"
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
    async fn text(&self, sql: &str) -> String {
        sqlx::query_scalar(sql)
            .fetch_one(&self.st.db)
            .await
            .unwrap()
    }
    async fn server(&self, name: &str) -> i64 {
        sqlx::query("INSERT INTO mcp_servers(name,url,allow_private,enabled) VALUES(?,?,1,1)")
            .bind(name)
            .bind(&self.mcp)
            .execute(&self.st.db)
            .await
            .unwrap()
            .last_insert_rowid()
    }
    /// The last audit entry: target id, before and after.
    async fn last_audit(&self) -> (String, String, String) {
        sqlx::query_as(
            "SELECT target_id,before_json,after_json FROM admin_audit ORDER BY id DESC LIMIT 1",
        )
        .fetch_one(&self.st.db)
        .await
        .unwrap()
    }
    async fn call(&self, server: &str, tool: &str) {
        sqlx::query("INSERT INTO mcp_calls(ts_ms,key_id,user_id,server,tool,status,latency_ms,error_class) SELECT 0,k.id,k.user_id,?,?,'ok',1,'' FROM virtual_keys k LIMIT 1")
            .bind(server)
            .bind(tool)
            .execute(&self.st.db)
            .await
            .unwrap();
    }
    async fn entry(&self, time: &str, account: &str) {
        sqlx::query("INSERT INTO admin_audit(time,account,action,target_type,target_id,summary,before_json,after_json) VALUES(unixepoch(?),?,'POST /admin/teams','teams','1','HTTP 303. Public fields changed.','null','{}')")
            .bind(time)
            .bind(account)
            .execute(&self.st.db)
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn deleting_a_server_removes_its_grants_and_says_who_loses_access() {
    let a = app().await;
    let id = a.server("alpha").await;
    a.server("beta").await;
    a.exec("UPDATE virtual_keys SET mcp_allow='[\"alpha/*\",\"beta/x\",\"alpha/echo\"]'")
        .await;
    a.exec("INSERT INTO teams(name,mcp_allow,created_at) VALUES('ops','[\"alpha/*\"]',0)")
        .await;
    let page = a.get("/admin/mcp").await;
    assert!(
        page.contains(
            "Delete MCP server alpha? 1 Virtual Key and 1 Team lose access to its tools."
        ),
        "{page}"
    );
    let r = a
        .post(&format!("/admin/mcp/{id}/delete"), &[("expect", "alpha")])
        .await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert!(r.flash.contains("alpha"), "{}", r.flash);
    assert_eq!(
        a.text("SELECT mcp_allow FROM virtual_keys LIMIT 1").await,
        "[\"beta/x\"]"
    );
    assert_eq!(a.text("SELECT mcp_allow FROM teams").await, "[]");
}

#[tokio::test]
async fn renaming_a_server_moves_its_grants() {
    let a = app().await;
    let id = a.server("alpha").await;
    a.exec("UPDATE virtual_keys SET mcp_allow='[\"alpha/*\",\"alphabet/x\",\"alpha/echo\"]'")
        .await;
    a.exec("INSERT INTO teams(name,mcp_allow,created_at) VALUES('ops','[\"alpha/*\"]',0)")
        .await;
    let form = |name: &'static str| {
        [
            ("expect", "alpha"),
            ("name", name),
            ("url", a.mcp.as_str()),
            ("auth", "none"),
            ("allow_private", "on"),
        ]
    };
    let r = a.post(&format!("/admin/mcp/{id}"), &form("alpha")).await;
    assert!(!r.flash.contains("access grants"), "{}", r.flash);
    let r = a.post(&format!("/admin/mcp/{id}"), &form("gamma")).await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert!(
        r.flash
            .contains("Access grants of 1 Virtual Key and 1 Team now use the new name."),
        "{}",
        r.flash
    );
    assert_eq!(
        a.text("SELECT mcp_allow FROM virtual_keys LIMIT 1").await,
        "[\"gamma/*\",\"alphabet/x\",\"gamma/echo\"]"
    );
    assert_eq!(a.text("SELECT mcp_allow FROM teams").await, "[\"gamma/*\"]");
}

#[tokio::test]
async fn stale_server_forms_are_rejected() {
    let a = app().await;
    let id = a.server("alpha").await;
    let page = a.get("/admin/mcp").await;
    assert_eq!(page.matches("name=\"expect\" value=\"alpha\"").count(), 3);
    // Another tab deletes alpha; SQLite gives the id to the next server.
    a.exec("DELETE FROM mcp_servers").await;
    assert_eq!(a.server("beta").await, id);
    let update = [
        ("expect", "alpha"),
        ("name", "alpha"),
        ("url", a.mcp.as_str()),
        ("auth", "none"),
        ("allow_private", "on"),
    ];
    for (path, form) in [
        (format!("/admin/mcp/{id}"), &update[..]),
        (format!("/admin/mcp/{id}/delete"), &update[..1]),
        (format!("/admin/mcp/{id}/test"), &update[..1]),
        ("/admin/mcp/99/delete".into(), &update[..1]),
    ] {
        let r = a.post(&path, form).await;
        assert_eq!(r.status, 400, "{path}");
        assert!(r.body.contains("changed in another tab"), "{}", r.body);
    }
    assert_eq!(a.text("SELECT name FROM mcp_servers").await, "beta");
}

#[tokio::test]
async fn audit_describes_mcp_server_access_and_retention_changes() {
    let a = app().await;
    let r = a
        .post(
            "/admin/mcp",
            &[
                ("name", "alpha"),
                ("url", a.mcp.as_str()),
                ("auth", "bearer"),
                ("secret", "private-secret"),
                ("allow_private", "on"),
                ("enabled", "on"),
            ],
        )
        .await;
    assert_eq!(r.status, 200, "{}", r.body);
    let id = a.count("SELECT id FROM mcp_servers").await;
    let (target, before, after) = a.last_audit().await;
    assert_eq!(target, id.to_string());
    assert_ne!(before, after);
    assert!(after.contains("\"name\":\"alpha\""), "{after}");
    assert!(after.contains("\"tools\":0"), "{after}");
    assert!(!after.contains("127.0.0.1") && !after.contains("private-secret"));
    let secret = a.text("SELECT secret FROM mcp_servers").await;
    assert!(!after.contains(&secret));
    let key = a.count("SELECT id FROM virtual_keys LIMIT 1").await;
    a.post(&format!("/admin/keys/{key}/mcp"), &[("mcp_all", "on")])
        .await;
    let (_, before, after) = a.last_audit().await;
    assert!(before.contains("\"mcp_all\":0") && after.contains("\"mcp_all\":1"));
    a.post("/admin/mcp/retention", &[("days", "7"), ("max_rows", "9")])
        .await;
    let (_, before, after) = a.last_audit().await;
    assert_ne!(before, after);
    assert!(after.contains("mcp_retention_days"), "{after}");
}

#[tokio::test]
async fn audit_records_capture_cache_and_rule_changes() {
    let a = app().await;
    let key = a.count("SELECT id FROM virtual_keys LIMIT 1").await;
    for path in [
        "/admin/routes/chat/capture".to_string(),
        format!("/admin/keys/{key}/capture"),
    ] {
        assert_eq!(a.post(&path, &[("enabled", "on")]).await.status, 200);
        let (_, before, after) = a.last_audit().await;
        assert!(before.contains("\"capture_bodies\":0"), "{path}: {before}");
        assert!(after.contains("\"capture_bodies\":1"), "{path}: {after}");
    }
    // Stored cache settings and rules appear; match values do not.
    a.exec("UPDATE routes SET config_json=json_set(config_json,'$.cache',json('{\"enabled\":true,\"ttl_secs\":77}')), rules='[{\"id\":\"r1\",\"name\":\"night\",\"enabled\":true,\"conditions\":{\"header_name\":\"x-team\",\"header_value\":\"hidden-match\"},\"action\":{\"type\":\"reject\",\"message\":\"hidden-message\"}}]'")
        .await;
    a.post("/admin/routes/chat/capture", &[]).await;
    let (_, _, after) = a.last_audit().await;
    for text in ["\"ttl_secs\":77", "\"night\"", "\"r1\"", "reject"] {
        assert!(after.contains(text), "{text}: {after}");
    }
    assert!(!after.contains("hidden-"), "{after}");
}

#[tokio::test]
async fn audit_log_pages_by_keyset() {
    let a = app().await;
    for name in ["one", "two", "three"] {
        a.entry("2026-01-01 00:00:00", name).await;
    }
    let first = a.get("/admin/audit?limit=2").await;
    assert!(first.contains(">three<") && first.contains(">two<"));
    let next = first
        .split("rel=\"next\"")
        .next()
        .unwrap()
        .rsplit("href=\"")
        .next()
        .unwrap()
        .split('"')
        .next()
        .unwrap()
        .replace("&#38;", "&")
        .replace("&amp;", "&");
    assert!(next.contains("after="), "{next}");
    a.entry("2026-01-01 00:00:00", "four").await;
    let second = a.get(&next).await;
    assert!(second.contains(">one<"), "{second}");
    assert!(!second.contains(">two<"), "a row repeats: {second}");
}

#[tokio::test]
async fn audit_until_includes_the_whole_minute() {
    let a = app().await;
    a.entry("2026-01-01 14:30:59", "inside").await;
    a.entry("2026-01-01 14:31:00", "outside").await;
    let page = a.get("/admin/audit?until=2026-01-01T14:30").await;
    assert!(
        page.contains(">inside<") && !page.contains(">outside<"),
        "{page}"
    );
}

#[tokio::test]
async fn audit_filters_can_be_cleared_and_say_what_is_wrong() {
    let a = app().await;
    let empty = a.get("/admin/audit").await;
    assert!(empty.contains("No audit entries yet."), "{empty}");
    assert!(!empty.contains("Clear filters"));
    let none = a.get("/admin/audit?account=nobody").await;
    assert!(none.contains("No audit entries match these filters."));
    assert!(none.contains("Clear filters"));
    for (query, name) in [
        ("since=bad", "From (UTC)"),
        ("until=bad", "Until (UTC)"),
        ("before=abc", "before"),
        ("limit=abc", "Page size"),
    ] {
        let (status, body) = a.get_as(SESSION, &format!("/admin/audit?{query}")).await;
        assert_eq!(status, 400, "{query}");
        assert!(body.contains("The filter was not applied"), "{body}");
        assert!(body.contains(name), "{query}: {body}");
        assert!(!body.contains("invalid digit"), "{body}");
    }
}

#[tokio::test]
async fn audit_entries_show_changed_fields_and_link_to_filters() {
    let a = app().await;
    a.exec("INSERT INTO admin_audit(account,action,target_type,target_id,summary,before_json,after_json) VALUES('chief','POST /admin/teams/{id}','teams','7','HTTP 303. Public fields changed.','{\"teams\":[{\"id\":7,\"name\":\"old-name\"}]}','{\"teams\":[{\"id\":7,\"name\":\"new-name\"}]}')").await;
    let page = a.get("/admin/audit").await;
    assert!(
        page.contains("teams 7 name: &#34;old-name&#34; -&#62; &#34;new-name&#34;"),
        "{page}"
    );
    assert!(page.contains("{\n  &#34;teams&#34;"), "pretty JSON: {page}");
    assert!(
        page.contains("href=\"/admin/audit?account=chief\""),
        "{page}"
    );
    assert!(page.contains("href=\"/admin/audit?target=teams%2F7\""));
    let by_target = a.get("/admin/audit?target=teams/7").await;
    assert!(by_target.contains("teams / 7"));
    for label in ["Today", "Last 7 days", "Last 30 days"] {
        assert!(page.contains(&format!(">{label}</a>")), "{label}");
    }
    a.exec("UPDATE admin_audit SET after_json=before_json")
        .await;
    let same = a.get("/admin/audit").await;
    assert!(!same.contains("<h3>Before</h3>"), "{same}");
}

#[tokio::test]
async fn tool_search_ranks_exact_names_first() {
    let a = app().await;
    a.server("alpha").await;
    let mut tools: Vec<Value> = (0..25)
        .map(|i| json!({"name":format!("x-echo-{i}")}))
        .collect();
    tools.push(json!({"name":"echo-more"}));
    tools.push(json!({"name":"echo"}));
    sqlx::query("UPDATE mcp_servers SET tools_json=?")
        .bind(Value::Array(tools).to_string())
        .execute(&a.st.db)
        .await
        .unwrap();
    let hits: Value = serde_json::from_str(&a.get("/admin/mcp/search?q=echo").await).unwrap();
    assert_eq!(hits[0]["name"], "alpha/echo");
    assert_eq!(hits[1]["name"], "alpha/echo-more");
    assert_eq!(hits.as_array().unwrap().len(), 20);
}

#[tokio::test]
async fn viewers_read_mcp_settings_without_controls() {
    let a = app().await;
    a.server("alpha").await;
    a.exec("UPDATE mcp_servers SET header_name='X-Seen'").await;
    let viewer = a.viewer().await;
    let (_, page) = a.get_as(viewer, "/admin/mcp").await;
    for text in [
        "Add an MCP server",
        "Add a server",
        "data-toggle=\"edit-mcp",
        "#retention",
        "Run a connection test",
    ] {
        assert!(!page.contains(text), "{text}: {page}");
    }
    assert!(page.contains("X-Seen") && page.contains("Private network access"));
    let (_, log) = a.get_as(viewer, "/admin/mcp/log").await;
    assert!(!log.contains("<summary>Log retention"), "{log}");
    assert!(
        log.contains("<dd>30</dd>") && log.contains("<dd>100000</dd>"),
        "{log}"
    );
}

#[tokio::test]
async fn call_log_search_matches_key_and_user_and_links_cells() {
    let a = app().await;
    let empty = a.get("/admin/mcp/log").await;
    assert!(empty.contains("No MCP tool calls."));
    a.exec("UPDATE virtual_keys SET label='nightly-evals'")
        .await;
    a.call("alpha", "echo").await;
    for q in ["nightly", "alice", "echo"] {
        let page = a.get(&format!("/admin/mcp/log?q={q}")).await;
        assert!(page.contains(">echo</a>"), "{q}: {page}");
    }
    let page = a.get("/admin/mcp/log").await;
    for href in [
        "/admin/mcp/log?q=alpha",
        "/admin/mcp/log?q=echo",
        "/admin/keys?q=nightly-evals",
        "/admin/users?q=alice",
    ] {
        assert!(page.contains(&format!("href=\"{href}\"")), "{href}: {page}");
    }
    let none = a.get("/admin/mcp/log?q=zzz").await;
    assert!(none.contains("No MCP tool calls match"), "{none}");
    assert!(none.contains("Clear search"));
}

#[tokio::test]
async fn access_saves_return_to_the_row_and_name_it() {
    let a = app().await;
    a.exec("UPDATE virtual_keys SET label='nightly'").await;
    let key = a.count("SELECT id FROM virtual_keys LIMIT 1").await;
    let team = a
        .exec("INSERT INTO teams(name,created_at) VALUES('ops',0)")
        .await;
    let r = a.post(&format!("/admin/keys/{key}/mcp"), &[]).await;
    assert_eq!(r.to, format!("/admin/keys#k{key}"));
    assert_eq!(r.flash, "MCP access of Virtual Key nightly saved.");
    let r = a.post(&format!("/admin/teams/{team}/mcp"), &[]).await;
    assert_eq!(r.to, format!("/admin/teams#t{team}"));
    assert_eq!(r.flash, "MCP access of Team ops saved.");
}

#[tokio::test]
async fn server_and_retention_saves_and_errors_stay_in_view() {
    let a = app().await;
    let form = |header: &'static str| {
        [
            ("name", "alpha"),
            ("url", "https://tools.example/mcp"),
            ("auth", "header"),
            ("credential_header", header),
            ("secret", "s"),
        ]
    };
    let r = a.post("/admin/mcp", &form("")).await;
    assert_eq!(r.status, 400);
    assert!(
        r.body.contains("data-field=\"credential_header\""),
        "{}",
        r.body
    );
    let r = a.post("/admin/mcp", &form("X-Token")).await;
    let id = a.count("SELECT id FROM mcp_servers").await;
    assert_eq!(r.to, format!("/admin/mcp#mcp-{id}"));
    assert!(r.flash.contains("alpha"), "{}", r.flash);
    let r = a.post("/admin/mcp", &form("X-Token")).await;
    assert!(r.body.contains("data-field=\"name\""), "{}", r.body);
    let r = a
        .post("/admin/mcp/retention", &[("days", "7"), ("max_rows", "9")])
        .await;
    assert_eq!(r.to, "/admin/mcp/log");
}

#[tokio::test]
async fn connection_test_result_and_tool_list_age_show_next_to_the_server() {
    let a = app().await;
    let id = a.server("alpha").await;
    let r = a
        .post(&format!("/admin/mcp/{id}/test"), &[("expect", "alpha")])
        .await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(r.to, format!("/admin/mcp?tested={id}#mcp-{id}"));
    assert!(r.flash.contains("alpha"), "{}", r.flash);
    let cookie = format!(
        "{SESSION}; tokomotive_flash={}",
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(&r.flash)
    );
    let (_, page) = a.get_as(&cookie, &format!("/admin/mcp?tested={id}")).await;
    let panel = page.split(&format!("id=\"mcp-{id}\"")).nth(1).unwrap();
    assert!(panel.contains("role=\"status\""), "{panel}");
    assert!(panel.contains(&r.flash), "{panel}");
    assert!(
        panel.contains("Fetched ") && panel.contains(" UTC"),
        "{panel}"
    );
    // The gateway address a client uses.
    let gateway = format!("{}/mcp/alpha", a.url);
    assert!(page.contains(&format!("data-copy=\"{gateway}\"")), "{page}");
}

#[tokio::test]
async fn a_disabled_rule_set_does_not_run_or_count() {
    let a = app().await;
    let rules: Vec<Value> = (0..64)
        .map(|i| json!({"name":format!("r{i}"),"kind":{"type":"detector","detector":"email"},"action":"log","direction":"both"}))
        .collect();
    let rules = Value::Array(rules).to_string();
    let save = |id: String, name: String, enabled: bool| {
        let rules = rules.clone();
        let a = &a;
        async move {
            let mut form = vec![
                ("id", id.as_str()),
                ("name", name.as_str()),
                ("max_text_bytes", "1048576"),
                ("rules", rules.as_str()),
                ("enabled", "off"),
            ];
            if enabled {
                form.push(("enabled", "on"));
            }
            a.post("/admin/guardrails", &form).await
        }
    };
    let mut ids = vec![];
    for i in 0..5 {
        assert_eq!(
            save(String::new(), format!("s{i}"), i < 4).await.status,
            200
        );
        let id = a
            .count("SELECT max(id) FROM guardrail_sets")
            .await
            .to_string();
        let r = a
            .post(
                &format!("/admin/guardrails/{id}/attach"),
                &[("route_name", "chat")],
            )
            .await;
        // 4 * 64 = 256 live rules; the disabled fifth set does not count.
        assert_eq!(r.status, 200, "{}", r.body);
        ids.push(id);
    }
    let (_, _, after) = a.last_audit().await;
    assert!(after.contains("guardrail_attachments"), "{after}");
    // Enabling the fifth set would pass the limit.
    let r = save(ids[4].clone(), "s4".into(), true).await;
    assert_eq!(r.status, 400);
    assert!(r.body.contains("256"), "{}", r.body);
    // A disabled set does not run.
    for id in ids.iter().rev() {
        assert_eq!(save(id.clone(), format!("x{id}"), false).await.status, 200);
    }
    let (_, before, after) = a.last_audit().await;
    assert!(before.contains("\"enabled\":1") && after.contains("\"enabled\":0"));
    let engine = tokomotive::guardrails::load(&a.st.db, Some("chat"), None, 0)
        .await
        .unwrap();
    assert!(engine.is_empty());
    let page = a.get("/admin/guardrails").await;
    assert!(
        page.contains("<span class=\"tag\">Disabled</span>"),
        "{page}"
    );
    // A form without the field keeps the stored value.
    let r = a
        .post(
            "/admin/guardrails",
            &[
                ("id", &ids[0]),
                ("name", "kept"),
                ("max_text_bytes", "1048576"),
                ("rules", "[]"),
            ],
        )
        .await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(
        a.count("SELECT enabled FROM guardrail_sets WHERE name='kept'")
            .await,
        0
    );
}
