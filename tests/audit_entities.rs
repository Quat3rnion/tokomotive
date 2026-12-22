//! Dashboard audit regressions for Users, Teams, Virtual Keys and Models.

use base64::Engine;
use tokomotive::pricing::{CardRates, Rates};
use tokomotive::{config::Config, db, models_dev, state::AppState};

struct App {
    _dir: tempfile::TempDir,
    st: AppState,
    url: String,
    c: reqwest::Client,
    owner: String,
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

/// A dashboard in Full Mode with one Provider `p`.
async fn app() -> App {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg: Config = toml::from_str("").unwrap();
    cfg.server.database = format!("sqlite://{}/db.sqlite", dir.path().display());
    let database = db::connect(&cfg.server.database).await.unwrap();
    db::seed(&database, &cfg).await.unwrap();
    let st = AppState::new(&cfg, database, None).await.unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let router = tokomotive::router(st.clone());
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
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
    let a = App {
        _dir: dir,
        st,
        url,
        c,
        owner,
    };
    a.provider("p").await;
    a
}

/// The status, the body and the redirect target of a response.
struct Answer {
    status: u16,
    body: String,
    location: String,
    flash: String,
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
    async fn send(&self, path: &str, form: &[(&str, &str)], from: Option<&str>) -> Answer {
        let mut req = self
            .c
            .post(format!("{}{path}", self.url))
            .header("cookie", &self.owner)
            .header("hx-request", "true")
            .form(form);
        if let Some(from) = from {
            req = req.header("referer", format!("{}{from}", self.url));
        }
        let r = req.send().await.unwrap();
        let header = |name: &str| {
            r.headers()
                .get(name)
                .map(|v| v.to_str().unwrap().to_owned())
        };
        let status = r.status().as_u16();
        let location = header("hx-redirect")
            .or_else(|| header("location"))
            .unwrap_or_default();
        let flash = r
            .headers()
            .get_all("set-cookie")
            .iter()
            .filter_map(|v| v.to_str().ok())
            .find_map(|v| v.strip_prefix("tokomotive_flash="))
            .map(|v| {
                let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
                    .decode(v.split(';').next().unwrap())
                    .unwrap();
                String::from_utf8(bytes).unwrap()
            })
            .unwrap_or_default();
        Answer {
            status,
            location,
            flash,
            body: r.text().await.unwrap(),
        }
    }
    async fn post(&self, path: &str, form: &[(&str, &str)]) -> Answer {
        self.send(path, form, None).await
    }
    async fn ok(&self, path: &str, form: &[(&str, &str)]) -> Answer {
        let r = self.post(path, form).await;
        assert!(r.status < 400, "{path}: {} {}", r.status, r.body);
        r
    }
    /// A refused save with a message and, when not empty, the named field.
    async fn refused(&self, path: &str, form: &[(&str, &str)], field: &str, message: &str) {
        let r = self.post(path, form).await;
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
    async fn provider(&self, name: &str) {
        self.ok(
            "/admin/providers",
            &[
                ("name", name),
                ("kind", "openai"),
                ("base_url", "http://127.0.0.1:9"),
                ("api_key", "upstream-key"),
            ],
        )
        .await;
    }
    async fn sql(&self, sql: &str) {
        sqlx::query(sql).execute(&self.st.db).await.unwrap();
    }
    async fn text(&self, sql: &str) -> String {
        sqlx::query_scalar(sql)
            .fetch_one(&self.st.db)
            .await
            .unwrap()
    }
    async fn number(&self, sql: &str) -> i64 {
        sqlx::query_scalar(sql)
            .fetch_one(&self.st.db)
            .await
            .unwrap()
    }
    async fn user(&self, name: &str) -> i64 {
        self.ok("/admin/users", &[("name", name)]).await;
        self.number(&format!("SELECT id FROM users WHERE name='{name}'"))
            .await
    }
    async fn team(&self, name: &str) -> i64 {
        self.ok("/admin/teams", &[("name", name)]).await;
        self.number(&format!("SELECT id FROM teams WHERE name='{name}'"))
            .await
    }
    async fn key(&self, user: &str, label: &str, extra: &[(&str, &str)]) -> i64 {
        let mut form = vec![("user_name", user), ("label", label)];
        form.extend_from_slice(extra);
        self.ok("/admin/keys", &form).await;
        self.number("SELECT MAX(id) FROM virtual_keys").await
    }
    async fn model(&self, name: &str, extra: &[(&str, &str)]) -> i64 {
        let mut form = vec![("name", name), ("provider", "p")];
        form.extend_from_slice(extra);
        self.ok("/admin/models", &form).await;
        self.number(&format!("SELECT id FROM models WHERE name='{name}'"))
            .await
    }
    async fn viewer(&self) -> String {
        self.ok(
            "/admin/settings/accounts",
            &[
                ("username", "watch"),
                ("role", "viewer"),
                ("password", "account-password"),
            ],
        )
        .await;
        let r = self
            .c
            .post(format!("{}/admin/login", self.url))
            .header("hx-request", "true")
            .form(&[("username", "watch"), ("password", "account-password")])
            .send()
            .await
            .unwrap();
        session(&r)
    }
}

/// The text of the `<h2>` or element with `id="{id}"` up to its end tag.
fn element<'a>(html: &'a str, id: &str) -> &'a str {
    let start = html.find(&format!("id=\"{id}\"")).expect(id);
    let rest = &html[start..];
    &rest[..rest.find("</h2>").or_else(|| rest.find("</tr>")).unwrap()]
}

