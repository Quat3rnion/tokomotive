//! Dashboard audit regressions for the Routes page.

use base64::Engine;
use tokomotive::{config::Config, db, state::AppState};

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

/// A dashboard with one Provider `p` and no Routes.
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
    async fn send(&self, cookie: &str, path: &str, form: &[(&str, &str)], hx: bool) -> Answer {
        let mut req = self
            .c
            .post(format!("{}{path}", self.url))
            .header("cookie", cookie)
            .form(form);
        if hx {
            req = req.header("hx-request", "true");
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
        self.send(&self.owner, path, form, true).await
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
    async fn route(&self, name: &str, models: &[&str]) {
        self.ok("/admin/routes", &route_form(name, models)).await;
    }
    fn deployments(&self, name: &str) -> Vec<String> {
        self.st
            .router_table()
            .routes
            .iter()
            .find(|r| r.name == name)
            .unwrap()
            .deployments
            .iter()
            .map(|d| d.model.clone())
            .collect()
    }
    async fn account(&self, username: &str, role: &str) -> String {
        self.ok(
            "/admin/settings/accounts",
            &[
                ("username", username),
                ("role", role),
                ("password", "account-password"),
            ],
        )
        .await;
        let r = self
            .c
            .post(format!("{}/admin/login", self.url))
            .header("hx-request", "true")
            .form(&[("username", username), ("password", "account-password")])
            .send()
            .await
            .unwrap();
        session(&r)
    }
}

fn route_form<'a>(name: &'a str, models: &[&'a str]) -> Vec<(&'a str, &'a str)> {
    let mut form = vec![("name", name), ("strategy", "priority")];
    for model in models {
        form.extend([
            ("deployment_provider", "p"),
            ("deployment_model", *model),
            ("deployment_weight", "1"),
        ]);
    }
    form
}

/// The card of one Route.
fn card<'a>(html: &'a str, name: &str) -> &'a str {
    let start = html
        .find(&format!("id=\"r-{name}\" aria-labelledby"))
        .unwrap_or_else(|| panic!("no card {name}"));
    let rest = &html[start..];
    &rest[..rest.find("\n</section>").unwrap_or(rest.len())]
}

/// The `rev` field of the form with this action.
fn rev(html: &str, action: &str) -> String {
    let form = html
        .split(&format!("action=\"{action}\""))
        .nth(1)
        .unwrap_or_else(|| panic!("no form {action}"));
    let form = &form[..form.find("</form>").unwrap()];
    let value = form
        .split("name=\"rev\" value=\"")
        .nth(1)
        .unwrap_or_else(|| panic!("no rev in {action}"));
    value[..value.find('"').unwrap()].to_owned()
}

fn reject_rule(name: &str) -> Vec<(&str, &str)> {
    vec![
        ("rule[0][name]", name),
        ("rule[0][enabled]", "on"),
        ("rule[0][action]", "reject"),
        ("rule[0][message]", "blocked"),
    ]
}

const STALE: &str = "This Route changed in another tab. Reload the page and try again.";

#[tokio::test]
async fn a_route_cannot_be_saved_without_deployments() {
    let a = app().await;
    a.route("fast", &["one"]).await;
    a.refused(
        "/admin/routes/fast",
        &[
            ("name", "fast"),
            ("strategy", "priority"),
            ("deployment_offset", "0"),
            ("deployment_count", "1"),
        ],
        "deployment_provider",
        "Add at least one Deployment.",
    )
    .await;
    assert_eq!(a.deployments("fast"), ["one"]);
}

#[tokio::test]
async fn a_stale_route_form_does_not_overwrite_a_newer_save() {
    let a = app().await;
    a.route("fast", &["one"]).await;
    let old = rev(&a.page("/admin/routes").await, "/admin/routes/fast");
    let mut newer = route_form("fast", &["two"]);
    newer.push(("rev", &old));
    a.ok("/admin/routes/fast", &newer).await;
    let mut stale = route_form("fast", &["three"]);
    stale.push(("rev", &old));
    a.refused("/admin/routes/fast", &stale, "", STALE).await;
    assert_eq!(a.deployments("fast"), ["two"]);
}

