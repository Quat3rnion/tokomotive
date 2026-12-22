//! Dashboard audit integration items: the Virtual Key search, the return to
//! the same list state after a save, the navigation and Single sign-on.
use axum::{Json, Router, routing};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD as B64};
use jsonwebtoken::{Algorithm, EncodingKey, Header};
use rsa::{RsaPrivateKey, pkcs8::EncodePrivateKey, traits::PublicKeyParts};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};
use tokomotive::{config::Config, db, state::AppState};

const SESSION: &str = "tokomotive_session=integration-session";

struct App {
    _dir: tempfile::TempDir,
    st: AppState,
    url: String,
    c: reqwest::Client,
}

async fn app() -> App {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg: Config = toml::from_str(
        "[server]\nmode='full'\nadmin_password='password123'\n[[providers]]\nname='p'\nkind='openai'\nbase_url='http://127.0.0.1:9'\napi_key='test'\n[[routes]]\nname='chat'\ndeployments=[{provider='p',model='m'}]",
    )
    .unwrap();
    cfg.server.database = format!("sqlite://{}/db.sqlite", dir.path().display());
    let st = tokomotive::init(&cfg, None).await.unwrap();
    db::create_session(&st.db, "integration-session", 1)
        .await
        .unwrap();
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
    }
}

impl App {
    async fn get(&self, path: &str) -> reqwest::Response {
        self.c
            .get(format!("{}{path}", self.url))
            .header("cookie", SESSION)
            .send()
            .await
            .unwrap()
    }
    async fn page(&self, path: &str) -> String {
        let r = self.get(path).await;
        assert_eq!(r.status(), 200, "{path}");
        r.text().await.unwrap()
    }
    /// An htmx save from the page `from`; the address that it redirects to.
    async fn save(&self, from: &str, path: &str, form: &[(&str, &str)]) -> String {
        let r = self
            .c
            .post(format!("{}{path}", self.url))
            .header("cookie", SESSION)
            .header("origin", &self.url)
            .header("referer", format!("{}{from}", self.url))
            .header("hx-request", "true")
            .form(form)
            .send()
            .await
            .unwrap();
        let status = r.status();
        match r.headers().get("hx-redirect") {
            Some(v) => v.to_str().unwrap().to_owned(),
            None => panic!("{path}: {status} {}", r.text().await.unwrap()),
        }
    }
    async fn key(&self, user: &str, label: &str) -> i64 {
        let id: Option<i64> = sqlx::query_scalar("SELECT id FROM users WHERE name=?")
            .bind(user)
            .fetch_optional(&self.st.db)
            .await
            .unwrap();
        let user = match id {
            Some(id) => id,
            None => db::create_user(&self.st.db, user, None, None, false)
                .await
                .unwrap(),
        };
        db::create_key(&self.st.db, user, label, None)
            .await
            .unwrap()
            .0
    }
    async fn insert(&self, sql: &str) -> i64 {
        sqlx::query(sql)
            .execute(&self.st.db)
            .await
            .unwrap()
            .last_insert_rowid()
    }
}

