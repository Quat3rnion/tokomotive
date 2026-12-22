//! MCP administration. Credentials leave storage only in upstream requests.
use super::*;
use crate::mcp::{
    data::{self, Server},
    upstream::{self, Connection},
};
use serde_json::Value;

pub(super) fn router() -> Router<AppState> {
    Router::new()
        .route("/admin/mcp", get(index).post(create))
        .route("/admin/mcp/log", get(log))
        .route("/admin/mcp/retention", post(retention))
        .route("/admin/mcp/search", get(search))
        .route("/admin/mcp/{id}", post(update))
        .route("/admin/mcp/{id}/delete", post(delete))
        .route("/admin/mcp/{id}/test", post(test))
        .route("/admin/keys/{id}/mcp", post(key_access))
        .route("/admin/teams/{id}/mcp", post(team_access))
}
struct ServerView {
    server: Server,
    tools: Vec<ToolView>,
    /// When the tool list was fetched, or empty.
    fetched: String,
    /// The `data-confirm` text of the delete form.
    confirm: String,
}
struct ToolView {
    name: String,
    description: String,
}
#[derive(Template)]
#[template(path = "mcp.html")]
struct ServersPage {
    base: Base,
    servers: Vec<ServerView>,
    /// The URL that a client uses for all servers.
    gateway: String,
    /// The server of the last connection test, else 0.
    tested: i64,
}
#[derive(Deserialize)]
struct IndexQuery {
    #[serde(default)]
    tested: String,
}

/// "2 Virtual Keys and 1 Team", without the part that is zero.
fn holders(keys: i64, teams: i64) -> String {
    [(keys, "Virtual Key"), (teams, "Team")]
        .into_iter()
        .filter(|(n, _)| *n > 0)
        .map(|(n, one)| format!("{n} {one}{}", if n == 1 { "" } else { "s" }))
        .collect::<Vec<_>>()
        .join(" and ")
}

/// "Delete MCP server x? 2 Virtual Keys and 1 Team lose access to its tools. ..."
fn delete_confirm(name: &str, keys: i64, teams: i64) -> String {
    let lose = if keys + teams == 0 {
        String::new()
    } else {
        format!(
            " {} {} access to its tools.",
            holders(keys, teams),
            if keys + teams == 1 { "loses" } else { "lose" }
        )
    };
    format!(
        "Delete MCP server {name}?{lose} Its tool calls stay in the log until retention removes them."
    )
}

async fn index(_: Admin, State(st): State<AppState>, Query(q): Query<IndexQuery>) -> Response {
    let mut servers = Vec::new();
    for server in tryr!(data::servers(&st.db).await) {
        let (raw, at): (String, Option<i64>) = tryr!(
            sqlx::query_as("SELECT tools_json,tools_at FROM mcp_servers WHERE id=?")
                .bind(server.id)
                .fetch_one(&st.db)
                .await
        );
        let tools: Vec<Value> = tryr!(serde_json::from_str(&raw));
        let tools = tools
            .into_iter()
            .map(|t| ToolView {
                name: t["name"].as_str().unwrap_or("").into(),
                description: t["description"].as_str().unwrap_or("").into(),
            })
            .collect();
        let fetched = at
            .and_then(|t| chrono::DateTime::from_timestamp(t, 0))
            .map(|t| t.format("%Y-%m-%d %H:%M UTC").to_string())
            .unwrap_or_default();
        let (keys, teams) = tryr!(data::grant_counts(&st.db, &server.name).await);
        let confirm = delete_confirm(&server.name, keys, teams);
        servers.push(ServerView {
            server,
            tools,
            fetched,
            confirm,
        });
    }
    let base = Base::new(&st);
    let gateway = format!(
        "{}/mcp",
        base.proxy_url
            .strip_suffix("/v1")
            .unwrap_or(&base.proxy_url)
    );
    render(ServersPage {
        base,
        servers,
        gateway,
        tested: q.tested.parse().unwrap_or(0),
    })
}
#[derive(Deserialize)]
struct ServerForm {
    name: String,
    url: String,
    auth: String,
    #[serde(default, rename = "credential_header")]
    header_name: String,
    #[serde(default)]
    secret: String,
    allow_private: Option<String>,
    enabled: Option<String>,
    /// The server name that the form was rendered with.
    expect: Option<String>,
}
/// The answer to a form of a server that was deleted, renamed or replaced.
const STALE: &str = "This MCP server changed in another tab. Reload the page and try again.";