#[tokio::test]
async fn a_stale_rules_form_does_not_delete_newer_rules() {
    let a = app().await;
    a.route("fast", &["one"]).await;
    let old = rev(&a.page("/admin/routes").await, "/admin/routes/fast/rules");
    let mut first = reject_rule("first");
    first.push(("rev", &old));
    a.ok("/admin/routes/fast/rules", &first).await;
    let mut stale = reject_rule("second");
    stale.push(("rev", &old));
    a.refused("/admin/routes/fast/rules", &stale, "", STALE)
        .await;
    let rules = tokomotive::route_rules::load(&a.st.db, "fast")
        .await
        .unwrap();
    assert_eq!(rules[0].name, "first");
    // The error page without JavaScript keeps the old digest.
    let r = a
        .send(&a.owner, "/admin/routes/fast/rules", &stale, false)
        .await;
    assert_eq!(r.status, 400);
    assert!(r.body.contains(STALE), "{}", r.body);
}

#[tokio::test]
async fn rules_refuse_identities_that_no_longer_exist() {
    let a = app().await;
    a.route("fast", &["one"]).await;
    for (field, noun) in [
        ("rule[0][key_id]", "Virtual Key"),
        ("rule[0][user_id]", "User"),
        ("rule[0][team_id]", "Team"),
    ] {
        let mut form = reject_rule("pilot");
        form.push((field, "999"));
        a.refused(
            "/admin/routes/fast/rules",
            &form,
            field,
            &format!("Rule 1 (pilot): This {noun} no longer exists."),
        )
        .await;
    }
}