#[tokio::test]
async fn the_key_search_finds_active_keys_by_label_prefix_and_user() {
    let a = app().await;
    let other = a.key("zed", "old-laptop").await;
    let first = a.key("alice", "laptop").await;
    let revoked = a.key("alice", "laptop-gone").await;
    db::revoke_key(&a.st.db, revoked).await.unwrap();
    let prefix: String = sqlx::query_scalar("SELECT prefix FROM virtual_keys WHERE id=?")
        .bind(first)
        .fetch_one(&a.st.db)
        .await
        .unwrap();

    let r = a.get("/admin/search/keys?q=LAPTOP").await;
    assert_eq!(r.status(), 200);
    assert_eq!(r.headers()["x-total-count"], "2");
    let rows: Value = r.json().await.unwrap();
    // The name that starts with the text comes first; no revoked keys.
    assert_eq!(rows[0]["id"], first);
    assert_eq!(rows[0]["name"], first.to_string());
    assert_eq!(rows[0]["label"], format!("laptop ({prefix}) - alice"));
    assert_eq!(rows[1]["id"], other);
    assert_eq!(rows.as_array().unwrap().len(), 2);

    for q in [prefix.as_str(), "alic"] {
        let rows: Value = a
            .get(&format!("/admin/search/keys?q={q}"))
            .await
            .json()
            .await
            .unwrap();
        assert_eq!(rows[0]["id"], first, "{q}");
    }

    let html =
        a.c.get(format!("{}/admin/search/keys?q=alice", a.url))
            .header("cookie", SESSION)
            .header("accept", "text/html")
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
    let label = format!("laptop ({prefix}) - alice");
    assert!(
        html.contains(&format!("data-value=\"{first}\" data-label=\"{label}\"")),
        "{html}"
    );
    assert!(
        html.contains(&format!("<span class=\"cb-name\">{label}</span>")),
        "{html}"
    );

    for n in 0..20 {
        a.key("bulk", &format!("bulk-{n:02}")).await;
    }
    let r = a.get("/admin/search/keys?q=").await;
    assert_eq!(r.headers()["x-total-count"], "22");
    let rows: Value = r.json().await.unwrap();
    assert_eq!(rows.as_array().unwrap().len(), 20);
}

#[tokio::test]
async fn provider_saves_return_to_the_same_list_state() {
    let a = app().await;
    let from = "/admin/providers?q=p&page=1";
    let to = a
        .save(from, "/admin/providers/p/keys", &[("api_key", "second")])
        .await;
    assert_eq!(to, "/admin/providers?q=p&page=1#p-p");
    let to = a
        .save(from, "/admin/providers/p/egress", &[("mode", "none")])
        .await;
    assert_eq!(to, "/admin/providers?q=p&page=1#p-p");
    a.insert("INSERT INTO providers(name,kind,base_url,keys_json,auth) VALUES('sub','\"openai\"','https://chatgpt.com/backend-api/codex','[]','codex')")
        .await;
    a.st.reload_settings().await.unwrap();
    let to = a
        .save(from, "/admin/providers/sub/oauth/disconnect", &[])
        .await;
    assert_eq!(to, "/admin/providers?q=p&page=1#p-sub");
}

#[tokio::test]
async fn route_rule_and_capture_saves_return_to_the_same_list_state() {
    let a = app().await;
    let from = "/admin/routes?q=ch&page=1";
    let route = [
        ("name", "chat"),
        ("strategy", "priority"),
        ("deployment_provider", "p"),
        ("deployment_model", "m"),
        ("deployment_weight", "1"),
    ];
    let to = a.save(from, "/admin/routes/chat", &route).await;
    assert_eq!(to, "/admin/routes?q=ch&page=1#r-chat");
    let to = a
        .save(from, "/admin/routes/chat/capture", &[("enabled", "on")])
        .await;
    assert_eq!(to, "/admin/routes?q=ch&page=1#r-chat");
    let to = a.save(from, "/admin/routes/chat/rules", &[]).await;
    assert_eq!(to, "/admin/routes?q=ch&page=1#r-chat");
    // A rename keeps the list and takes the new fragment.
    let mut renamed = route;
    renamed[0].1 = "chat2";
    let to = a.save(from, "/admin/routes/chat", &renamed).await;
    assert_eq!(to, "/admin/routes?q=ch&page=1#r-chat2");
}

#[tokio::test]
async fn a_new_route_opens_the_page_that_holds_it() {
    let a = app().await;
    for n in 0..50 {
        a.insert(&format!(
            "INSERT INTO routes(name,config_json) SELECT 'm{n:02}',json_set(config_json,'$.name','m{n:02}') FROM routes WHERE name='chat'"
        ))
        .await;
    }
    a.st.reload_settings().await.unwrap();
    let form = |name: &'static str| {
        [
            ("name", name),
            ("strategy", "priority"),
            ("deployment_provider", "p"),
            ("deployment_model", "m"),
            ("deployment_weight", "1"),
        ]
    };
    let to = a
        .save("/admin/routes?q=chat", "/admin/routes", &form("zz"))
        .await;
    assert_eq!(to, "/admin/routes?page=2#r-zz");
    let to = a.save("/admin/routes", "/admin/routes", &form("aa")).await;
    assert_eq!(to, "/admin/routes#r-aa");
}