// A01, A22
#[tokio::test]
async fn a_key_keeps_its_restriction_to_a_deleted_provider() {
    let a = app().await;
    a.provider("gone").await;
    a.user("alice").await;
    let id = a.key("alice", "k", &[("allowed_providers", "gone")]).await;
    a.sql("DELETE FROM providers WHERE name='gone'").await;
    a.st.reload_settings().await.unwrap();
    let html = a.page("/admin/keys").await;
    assert!(
        html.contains("name=\"allowed_providers\" value=\"gone\" checked"),
        "{html}"
    );
    assert!(html.contains("unavailable"));
    let path = format!("/admin/keys/{id}");
    let stored = format!("SELECT allowed_providers FROM virtual_keys WHERE id={id}");
    a.ok(&path, &[("allowed_providers", "gone")]).await;
    assert_eq!(a.text(&stored).await, "[\"gone\"]");
    a.refused(&path, &[], "allowed_providers", "Choose Providers")
        .await;
    assert_eq!(a.text(&stored).await, "[\"gone\"]");
    a.ok(&path, &[("clear_providers", "on")]).await;
    assert_eq!(a.text(&stored).await, "[]");
}

#[tokio::test]
async fn oauth_providers_are_marked_as_needing_access() {
    let a = app().await;
    a.provider("hf").await;
    a.sql("UPDATE providers SET auth='hugging_face' WHERE name='hf'")
        .await;
    a.user("alice").await;
    let html = a.page("/admin/keys").await;
    assert!(
        html.contains("value=\"hf\"> hf <span class=\"tag info\">needs a check</span>"),
        "{html}"
    );
}

// A03, A25, V4-19
#[tokio::test]
async fn the_users_page_links_keys_by_id_and_names_the_team_filter() {
    let a = app().await;
    let one = a.user("alice").await;
    a.user(&one.to_string()).await;
    a.key("alice", "alices-laptop", &[]).await;
    a.key(&one.to_string(), "other-laptop", &[]).await;
    let users = a.page("/admin/users").await;
    assert!(users.contains(&format!("href=\"/admin/keys?user_id={one}\"")));
    assert!(users.contains("href=\"/admin/ledger?user=alice\""));
    let keys = a.page(&format!("/admin/keys?user_id={one}")).await;
    assert!(keys.contains("alices-laptop") && !keys.contains("other-laptop"));
    // The name parameter is a name, never an ID.
    let keys = a.page(&format!("/admin/keys?user={one}")).await;
    assert!(keys.contains("other-laptop") && !keys.contains("alices-laptop"));

    let team = a.team("research").await;
    let html = a.page(&format!("/admin/users?team={team}")).await;
    assert!(element(&html, "users-h").contains("Users of Team research"));
    assert!(html.contains("Show the Users of all Teams"));
}