/// The hidden `expect` field of the delete and test forms.
#[derive(Deserialize)]
struct Expect {
    expect: Option<String>,
}

async fn listed(st: &AppState, id: i64, expect: Option<&str>) -> Result<Server, Response> {
    let servers = data::servers(&st.db).await.map_err(internal)?;
    servers
        .into_iter()
        .find(|s| s.id == id && expect.is_none_or(|e| e == s.name))
        .ok_or_else(|| form_error(STALE))
}

async fn create(
    admin: Admin,
    State(st): State<AppState>,
    headers: HeaderMap,
    Form(f): Form<ServerForm>,
) -> Response {
    save(admin, &st, &headers, None, f).await
}
async fn update(
    admin: Admin,
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<i64>,
    Form(f): Form<ServerForm>,
) -> Response {
    save(admin, &st, &headers, Some(id), f).await
}
async fn save(
    Admin(account): Admin,
    st: &AppState,
    headers: &HeaderMap,
    id: Option<i64>,
    f: ServerForm,
) -> Response {
    let _lock = st.settings_write.lock().await;
    let name = f.name.trim();
    // A stale form gets this answer before any validation message.
    if let Some(id) = id
        && let Err(r) = listed(st, id, f.expect.as_deref()).await
    {
        return r;
    }
    if !data::valid_server_name(name) {
        return field_error(
            "name",
            "Use 1 to 32 letters, digits, dots, hyphens or underscores. Do not start or end with an underscore, use two underscores together, or use only dots.",
        );
    }
    let url = match upstream::valid_url(f.url.trim()) {
        Ok(u) => u,
        Err(_) => {
            return field_error(
                "url",
                "Use an HTTP or HTTPS URL without credentials or a fragment.",
            );
        }
    };
    if url.scheme() == "http" && f.allow_private.is_none() {
        return field_error(
            "url",
            "HTTP needs private network access. Use HTTPS for a public server.",
        );
    }
    if url.query().is_some() {
        return field_error(
            "url",
            "Do not put credentials or query parameters in the URL. Use a header for authentication.",
        );
    }
    if !matches!(f.auth.as_str(), "none" | "bearer" | "header") {
        return field_error("auth", "Choose a supported authentication method.");
    }
    if f.auth == "header" && !upstream::valid_header(f.header_name.trim()) {
        return field_error(
            "credential_header",
            "Enter a valid custom header name, such as X-Access-Token. Authorization and transport headers are not permitted.",
        );
    }
    let servers = tryr!(data::servers(&st.db).await);
    if id.is_none() && servers.len() >= 64 {
        return bad("The limit is 64 MCP servers.");
    }
    let old = id.and_then(|id| servers.iter().find(|s| s.id == id));
    if id.is_some() && old.is_none() {
        return form_error(STALE);
    }
    if account.role != "owner"
        && f.auth != "none"
        && f.secret.is_empty()
        && old.is_some_and(|s| {
            s.secret.is_some()
                && (upstream::valid_url(&s.url).ok().as_ref() != Some(&url)
                    || s.auth != f.auth
                    || !s.header_name.eq_ignore_ascii_case(f.header_name.trim())
                    || s.allow_private != f.allow_private.is_some())
        })
    {
        return page_error(
            StatusCode::FORBIDDEN,
            "Only an Owner can change the destination or authentication while keeping an MCP credential. Enter a new credential.",
        );
    }
    let secret = if f.auth == "none" {
        None
    } else if f.secret.is_empty() {
        old.and_then(|s| s.secret.clone())
    } else {
        if f.secret.len() > 8192 || reqwest::header::HeaderValue::from_str(&f.secret).is_err() {
            return field_error("secret", "Use a valid header value of at most 8192 bytes.");
        }
        Some(tryr!(st.secret_key.encrypt(&f.secret)))
    };
    if f.auth != "none" && secret.is_none() {
        return field_error("secret", "Enter a credential for this server.");
    }
    let query = if id.is_some() {
        "UPDATE mcp_servers SET name=?,url=?,auth=?,header_name=?,secret=?,allow_private=?,enabled=?,tools_json='[]',tools_at=NULL WHERE id=?"
    } else {
        "INSERT INTO mcp_servers(name,url,auth,header_name,secret,allow_private,enabled,id) VALUES(?,?,?,?,?,?,?,?)"
    };
    let renamed = old.map(|s| s.name.as_str()).filter(|old| *old != name);
    let mut tx = tryr!(crate::db::begin_write(&st.db, "mcp_server_save").await);
    let result = sqlx::query(query)
        .bind(name)
        .bind(url.as_str())
        .bind(&f.auth)
        .bind(f.header_name.trim())
        .bind(secret)
        .bind(f.allow_private.is_some())
        .bind(f.enabled.is_some())
        .bind(id)
        .execute(&mut *tx)
        .await;
    let inserted = match result {
        Ok(r) => r.last_insert_rowid(),
        Err(e) => {
            let e: anyhow::Error = e.into();
            if is_unique_violation(&e) {
                return field_error("name", "This MCP server name is in use. Use another name.");
            }
            return internal(e);
        }
    };
    let mut message =
        format!("MCP server {name} saved. Run a connection test to update the tool list.");
    if let Some(old) = renamed {
        let (keys, teams) = tryr!(data::grant_counts(&mut *tx, old).await);
        tryr!(data::rename_grants(&mut tx, old, name).await);
        if keys + teams > 0 {
            message.push_str(&format!(
                " Access grants of {} now use the new name.",
                holders(keys, teams)
            ));
        }
    }
    tryr!(tx.commit().await);
    saved(
        &back_to(
            headers,
            "/admin/mcp",
            &format!("mcp-{}", id.unwrap_or(inserted)),
        ),
        &message,
    )
}
async fn delete(
    _: Admin,
    State(st): State<AppState>,
    Path(id): Path<i64>,
    Form(f): Form<Expect>,
) -> Response {
    let _lock = st.settings_write.lock().await;
    let mut tx = tryr!(crate::db::begin_write(&st.db, "mcp_server_delete").await);
    let name: Option<String> = tryr!(
        sqlx::query_scalar(
            "DELETE FROM mcp_servers WHERE id=?1 AND (?2 IS NULL OR name=?2) RETURNING name"
        )
        .bind(id)
        .bind(f.expect)
        .fetch_optional(&mut *tx)
        .await
    );
    let Some(name) = name else {
        return form_error(STALE);
    };
    tryr!(data::remove_grants(&mut tx, &name).await);
    tryr!(tx.commit().await);
    saved(
        "/admin/mcp",
        &format!(
            "MCP server {name} and its access grants deleted. Its tool calls stay in the log."
        ),
    )
}
async fn test(
    _: Admin,
    State(st): State<AppState>,
    Path(id): Path<i64>,
    Form(f): Form<Expect>,
) -> Response {
    let server = match listed(&st, id, f.expect.as_deref()).await {
        Ok(server) => server,
        Err(r) => return r,
    };
    match Connection::default().tools(&st, &server).await {
        Ok(tools) => {
            tryr!(data::cache_tools(&st, id, &tools).await);
            saved(
                &format!("/admin/mcp?tested={id}#mcp-{id}"),
                &format!(
                    "Connection test of {} passed. {} tool{} found.",
                    server.name,
                    tools.len(),
                    if tools.len() == 1 { "" } else { "s" }
                ),
            )
        }
        Err(e) => form_error(format!(
            "Connection test failed: {}. Check the URL, network access and credentials.",
            e.0
        )),
    }
}