#[tokio::test]
async fn key_and_team_saves_keep_the_query_of_their_list() {
    let a = app().await;
    let key = a.key("alice", "laptop").await;
    let team = db::create_team(&a.st.db, "ops").await.unwrap();
    let to = a
        .save(
            "/admin/keys?q=lap",
            &format!("/admin/keys/{key}/mcp"),
            &[("mcp_all", "on")],
        )
        .await;
    assert_eq!(to, format!("/admin/keys?q=lap#k{key}"));
    let to = a
        .save(
            "/admin/keys?user=alice",
            &format!("/admin/keys/{key}/capture"),
            &[],
        )
        .await;
    assert_eq!(to, format!("/admin/keys?user=alice#k{key}"));
    let to = a
        .save(
            "/admin/teams?q=op",
            &format!("/admin/teams/{team}/mcp"),
            &[("mcp_all", "on")],
        )
        .await;
    assert_eq!(to, format!("/admin/teams?q=op#t{team}"));
}

#[tokio::test]
async fn hook_rule_set_and_mcp_server_saves_return_to_the_same_list_state() {
    let a = app().await;
    let hook = a
        .insert("INSERT INTO hooks(name,url,pre_request,post_response,event,secret,enabled) VALUES('h','https://example.invalid/h',1,0,0,'s',0)")
        .await;
    let from = "/admin/hooks?page=2";
    let want = format!("/admin/hooks?page=2#hook-{hook}");
    let id = hook.to_string();
    let to = a
        .save(
            from,
            "/admin/hooks",
            &[
                ("id", &id),
                ("name", "h"),
                ("url", "https://example.invalid/h"),
                ("pre_request", "on"),
            ],
        )
        .await;
    assert_eq!(to, want);
    let to = a
        .save(
            from,
            &format!("/admin/hooks/{hook}/attach"),
            &[("global", "on")],
        )
        .await;
    assert_eq!(to, want);
    let attachment: i64 = sqlx::query_scalar("SELECT id FROM hook_attachments")
        .fetch_one(&a.st.db)
        .await
        .unwrap();
    let to = a
        .save(
            from,
            &format!("/admin/hooks/attachments/{attachment}/delete"),
            &[],
        )
        .await;
    assert_eq!(to, want);

    let set = a
        .insert("INSERT INTO guardrail_sets(name,rules) VALUES('g','[]')")
        .await;
    let from = "/admin/guardrails?q=g";
    let want = format!("/admin/guardrails?q=g#set-{set}");
    let id = set.to_string();
    let to = a
        .save(
            from,
            "/admin/guardrails",
            &[("id", &id), ("name", "g"), ("max_text_bytes", "1000")],
        )
        .await;
    assert_eq!(to, want);
    let to = a
        .save(
            from,
            &format!("/admin/guardrails/{set}/attach"),
            &[("route_name", "chat")],
        )
        .await;
    assert_eq!(to, want);
    let attachment: i64 = sqlx::query_scalar("SELECT id FROM guardrail_attachments")
        .fetch_one(&a.st.db)
        .await
        .unwrap();
    let to = a
        .save(
            from,
            &format!("/admin/guardrails/attachments/{attachment}/delete"),
            &[],
        )
        .await;
    assert_eq!(to, want);

    let server = [
        ("name", "tools"),
        ("url", "https://example.invalid/mcp"),
        ("auth", "none"),
    ];
    let to = a.save("/admin/mcp?q=to", "/admin/mcp", &server).await;
    let id: i64 = sqlx::query_scalar("SELECT id FROM mcp_servers")
        .fetch_one(&a.st.db)
        .await
        .unwrap();
    assert_eq!(to, format!("/admin/mcp?q=to#mcp-{id}"));
}

#[tokio::test]
async fn the_navigation_marks_the_account_and_audit_log_pages() {
    let a = app().await;
    let html = a.page("/admin/account").await;
    assert!(
        html.contains("<a href=\"/admin/settings\" aria-current=\"page\">"),
        "{html}"
    );
    let html = a.page("/admin/audit").await;
    assert!(
        html.contains("<a href=\"/admin/audit\" aria-current=\"page\">"),
        "{html}"
    );
}