// A04
#[tokio::test]
async fn a_form_from_another_mode_is_refused() {
    let a = app().await;
    let user = a.user("alice").await;
    let team = a.team("research").await;
    let key = a.key("alice", "k", &[]).await;
    a.sql("UPDATE users SET budget_micros=5000000, rpm_limit=3")
        .await;
    let simple = ("rendered_mode", "simple");
    for path in [
        format!("/admin/users/{user}"),
        format!("/admin/teams/{team}"),
        format!("/admin/keys/{key}"),
    ] {
        a.refused(&path, &[simple, ("name", "x")], "", "Reload the page")
            .await;
    }
    for path in ["/admin/users", "/admin/teams", "/admin/keys"] {
        a.refused(
            path,
            &[simple, ("name", "x"), ("user_name", "alice")],
            "",
            "Reload the page",
        )
        .await;
    }
    assert_eq!(a.number("SELECT budget_micros FROM users").await, 5000000);
    let html = a.page("/admin/users").await;
    assert!(html.contains("name=\"rendered_mode\" value=\"full\""));
}

// A07, A09, V2-10
#[tokio::test]
async fn huge_markups_and_digitless_rates_are_field_errors() {
    let a = app().await;
    let id = a.model("m", &[("input", "1"), ("output", "2")]).await;
    let team = a.team("research").await.to_string();
    for bad in ["inf", "nan", "1e300", "100000000"] {
        a.refused(
            &format!("/admin/models/{id}/price"),
            &[("mode", "markup"), ("markup_percent", bad)],
            "markup_percent",
            "Markup",
        )
        .await;
        a.refused(
            &format!("/admin/models/{id}/team-price"),
            &[
                ("mode", "markup"),
                ("markup_percent", bad),
                ("team_id", &team),
            ],
            "markup_percent",
            "Markup",
        )
        .await;
        a.refused(
            "/admin/settings/markup",
            &[("default_markup_percent", bad)],
            "default_markup_percent",
            "Markup",
        )
        .await;
    }
    for bad in ["9000000000000", "-", ".", "$", "-."] {
        a.refused(
            &format!("/admin/models/{id}/cost"),
            &[("input", bad), ("output", "2")],
            "input",
            "Input rate",
        )
        .await;
    }
    assert_eq!(a.number("SELECT COUNT(*) FROM cards").await, 1);
}

#[tokio::test]
async fn form_errors_name_their_field() {
    let a = app().await;
    a.user("alice").await;
    a.team("research").await;
    for (path, form, field) in [
        ("/admin/users", vec![("name", "alice")], "name"),
        ("/admin/users", vec![("name", "")], "name"),
        (
            "/admin/users",
            vec![("name", "b"), ("budget_usd", "-1")],
            "budget_usd",
        ),
        (
            "/admin/users",
            vec![("name", "b"), ("tpm_limit", "x")],
            "tpm_limit",
        ),
        (
            "/admin/users",
            vec![("name", "b"), ("team_name", "nope")],
            "team_name",
        ),
        ("/admin/teams", vec![("name", "research")], "name"),
        ("/admin/keys", vec![("user_name", "nope")], "user_name"),
        (
            "/admin/keys",
            vec![("user_name", "alice"), ("allowed_models", "nope")],
            "allowed_models",
        ),
        (
            "/admin/keys",
            vec![("user_name", "alice"), ("expires_at", "x")],
            "expires_at",
        ),
        ("/admin/models", vec![("name", "")], "name"),
        (
            "/admin/models",
            vec![("name", "m"), ("provider", "p"), ("output", "x")],
            "output",
        ),
    ] {
        a.refused(path, &form, field, "").await;
    }
}