#[derive(Deserialize)]
struct AccessForm {
    mcp_all: Option<String>,
    #[serde(default)]
    mcp_allow: String,
}
async fn key_access(
    _: Admin,
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<i64>,
    Form(f): Form<AccessForm>,
) -> Response {
    save_access(&st, &headers, "virtual_keys", id, f).await
}
async fn team_access(
    _: Admin,
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<i64>,
    Form(f): Form<AccessForm>,
) -> Response {
    save_access(&st, &headers, "teams", id, f).await
}
async fn save_access(
    st: &AppState,
    headers: &HeaderMap,
    table: &str,
    id: i64,
    f: AccessForm,
) -> Response {
    if f.mcp_allow.len() > 32768 {
        return field_error("mcp_allow", "Choose fewer MCP tools.");
    }
    let choices = tryr!(choices(st).await);
    let patterns: Vec<String> = f
        .mcp_allow
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect();
    if patterns.len() > 256
        || patterns
            .iter()
            .any(|s| !choices.iter().any(|c| &c.name == s))
    {
        return field_error(
            "mcp_allow",
            "Choose MCP servers or tools from the list. Run a connection test if a tool is missing.",
        );
    }
    let (name, page, row) = if table == "teams" {
        ("name", "/admin/teams", "t")
    } else {
        ("COALESCE(NULLIF(label,''),prefix)", "/admin/keys", "k")
    };
    let changed: Option<String> = tryr!(
        sqlx::query_scalar(&format!(
            "UPDATE {table} SET mcp_all=?,mcp_allow=? WHERE id=? RETURNING {name}"
        ))
        .bind(f.mcp_all.is_some())
        .bind(tryr!(serde_json::to_string(&patterns)))
        .bind(id)
        .fetch_optional(&st.db)
        .await
    );
    let Some(changed) = changed else {
        return bad("Reload the page. This Virtual Key or Team no longer exists.");
    };
    let kind = if table == "teams" {
        "Team"
    } else {
        "Virtual Key"
    };
    saved(
        &back_to(headers, page, &format!("{row}{id}")),
        &format!("MCP access of {kind} {changed} saved."),
    )
}
async fn choices(st: &AppState) -> anyhow::Result<Vec<pickers::Choice>> {
    let mut choices = Vec::new();
    for server in data::servers(&st.db).await? {
        let make = |name: String, detail: String| pickers::Choice {
            name,
            label: String::new(),
            id: None,
            detail,
            tag: "",
            scope: String::new(),
        };
        choices.push(make(
            format!("{}/*", server.name),
            "All tools on this server".into(),
        ));
        let raw: String = sqlx::query_scalar("SELECT tools_json FROM mcp_servers WHERE id=?")
            .bind(server.id)
            .fetch_one(&st.db)
            .await?;
        for tool in serde_json::from_str::<Vec<Value>>(&raw)? {
            if let Some(name) = tool["name"].as_str() {
                choices.push(make(
                    format!("{}/{name}", server.name),
                    tool["description"].as_str().unwrap_or("").into(),
                ));
            }
        }
    }
    Ok(choices)
}
#[derive(Template)]
#[template(path = "entity_options.html")]
struct Options {
    hits: Vec<pickers::Choice>,
}
async fn search(
    _: Admin,
    State(st): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<PageQuery>,
) -> Response {
    let text = q.q.chars().take(200).collect::<String>().to_lowercase();
    let mut hits = tryr!(choices(&st).await);
    hits.retain(|h| {
        h.name.to_lowercase().contains(&text) || h.detail.to_lowercase().contains(&text)
    });
    // Exact names first, then prefixes: a strict picker must offer the name
    // that was typed, also when many others contain it.
    if !text.is_empty() {
        hits.sort_by_cached_key(|h| {
            let name = h.name.to_lowercase();
            let tool = name.split_once('/').map_or("", |(_, tool)| tool);
            if name == text || tool == text {
                0
            } else if name.starts_with(&text) || tool.starts_with(&text) {
                1
            } else {
                2
            }
        });
    }
    let count = hits.len();
    hits.truncate(20);
    let html = headers.contains_key("hx-request")
        || headers
            .get(header::ACCEPT)
            .and_then(|h| h.to_str().ok())
            .is_some_and(|h| h.contains("text/html"));
    let mut r = if html {
        render(Options { hits })
    } else {
        axum::Json(hits).into_response()
    };
    r.headers_mut()
        .insert("x-total-count", HeaderValue::from(count));
    r.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    r.headers_mut()
        .insert(header::VARY, HeaderValue::from_static("Accept, HX-Request"));
    r
}