/// A minimal identity provider: discovery, keys and a token for the last
/// nonce that the test stored.
async fn identity_provider() -> (String, Arc<Mutex<String>>) {
    let key = RsaPrivateKey::new(&mut rsa::rand_core::OsRng, 2048).unwrap();
    let pem = key.to_pkcs8_pem(Default::default()).unwrap().to_string();
    let jwk = json!({"kty":"RSA","kid":"k","alg":"RS256","use":"sig",
        "n":B64.encode(key.n().to_bytes_be()),"e":B64.encode(key.e().to_bytes_be())});
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let nonce = Arc::new(Mutex::new(String::new()));
    let discovery = json!({"issuer":base,"authorization_endpoint":format!("{base}/authorize"),
        "token_endpoint":format!("{base}/token"),"jwks_uri":format!("{base}/jwks")});
    let (issuer, seen) = (base.clone(), nonce.clone());
    let router = Router::new()
        .route(
            "/.well-known/openid-configuration",
            routing::get(move || async move { Json(discovery) }),
        )
        .route(
            "/jwks",
            routing::get(move || async move { Json(json!({"keys":[jwk]})) }),
        )
        .route(
            "/token",
            routing::post(move || async move {
                let now = db::now_s();
                let claims = json!({"iss":issuer,"sub":"s","aud":"dashboard","exp":now+300,
                    "iat":now,"nonce":*seen.lock().unwrap(),"groups":["ops"]});
                let mut header = Header::new(Algorithm::RS256);
                header.kid = Some("k".into());
                let key = EncodingKey::from_rsa_pem(pem.as_bytes()).unwrap();
                let token = jsonwebtoken::encode(&header, &claims, &key).unwrap();
                Json(json!({"id_token":token,"token_type":"Bearer"}))
            }),
        );
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    (base, nonce)
}

#[tokio::test]
async fn single_sign_on_returns_to_the_requested_page() {
    let a = app().await;
    let (issuer, nonce) = identity_provider().await;
    let r =
        a.c.post(format!("{}/admin/settings/oidc", a.url))
            .header("cookie", SESSION)
            .header("origin", &a.url)
            .form(&[
                ("issuer", issuer.as_str()),
                ("public_base_url", &a.url),
                ("client_id", "dashboard"),
                ("client_secret", "secret"),
                ("scopes", "openid"),
                ("button_label", "SSO"),
                ("enabled", "on"),
                ("allow_private", "on"),
                ("jit", "on"),
                ("default_role", "deny"),
                ("groups_claim", "groups"),
                ("group_0", "ops"),
                ("role_0", "admin"),
                ("token_auth", "client_secret_basic"),
            ])
            .send()
            .await
            .unwrap();
    assert_eq!(r.status(), 303, "{}", r.text().await.unwrap());

    for (next, target) in [
        ("/admin/ledger?provider=p", "/admin/ledger?provider=p"),
        (
            "/admin/ledger?model=\"><b>",
            "/admin/ledger?model=&quot;&gt;&lt;b&gt;",
        ),
        ("//evil.example/admin", "/admin"),
        ("https://evil.example/", "/admin"),
    ] {
        let r =
            a.c.get(format!("{}/admin/oidc/start", a.url))
                .query(&[("next", next)])
                .send()
                .await
                .unwrap();
        assert_eq!(r.status(), 303);
        let cookie = r.headers()["set-cookie"].to_str().unwrap();
        let cookie = cookie.split(';').next().unwrap().to_owned();
        let authorize = reqwest::Url::parse(r.headers()["location"].to_str().unwrap()).unwrap();
        let q: std::collections::HashMap<_, _> = authorize.query_pairs().collect();
        *nonce.lock().unwrap() = q["nonce"].to_string();
        let r =
            a.c.get(format!("{}/admin/oidc/callback", a.url))
                .query(&[("state", &*q["state"]), ("code", "c")])
                .header("cookie", cookie)
                .send()
                .await
                .unwrap();
        assert_eq!(r.status(), 200, "{next}");
        let html = r.text().await.unwrap();
        assert!(
            html.contains(&format!("content=\"0;url={target}\"")),
            "{next}: {html}"
        );
        assert!(
            html.contains(&format!("href=\"{target}\"")),
            "{next}: {html}"
        );
    }
}