// A10, V4-07
#[tokio::test]
async fn saves_return_to_the_same_list() {
    let a = app().await;
    let user = a.user("alice").await;
    let team = a.team("research").await;
    let key = a.key("alice", "k", &[]).await;
    let r = a
        .send(
            &format!("/admin/users/{user}"),
            &[],
            Some("/admin/users?q=ali&after=0"),
        )
        .await;
    assert_eq!(r.location, format!("/admin/users?q=ali&after=0#u{user}"));
    let r = a
        .send(
            &format!("/admin/teams/{team}"),
            &[("name", "research")],
            Some("/admin/teams?q=res"),
        )
        .await;
    assert_eq!(r.location, format!("/admin/teams?q=res#t{team}"));
    let r = a
        .send(
            &format!("/admin/keys/{key}"),
            &[],
            Some(&format!("/admin/keys?user_id={user}")),
        )
        .await;
    assert_eq!(r.location, format!("/admin/keys?user_id={user}#k{key}"));
    let r = a
        .send(
            &format!("/admin/keys/{key}/revoke"),
            &[],
            Some("/admin/keys?q=k"),
        )
        .await;
    assert_eq!(r.location, "/admin/keys?q=k");
    let other = a.team("empty").await;
    let r = a
        .send(
            &format!("/admin/teams/{other}/delete"),
            &[],
            Some("/admin/teams?q=e"),
        )
        .await;
    assert_eq!(r.location, "/admin/teams?q=e");
}

// A11, V4-21
#[tokio::test]
async fn budget_inputs_accept_any_stored_amount() {
    let a = app().await;
    let html = a.page("/admin/users").await;
    assert!(html.contains("name=\"budget_usd\" type=\"number\" min=\"0\" step=\"any\""));
    assert!(html.contains("data-budget-window"));
}

// A13
#[tokio::test]
async fn margin_feedback_includes_service_units() {
    let a = app().await;
    let id = a.model("speech", &[("service_units", "10")]).await;
    let r = a
        .ok(
            &format!("/admin/models/{id}/price"),
            &[("mode", "rates"), ("service_units", "20")],
        )
        .await;
    assert!(!r.flash.contains("no margin"), "{}", r.flash);
    let html = a.page(&format!("/admin/models/{id}")).await;
    assert!(html.contains("Service units 20.00"), "{html}");
    let r = a
        .ok(
            &format!("/admin/models/{id}/price"),
            &[("mode", "rates"), ("service_units", "5")],
        )
        .await;
    assert!(r.flash.contains("lower than the Cost for Service units"));
}

// A14
#[tokio::test]
async fn a_sync_keeps_the_rates_that_models_dev_does_not_supply() {
    let db = db::connect("sqlite::memory:").await.unwrap();
    sqlx::query("INSERT INTO providers(name,kind,base_url,keys_json) VALUES('test','\"openai\"','https://example.org/v1','[]')")
        .execute(&db)
        .await
        .unwrap();
    let id = db::create_model(&db, "m", "test", &[]).await.unwrap();
    let local = CardRates {
        base: Rates {
            input: 1,
            output: 1,
            cache_read: 70,
            image_input: 80,
            image_output: 90,
            service_units: 10_000_000,
            ..Default::default()
        },
        ..Default::default()
    };
    db::add_cost_card(&db, id, &local).await.unwrap();
    let data = serde_json::json!({"test": {"id":"test", "name":"Test", "api":"https://example.org/v1", "models": {
        "m": {"id":"m", "name":"Model", "limit":{}, "cost":{"input":2,"output":6}}
    }}});
    models_dev::import(&db, &serde_json::to_vec(&data).unwrap(), None)
        .await
        .unwrap();
    let spec: String = sqlx::query_scalar("SELECT spec FROM cards ORDER BY id DESC LIMIT 1")
        .fetch_one(&db)
        .await
        .unwrap();
    let card: CardRates = serde_json::from_str(&spec).unwrap();
    assert_eq!((card.base.input, card.base.output), (2_000_000, 6_000_000));
    assert_eq!(
        (
            card.base.cache_read,
            card.base.image_input,
            card.base.image_output,
            card.base.service_units
        ),
        (70, 80, 90, 10_000_000)
    );
}