#[derive(sqlx::FromRow)]
struct CallView {
    id: i64,
    ts_ms: i64,
    key_name: String,
    user_name: String,
    key_label: Option<String>,
    user_known: Option<String>,
    server: String,
    tool: String,
    status: String,
    latency_ms: i64,
    error_class: String,
}
impl CallView {
    fn time(&self) -> String {
        chrono::DateTime::from_timestamp_millis(self.ts_ms)
            .map(|t| t.format("%Y-%m-%d %H:%M:%S").to_string())
            .unwrap_or_default()
    }
    /// The log filtered by a server or tool name.
    fn filtered(&self, value: &str) -> String {
        search_link("/admin/mcp/log", value)
    }
    /// The Virtual Keys page finds keys by label and User name.
    fn key_link(&self) -> Option<String> {
        let label = self.key_label.as_deref().filter(|l| !l.is_empty())?;
        Some(search_link("/admin/keys", label))
    }
    fn user_link(&self) -> Option<String> {
        Some(search_link("/admin/users", self.user_known.as_deref()?))
    }
}
fn search_link(page: &str, q: &str) -> String {
    crate::pagination::link(page, &[("q", Some(q.to_owned()))])
}
#[derive(Template)]
#[template(path = "mcp_log.html")]
struct LogPage {
    base: Base,
    calls: Vec<CallView>,
    pager: Pager,
    retention: data::LogRetention,
}
async fn log(
    _: Admin,
    State(st): State<AppState>,
    OriginalUri(uri): OriginalUri,
    Query(q): Query<PageQuery>,
) -> Response {
    let mut query = sqlx::QueryBuilder::new(
        "SELECT c.*,COALESCE(NULLIF(k.label,''),k.prefix,CAST(c.key_id AS TEXT)) AS key_name,COALESCE(u.name,CAST(c.user_id AS TEXT)) AS user_name,k.label AS key_label,u.name AS user_known FROM mcp_calls c LEFT JOIN virtual_keys k ON k.id=c.key_id LEFT JOIN users u ON u.id=c.user_id WHERE 1=1",
    );
    if !q.q.is_empty() {
        let columns = ["c.server", "c.tool", "k.label", "k.prefix", "u.name"];
        for (i, column) in columns.iter().enumerate() {
            query
                .push(if i == 0 { " AND (" } else { " OR " })
                .push(format!("instr(lower({column}),lower("))
                .push_bind(q.q.clone())
                .push("))>0");
        }
        query.push(")");
    }
    q.keyset_desc(&mut query, "c.id");
    let rows = tryr!(query.build_query_as::<CallView>().fetch_all(&st.db).await);
    let page = crate::pagination::Page::new(rows, &q, |c| c.id);
    let mut pager = Pager::keyset(&uri.to_string(), &q, &page);
    pager.search_label = "Search server, tool, key or User";
    render(LogPage {
        base: Base::new(&st),
        calls: page.items,
        pager,
        retention: tryr!(data::LogRetention::load(&st.db).await),
    })
}

#[derive(Deserialize)]
struct RetentionForm {
    days: i64,
    max_rows: i64,
}
async fn retention(_: Admin, State(st): State<AppState>, Form(f): Form<RetentionForm>) -> Response {
    if !(1..=3650).contains(&f.days) {
        return field_error("days", "Use 1 to 3650 days for the MCP call log.");
    }
    if !(1..=1_000_000).contains(&f.max_rows) {
        return field_error("max_rows", "Use 1 to 1000000 rows for the MCP call log.");
    }
    let _lock = st.settings_write.lock().await;
    let mut tx = tryr!(crate::db::begin_write(&st.db, "mcp_retention_settings").await);
    for (key, value) in [("mcp_retention_days", f.days), ("mcp_max_rows", f.max_rows)] {
        tryr!(sqlx::query("INSERT INTO settings(key,value) VALUES(?,?) ON CONFLICT(key) DO UPDATE SET value=excluded.value")
            .bind(key).bind(value.to_string()).execute(&mut *tx).await);
    }
    tryr!(tx.commit().await);
    saved("/admin/mcp/log", "MCP call log retention saved.")
}