#[tokio::test]
async fn rule_errors_name_the_rule_and_the_field() {
    let a = app().await;
    a.route("fast", &["one"]).await;
    let mut second = reject_rule("first");
    second.extend([
        ("rule[1][name]", "second"),
        ("rule[1][action]", "deployments"),
        ("rule[1][deployments]", r#"["p","gone"]"#),
    ]);
    a.refused(
        "/admin/routes/fast/rules",
        &second,
        "rule[1][deployments]",
        "Rule 2 (second): Choose Deployments from this Route.",
    )
    .await;
    for (field, value) in [
        ("rule[0][target_route]", "gone"),
        ("rule[0][min_tokens]", "-1"),
        ("rule[0][header_value]", "[broken"),
        ("rule[0][canary_percent]", "101"),
    ] {
        let mut form = vec![
            ("rule[0][name]", "pilot"),
            ("rule[0][action]", "route"),
            ("rule[0][header_name]", "x-cohort"),
            ("rule[0][header_op]", "regex"),
        ];
        if field != "rule[0][target_route]" {
            form[1].1 = "reject";
            form.push(("rule[0][message]", "blocked"));
        }
        form.push((field, value));
        a.refused("/admin/routes/fast/rules", &form, field, "Rule 1 (pilot): ")
            .await;
    }
}

#[tokio::test]
async fn a_blank_named_rule_with_settings_is_not_dropped() {
    let a = app().await;
    a.route("fast", &["one"]).await;
    for (field, value) in [
        ("rule[0][stream]", "true"),
        ("rule[0][min_tokens]", "5"),
        ("rule[0][endpoint]", "responses"),
        ("rule[0][no_fallback]", "on"),
    ] {
        let form = [
            ("rule[0][name]", ""),
            ("rule[0][action]", "deployments"),
            ("rule[0][header_op]", "equals"),
            ("rule[0][model_op]", "equals"),
            ("rule[0][canary_action]", "deployments"),
            (field, value),
        ];
        a.refused(
            "/admin/routes/fast/rules",
            &form,
            "rule[0][name]",
            "Rule 1: Enter a name for this rule.",
        )
        .await;
    }
    // An untouched blank row is ignored.
    a.ok(
        "/admin/routes/fast/rules",
        &[
            ("rule[0][name]", ""),
            ("rule[0][enabled]", "on"),
            ("rule[0][action]", "deployments"),
            ("rule[0][header_op]", "equals"),
            ("rule[0][model_op]", "equals"),
            ("rule[0][canary_action]", "deployments"),
        ],
    )
    .await;
}

#[tokio::test]
async fn remove_stays_checked_on_the_error_page() {
    let a = app().await;
    a.route("fast", &["one"]).await;
    let mut form = reject_rule("first");
    form.extend([("rule[0][remove]", "on"), ("rule[1][name]", "second")]);
    form.push(("rule[1][action]", "route"));
    let r = a
        .send(&a.owner, "/admin/routes/fast/rules", &form, false)
        .await;
    assert_eq!(r.status, 400);
    assert!(
        r.body.contains("name=\"rule[0][remove]\" checked"),
        "{}",
        r.body
    );
    assert!(!r.body.contains("name=\"rule[1][remove]\" checked"));
}

#[tokio::test]
async fn a_route_named_try_can_be_edited() {
    let a = app().await;
    a.route("try", &["one"]).await;
    a.ok("/admin/routes/try", &route_form("try", &["two"]))
        .await;
    assert_eq!(a.deployments("try"), ["two"]);
    let page = a.page("/admin/routes").await;
    assert!(page.contains("action=\"/admin/route-try\""));
    let r = a.ok("/admin/route-try", &[("model", "try")]).await;
    assert!(r.body.contains("Route: try."), "{}", r.body);
    // The steps carry their own numbers, so the list adds none.
    assert!(!r.body.contains("<ol"), "{}", r.body);
}

#[tokio::test]
async fn fallbacks_must_name_a_route_or_a_model_exactly() {
    let a = app().await;
    db::create_model(&a.st.db, "gpt-4o", "p", &["omni".to_string()])
        .await
        .unwrap();
    a.st.reload_catalog().await.unwrap();
    let mut form = route_form("fast", &["one"]);
    form.push(("fallbacks", "gpt-4o-typo"));
    a.refused(
        "/admin/routes",
        &form,
        "fallbacks",
        "Unknown Fallback: gpt-4o-typo.",
    )
    .await;
    form.pop();
    form.push(("fallbacks", "gpt-4o, omni"));
    a.ok("/admin/routes", &form).await;
}

#[tokio::test]
async fn duplicate_deployments_are_refused() {
    let a = app().await;
    a.refused(
        "/admin/routes",
        &route_form("fast", &["one", "one"]),
        "deployment_model",
        "p / one is in the list twice.",
    )
    .await;
}

#[tokio::test]
async fn route_form_errors_point_at_their_field() {
    let a = app().await;
    a.route("fast", &["one"]).await;
    a.refused(
        "/admin/routes",
        &route_form("fast", &["one"]),
        "name",
        "A Route named fast already exists.",
    )
    .await;
    a.refused(
        "/admin/routes",
        &route_form("bad name", &["one"]),
        "name",
        "Names must contain only letters",
    )
    .await;
    a.refused(
        "/admin/routes",
        &route_form("other", &[""]),
        "deployment_model",
        "needs an upstream model",
    )
    .await;
    for (field, value, message) in [
        ("deployment_weight", "0", "zero deployment weight"),
        (
            "deployment_weight",
            "x",
            "Weight must be a positive integer",
        ),
        ("cache_ttl_secs", "0", "Cache lifetime"),
        ("semantic_threshold", "2", "Semantic similarity"),
        ("semantic_max_vectors", "0", "Semantic search limit"),
        ("semantic_max_chars", "1.5", "whole number"),
        ("semantic_ttl_secs", "0", "Semantic lifetime"),
        ("semantic_timeout_ms", "0", "Semantic timeout"),
    ] {
        let mut form = route_form("other", &["one"]);
        if field == "deployment_weight" {
            form.pop();
        }
        form.push((field, value));
        a.refused("/admin/routes", &form, field, message).await;
    }
    let mut form = route_form("other", &["one"]);
    form.push(("semantic_enabled", "on"));
    a.refused(
        "/admin/routes",
        &form,
        "semantic_embedding_model",
        "embedding model",
    )
    .await;
}

#[tokio::test]
async fn route_saves_return_to_the_route_and_name_it() {
    let a = app().await;
    let r = a.ok("/admin/routes", &route_form("fast", &["one"])).await;
    assert_eq!(r.location, "/admin/routes#r-fast");
    let r = a
        .ok("/admin/routes/fast", &route_form("quick", &["one"]))
        .await;
    assert_eq!(r.location, "/admin/routes#r-quick");
    assert_eq!(r.flash, "Route quick saved.");
    let r = a
        .ok("/admin/routes/quick/rules", &reject_rule("pilot"))
        .await;
    assert_eq!(r.location, "/admin/routes#r-quick");
    assert_eq!(r.flash, "Route quick rules saved.");
    let r = a
        .ok("/admin/routes/quick/capture", &[("enabled", "on")])
        .await;
    assert_eq!(r.location, "/admin/routes#r-quick");
    assert_eq!(r.flash, "Body capture setting of Route quick saved.");
    a.refused(
        "/admin/routes/fast/capture",
        &[("enabled", "on")],
        "",
        "This Route was renamed or deleted. Reload the page and try again.",
    )
    .await;
}

#[tokio::test]
async fn key_choices_show_the_prefix_and_skip_inactive_keys() {
    let a = app().await;
    a.route("fast", &["one"]).await;
    let user = db::create_user(&a.st.db, "demo", None, None, false)
        .await
        .unwrap();
    let off = db::create_user(&a.st.db, "gone", None, None, false)
        .await
        .unwrap();
    let mut ids = vec![];
    for owner in [user, user, user, user, off] {
        ids.push(
            db::create_key(&a.st.db, owner, "laptop", None)
                .await
                .unwrap()
                .0,
        );
    }
    for (sql, id) in [
        ("UPDATE virtual_keys SET revoked_at=1 WHERE id=?", ids[2]),
        ("UPDATE virtual_keys SET expires_at=1 WHERE id=?", ids[3]),
        ("UPDATE users SET disabled=1 WHERE id=?", off),
    ] {
        sqlx::query(sql).bind(id).execute(&a.st.db).await.unwrap();
    }
    let prefix: String = sqlx::query_scalar("SELECT prefix FROM virtual_keys WHERE id=?")
        .bind(ids[1])
        .fetch_one(&a.st.db)
        .await
        .unwrap();
    let option = format!(">demo / laptop ({prefix}…)</option>");
    let page = a.page("/admin/routes").await;
    let resolver = page.split("id=\"try-key\"").nth(1).unwrap();
    let resolver = &resolver[..resolver.find("</select>").unwrap()];
    assert!(resolver.contains(&option), "{resolver}");
    assert_eq!(resolver.matches("<option").count(), 3, "{resolver}");
    let rules = page.split("name=\"rule[0][key_id]\"").nth(1).unwrap();
    assert!(rules[..rules.find("</select>").unwrap()].contains(&option));
    for (id, message) in [
        (ids[2], "401: invalid API key"),
        (ids[3], "401: Virtual Key expired"),
        (ids[4], "401: invalid API key"),
    ] {
        let r = a
            .ok(
                "/admin/route-try",
                &[("model", "fast"), ("key_id", &id.to_string())],
            )
            .await;
        assert!(r.body.contains(message), "{}", r.body);
    }
}

#[tokio::test]
async fn a_search_without_a_match_offers_to_clear_it() {
    let a = app().await;
    a.route("fast", &["one"]).await;
    let page = a.page("/admin/routes?q=zzz").await;
    assert!(!page.contains("No Routes yet"), "{page}");
    assert!(
        page.contains("No Route name contains \"zzz\".")
            || page.contains("No Route name contains &#34;zzz&#34;.")
    );
    assert!(page.contains("<a href=\"/admin/routes\">Clear the search</a>"));
}

#[tokio::test]
async fn the_route_card_links_to_its_records() {
    let a = app().await;
    a.route("fast", &["one"]).await;
    let mut form = route_form("smart", &["one"]);
    form[1].1 = "adaptive";
    a.ok("/admin/routes", &form).await;
    a.ok("/admin/routes/fast/rules", &reject_rule("pilot"))
        .await;
    let rules = tokomotive::route_rules::load(&a.st.db, "fast")
        .await
        .unwrap();
    let page = a.page("/admin/routes").await;
    let fast = card(&page, "fast");
    assert!(fast.contains("data-copy=\"fast\""), "{fast}");
    assert!(fast.contains("href=\"/admin/ledger?model=fast\""));
    assert!(fast.contains(&format!("href=\"/admin/ledger?rule={}\"", rules[0].id)));
    assert!(fast.contains("href=\"/admin/providers#p-p\""));
    assert!(fast.contains("or the Route for unknown model names"));
    assert!(
        fast.contains(
            "name=\"semantic_threshold\" type=\"number\" min=\"0\" max=\"1\" step=\"any\""
        )
    );
    assert!(card(&page, "smart").contains("<div id=\"scores-smart\" hx-get="));
}

#[tokio::test]
async fn a_viewer_reads_the_route_configuration() {
    let a = app().await;
    let mut form = route_form("fast", &["one"]);
    form.extend([("cache_enabled", "on"), ("cache_ttl_secs", "77")]);
    a.ok("/admin/routes", &form).await;
    let mut form = route_form("smart", &["two"]);
    form.push(("fallbacks", "fast"));
    a.ok("/admin/routes", &form).await;
    let viewer = a.account("reader", "viewer").await;
    let page = a.page_as(&viewer, "/admin/routes").await;
    assert!(!page.contains("Add a Route"), "{page}");
    let smart = card(&page, "smart");
    for text in [
        "<dt>Strategy</dt><dd>Priority</dd>",
        "<dt>Session affinity</dt><dd>Off</dd>",
        "<a href=\"/admin/providers#p-p\">p</a> / two, weight 1",
        "<dt>Fallbacks</dt><dd>fast</dd>",
        "<dt>Semantic cache</dt><dd>Off</dd>",
        "<dt>Body capture</dt><dd>Off</dd>",
    ] {
        assert!(smart.contains(text), "{text}: {smart}");
    }
    assert!(
        card(&page, "fast").contains("On, 77 seconds, Virtual Key scope"),
        "{page}"
    );
}