// A15, V2-16
#[tokio::test]
async fn a_model_name_can_be_corrected_and_has_no_comma() {
    let a = app().await;
    a.refused(
        "/admin/models",
        &[("name", "alpha,beta"), ("provider", "p")],
        "name",
        "comma",
    )
    .await;
    let id = a.model("typo", &[]).await;
    a.model("taken", &[]).await;
    a.user("alice").await;
    let key = a.key("alice", "k", &[("allowed_models", "typo")]).await;
    let path = format!("/admin/models/{id}");
    for bad in ["taken", "a,b"] {
        a.refused(&path, &[("name", bad), ("provider", "p")], "name", "")
            .await;
    }
    a.ok(&path, &[("name", "right"), ("provider", "p")]).await;
    assert_eq!(
        a.text(&format!(
            "SELECT allowed_models FROM virtual_keys WHERE id={key}"
        ))
        .await,
        "[\"right\"]"
    );
    assert!(a.st.catalog().resolve("right").is_some());
}

#[tokio::test]
async fn a_model_form_checks_saves_and_keeps_the_token_limits() {
    let a = app().await;
    let id = a.model("m", &[]).await;
    let path = format!("/admin/models/{id}");
    let limits = format!(
        "SELECT COALESCE(context_tokens,'none')||'/'||COALESCE(max_output_tokens,'none') FROM models WHERE id={id}"
    );
    for (field, value) in [
        ("context_tokens", "0"),
        ("context_tokens", "-5"),
        ("max_output_tokens", "1.5"),
        ("max_output_tokens", "many"),
    ] {
        a.refused(
            &path,
            &[("name", "m"), ("provider", "p"), (field, value)],
            field,
            "must be a whole number above 0",
        )
        .await;
    }
    assert_eq!(a.text(&limits).await, "none/none");
    a.ok(
        &path,
        &[
            ("name", "m"),
            ("provider", "p"),
            ("context_tokens", " 128000 "),
            ("max_output_tokens", "4096"),
        ],
    )
    .await;
    assert_eq!(a.text(&limits).await, "128000/4096");
    let page = a.page(&path).await;
    assert!(page.contains(
        r#"name="context_tokens" type="number" min="1" step="1" inputmode="numeric" value="128000""#
    ));
    assert!(page.contains(r#"name="max_output_tokens" type="number" min="1" step="1" inputmode="numeric" value="4096""#));
    // A request without the fields keeps the values.
    a.ok(&path, &[("name", "m"), ("provider", "p")]).await;
    assert_eq!(a.text(&limits).await, "128000/4096");
    // An empty field removes its value.
    a.ok(
        &path,
        &[("name", "m"), ("provider", "p"), ("context_tokens", "")],
    )
    .await;
    assert_eq!(a.text(&limits).await, "none/4096");
    assert_eq!(
        a.st.catalog().resolve("m").unwrap().max_output_tokens,
        Some(4096)
    );
}

#[tokio::test]
async fn a_model_is_deleted_only_without_references() {
    let a = app().await;
    let id = a.model("m", &[("input", "1"), ("output", "2")]).await;
    let team = a.team("research").await.to_string();
    let delete = format!("/admin/models/{id}/delete");
    a.ok(
        &format!("/admin/models/{id}/team-price"),
        &[
            ("mode", "markup"),
            ("markup_percent", "5"),
            ("team_id", &team),
        ],
    )
    .await;
    a.refused(&delete, &[], "", "Team override").await;
    a.ok(
        &format!("/admin/models/{id}/team-price"),
        &[("mode", "default"), ("team_id", &team)],
    )
    .await;
    a.ok(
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
    a.refused(&delete, &[], "", "Route r").await;
    a.refused(
        &format!("/admin/models/{id}"),
        &[("name", "n"), ("provider", "p")],
        "name",
        "Route r",
    )
    .await;
    a.ok("/admin/routes/r/delete", &[]).await;
    let page = a.page(&format!("/admin/models/{id}")).await;
    assert!(page.contains(&format!(
        "action=\"{delete}\" data-confirm=\"Delete Model m?"
    )));
    assert!(page.contains("href=\"/admin/ledger?model=m\""));
    let r = a.ok(&delete, &[]).await;
    assert_eq!(r.location, "/admin/models");
    assert_eq!(a.number("SELECT COUNT(*) FROM models").await, 0);
    assert_eq!(a.number("SELECT COUNT(*) FROM cards").await, 0);
}

// A16, V4-02, V4-20
#[tokio::test]
async fn the_new_key_is_on_a_page_without_other_forms() {
    let a = app().await;
    a.user("alice").await;
    a.key("alice", "old", &[]).await;
    let r = a
        .send(
            "/admin/keys",
            &[("user_name", "alice"), ("label", "laptop")],
            Some("/admin/keys?q=ali"),
        )
        .await;
    let id = a.number("SELECT MAX(id) FROM virtual_keys").await;
    assert!(
        r.body.contains("New Virtual Key for alice (laptop)"),
        "{}",
        r.body
    );
    assert!(!r.body.contains("action=\"/admin/keys"), "{}", r.body);
    assert!(
        r.body
            .contains(&format!("href=\"/admin/keys?q=ali&#38;done={id}#k{id}\""))
    );
    assert!(r.body.contains("aria-label=\"Copy the example request\""));
}

// V4-09
#[tokio::test]
async fn a_new_row_beyond_the_first_page_is_shown() {
    let a = app().await;
    for i in 0..50 {
        a.sql(&format!(
            "INSERT INTO users(name,created_at) VALUES('u{i:02}',0)"
        ))
        .await;
    }
    let r = a.ok("/admin/users", &[("name", "zed")]).await;
    let id = a.number("SELECT id FROM users WHERE name='zed'").await;
    assert_eq!(r.location, format!("/admin/users?after={}#u{id}", id - 1));
    for _ in 0..50 {
        a.sql(&format!(
            "INSERT INTO virtual_keys(user_id,key_hash,prefix,created_at) VALUES({id},hex(randomblob(8)),'x',0)"
        ))
        .await;
    }
    let r = a.ok("/admin/keys", &[("user_name", "zed")]).await;
    let key = a.number("SELECT MAX(id) FROM virtual_keys").await;
    assert!(
        r.body.contains(&format!(
            "href=\"/admin/keys?after={}&#38;done={key}#k{key}\"",
            key - 1
        )),
        "{}",
        r.body
    );
}

// V4-10, V4-15, V4-16, A24
#[tokio::test]
async fn keys_are_found_by_prefix_and_can_be_edited() {
    let a = app().await;
    let user = a.user("alice").await;
    a.model("m", &[]).await;
    let id = a.key("alice", "laptop", &[]).await;
    let prefix = a
        .text(&format!("SELECT prefix FROM virtual_keys WHERE id={id}"))
        .await;
    let html = a.page(&format!("/admin/keys?q={prefix}")).await;
    assert!(html.contains(&format!("id=\"k{id}\"")), "{html}");
    assert!(html.contains("title=\"laptop\""));
    a.ok(
        &format!("/admin/keys/{id}"),
        &[("label", "desktop"), ("allowed_models", "m")],
    )
    .await;
    assert_eq!(
        a.text(&format!(
            "SELECT label||'/'||allowed_models FROM virtual_keys WHERE id={id}"
        ))
        .await,
        "desktop/[\"m\"]"
    );
    a.refused(
        &format!("/admin/keys/{id}"),
        &[("allowed_models", "nope")],
        "allowed_models",
        "Unknown model",
    )
    .await;
    a.sql(&format!("UPDATE users SET disabled=1 WHERE id={user}"))
        .await;
    let html = a.page("/admin/keys").await;
    assert!(html.contains("<span class=\"tag warn\">User disabled</span>"));
}

// V4-13, V4-14, V4-23
#[tokio::test]
async fn budgets_read_as_one_column() {
    let a = app().await;
    a.user("alice").await;
    a.team("research").await;
    a.key("alice", "k", &[]).await;
    for path in ["/admin/users", "/admin/teams", "/admin/keys"] {
        let html = a.page(path).await;
        assert!(html.contains(">Budget</th>"), "{path}");
        assert!(html.contains("$0.00 spent, no Budget"), "{path}: {html}");
    }
    for table in ["teams", "virtual_keys"] {
        a.sql(&format!(
            "UPDATE {table} SET budget_micros=0, budget_window='rolling', budget_days=7"
        ))
        .await;
    }
    for path in ["/admin/teams", "/admin/keys"] {
        let html = a.page(path).await;
        assert!(html.contains("$0.00 of $0.00, rolling 7 days"), "{html}");
        assert!(html.contains("over Budget</span>"), "{path}");
    }
    let id = a.model("m", &[("input", "1"), ("output", "2")]).await;
    a.ok(
        &format!("/admin/models/{id}/team-price"),
        &[
            ("mode", "markup"),
            ("markup_percent", "5"),
            ("team_name", "research"),
        ],
    )
    .await;
    assert!(a.page("/admin/teams").await.contains(">1 override</a>"));
}

// A17, V4-12, V2-6
#[tokio::test]
async fn a_viewer_reads_the_values_and_sees_no_empty_controls() {
    let a = app().await;
    a.user("alice").await;
    a.team("research").await;
    a.key("alice", "k", &[]).await;
    let id = a.model("m", &[("input", "1.25"), ("output", "2")]).await;
    let viewer = a.viewer().await;
    for path in [
        "/admin/users",
        "/admin/teams",
        "/admin/keys",
        "/admin/models",
        &format!("/admin/models/{id}"),
    ] {
        let html = a.page_as(&viewer, path).await;
        for dead in [
            ">Edit</button>",
            "Add a User",
            "Add a Team",
            "Add a Virtual Key",
            "Add a Model",
            "Add a Cost Card",
            "Add or change an override",
        ] {
            assert!(!html.contains(dead), "{path}: {dead}");
        }
    }
    let models = a.page_as(&viewer, "/admin/models").await;
    assert!(models.contains("<dt>Default Markup</dt>"), "{models}");
    let model = a.page_as(&viewer, &format!("/admin/models/{id}")).await;
    for value in [
        "<dt>Provider</dt><dd>p</dd>",
        "<dt>Input</dt><dd>1.25</dd>",
        "Price Card",
    ] {
        assert!(model.contains(value), "{value}: {model}");
    }
    for path in ["/admin/teams", "/admin/keys"] {
        let html = a.page_as(&viewer, path).await;
        assert!(html.contains("<dt>MCP tool access</dt>"), "{path}");
    }
}

// A19
#[tokio::test]
async fn card_history_shows_the_batch_multiplier_and_tiers() {
    let a = app().await;
    let id = a
        .model(
            "m",
            &[
                ("input", "1"),
                ("output", "2"),
                ("batch_multiplier_bp", "5000"),
                ("tiers", "200000 2 4 0 0 0"),
            ],
        )
        .await;
    let html = a.page(&format!("/admin/models/{id}")).await;
    let history = &html[html.find("id=\"history-h\"").unwrap()..];
    assert!(history.contains("<details>"), "{history}");
    assert!(history.contains("Batch multiplier: 5000 basis points"));
    assert!(history.contains("Above 200,000 input tokens: Input 2.00, Output 4.00"));
}

// A20, R02-team
#[tokio::test]
async fn a_referenced_team_is_not_deleted() {
    let a = app().await;
    a.user("alice").await;
    let key = a.key("alice", "k", &[]).await;
    let batch = a.team("batch").await;
    a.sql(&format!(
        "INSERT INTO batch_jobs(id,key_id,user_id,team_id,held_micros,snapshot_json,simple,created_at,status) \
         VALUES('b',{key},(SELECT id FROM users),{batch},0,'{{}}',0,0,'done')"
    ))
    .await;
    a.refused(&format!("/admin/teams/{batch}/delete"), &[], "", "Batch")
        .await;
    let ruled = a.team("ruled").await;
    a.ok(
        "/admin/routes",
        &[
            ("name", "smart"),
            ("strategy", "priority"),
            ("deployment_provider", "p"),
            ("deployment_model", "x"),
            ("deployment_weight", "1"),
        ],
    )
    .await;
    a.sql(&format!(
        "UPDATE routes SET rules='[{{\"id\":\"1\",\"name\":\"n\",\"enabled\":true,\"conditions\":{{\"team_id\":{ruled}}},\"action\":{{\"type\":\"reject\",\"message\":\"no\"}}}}]'"
    ))
    .await;
    a.refused(
        &format!("/admin/teams/{ruled}/delete"),
        &[],
        "",
        "Route smart",
    )
    .await;
}

// ST-21
#[tokio::test]
async fn a_failed_model_data_refresh_shows_no_parser_text() {
    let a = app().await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/bad", listener.local_addr().unwrap());
    let router = axum::Router::new().route("/bad", axum::routing::get(|| async { "not json" }));
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    a.ok("/admin/settings/models-dev", &[("url", &url)]).await;
    let r = a.post("/admin/settings/models-dev/refresh", &[]).await;
    assert_eq!(r.status, 400);
    assert!(r.body.contains("valid models.dev data"), "{}", r.body);
    assert!(!r.body.contains("line 1"), "{}", r.body);
}

// A21, V2-15, V4-06
#[tokio::test]
async fn an_empty_filtered_list_says_so() {
    let a = app().await;
    a.user("alice").await;
    a.team("research").await;
    a.key("alice", "k", &[]).await;
    a.model("m", &[]).await;
    for (path, message, clear) in [
        ("/admin/users", "No User matches", "Show all Users"),
        ("/admin/teams", "No Team matches", "Show all Teams"),
        (
            "/admin/keys",
            "No active key matches",
            "Show all Virtual Keys",
        ),
        ("/admin/models", "No Model matches", "Show all Models"),
    ] {
        let html = a.page(&format!("{path}?q=zzz")).await;
        assert!(html.contains(message), "{path}: {html}");
        assert!(html.contains(clear), "{path}");
    }
}

// A23
#[tokio::test]
async fn revoked_keys_are_counted_in_total() {
    let a = app().await;
    a.user("alice").await;
    for _ in 0..2 {
        let id = a.key("alice", "k", &[]).await;
        a.ok(&format!("/admin/keys/{id}/revoke"), &[]).await;
    }
    let html = a.page("/admin/keys?limit=1").await;
    assert!(html.contains("Revoked keys (2)"), "{html}");
}

// V2-17, V2-23
#[tokio::test]
async fn the_models_pager_follows_the_table_and_providers_are_links() {
    let a = app().await;
    a.model("m", &[]).await;
    a.model("n", &[]).await;
    let html = a.page("/admin/models?limit=1").await;
    assert!(html.find("class=\"pager\"").unwrap() < html.find("id=\"markup\"").unwrap());
    assert!(html.contains("href=\"/admin/providers?q=p#p-p\""));
    assert!(html.contains("data-copy=\"m\""));
}