#[tokio::test]
async fn attach_forms_reach_every_active_key_by_id() {
    let a = app().await;
    let mut keys = Vec::new();
    for n in 0..201 {
        keys.push(a.key("bulk", &format!("k{n:03}")).await);
    }
    let (first, last) = (keys[0], keys[200]);
    let revoked = a.key("zed", "gone").await;
    db::revoke_key(&a.st.db, revoked).await.unwrap();
    let prefix: String = sqlx::query_scalar("SELECT prefix FROM virtual_keys WHERE id=?")
        .bind(first)
        .fetch_one(&a.st.db)
        .await
        .unwrap();
    let set = a
        .insert("INSERT INTO guardrail_sets(name,rules) VALUES('g','[]')")
        .await;
    let hook = a
        .insert("INSERT INTO hooks(name,url,pre_request,post_response,event,secret,enabled) VALUES('h','https://example.invalid/h',1,0,0,'s',0)")
        .await;

    for (page, attach, table) in [
        (
            "/admin/guardrails",
            format!("/admin/guardrails/{set}/attach"),
            "guardrail_attachments",
        ),
        (
            "/admin/hooks",
            format!("/admin/hooks/{hook}/attach"),
            "hook_attachments",
        ),
    ] {
        let html = a.page(page).await;
        assert!(
            html.contains("data-kind=\"keys\" data-id-value data-endpoint=\"/admin/search/keys\""),
            "{page}"
        );
        let option = format!("<option value=\"{first}\">k000 ({prefix}) - bulk</option>");
        assert!(html.contains(&option), "{page}: {option}");
        assert!(!html.contains(&format!("<option value=\"{revoked}\">")));

        for bad in [revoked, 999_999] {
            let r =
                a.c.post(format!("{}{attach}", a.url))
                    .header("cookie", SESSION)
                    .header("origin", &a.url)
                    .header("hx-request", "true")
                    .form(&[("key_id", bad.to_string())])
                    .send()
                    .await
                    .unwrap();
            assert_eq!(r.status(), 400, "{page}: {bad}");
            let body = r.text().await.unwrap();
            assert!(
                body.contains("data-field=\"key_id\">Select a listed Virtual Key."),
                "{page}: {body}"
            );
        }
        a.save(page, &attach, &[("key_id", &last.to_string())])
            .await;
        let attached: Vec<i64> = sqlx::query_scalar(&format!("SELECT key_id FROM {table}"))
            .fetch_all(&a.st.db)
            .await
            .unwrap();
        assert_eq!(attached, [last], "{page}");
    }
}

#[tokio::test]
async fn the_single_sign_on_link_keeps_the_requested_page() {
    let a = app().await;
    let (issuer, _) = identity_provider().await;
    let r =
        a.c.post(format!("{}/admin/settings/oidc", a.url))
            .header("cookie", SESSION)
            .header("origin", &a.url)
            .form(&[
                ("issuer", issuer.as_str()),
                ("public_base_url", &a.url),
                ("client_id", "dashboard"),
                ("client_secret", "secret"),
                ("scopes", "openid"),
                ("button_label", "SSO"),
                ("enabled", "on"),
                ("allow_private", "on"),
                ("default_role", "deny"),
                ("groups_claim", "groups"),
                ("token_auth", "client_secret_basic"),
            ])
            .send()
            .await
            .unwrap();
    assert_eq!(r.status(), 303, "{}", r.text().await.unwrap());
    let login = |query: &'static str| {
        let a = &a;
        async move {
            a.c.get(format!("{}/admin/login{query}", a.url))
                .send()
                .await
                .unwrap()
                .text()
                .await
                .unwrap()
        }
    };
    let html = login("?next=%2Fadmin%2Fledger%3Fprovider%3Dp").await;
    assert!(
        html.contains("href=\"/admin/oidc/start?next=%2Fadmin%2Fledger%3Fprovider%3Dp\""),
        "{html}"
    );
    let html = login("").await;
    assert!(html.contains("href=\"/admin/oidc/start\""), "{html}");
}
