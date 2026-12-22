//! Structured hook management. Saved secrets are never read back into a page.
use super::*;
use crate::hooks::Hook;

pub(super) fn router() -> Router<AppState> {
    Router::new()
        .route("/admin/hooks", get(page).post(save))
        .route("/admin/hooks/{id}/delete", post(delete))
        .route("/admin/hooks/{id}/rotate", post(rotate))
        .route("/admin/hooks/{id}/attach", post(attach))
        .route("/admin/hooks/attachments/{id}/delete", post(detach))
        .route("/admin/hooks/{id}/test", post(test))
}
/// The answer to a form of a hook that was deleted, renamed or replaced.
const STALE: &str = "This hook changed in another tab. Reload the page and try again.";

#[derive(sqlx::FromRow)]
struct Attachment {
    id: i64,
    hook_id: i64,
    target: String,
    /// The page of the target, or empty for Global.
    href: String,
}
impl Hook {
    fn is_attached(&self, attachments: &[Attachment]) -> bool {
        attachments.iter().any(|a| a.hook_id == self.id)
    }
}
/// The hidden `expect` field: the name that the form was rendered with.
#[derive(Deserialize)]
struct Expect {
    expect: Option<String>,
}
/// The hook that a form names, or the stale-form error.
async fn listed(st: &AppState, id: i64, expect: Option<&str>) -> Result<Hook, Response> {
    let hook: Option<Hook> = sqlx::query_as("SELECT * FROM hooks WHERE id=?")
        .bind(id)
        .fetch_optional(&st.db)
        .await
        .map_err(|e| internal(e.into()))?;
    hook.filter(|h| expect.is_none_or(|e| e == h.name))
        .ok_or_else(|| form_error(STALE))
}
/// The page that shows the hook `id`.
#[derive(Deserialize)]
struct Created {
    created: Option<i64>,
}
#[derive(Template)]
#[template(path = "hooks.html")]
struct Page {
    base: Base,
    hooks: Vec<Hook>,
    attachments: Vec<Attachment>,
    routes: Option<Vec<db::ControlChoice>>,
    teams: Option<Vec<db::ControlChoice>>,
    key_choices: Vec<(i64, String)>,
    pager: Pager,
}
async fn page(
    _: Admin,
    State(st): State<AppState>,
    OriginalUri(uri): OriginalUri,
    Query(mut q): Query<PageQuery>,
    Query(Created { created }): Query<Created>,
) -> Response {
    // The link on the secret page names a hook, not a page. Pager links
    // set `page`, which then wins.
    if let (Some(id), None) = (created, q.page) {
        let before: i64 = tryr!(
            sqlx::query_scalar("SELECT count(*) FROM hooks h JOIN hooks n ON n.id=? WHERE (h.priority,h.name) < (n.priority,n.name)")
                .bind(id)
                .fetch_one(&st.db)
                .await
        );
        q.page = Some(before / q.limit() + 1);
    }
    let mut hooks: Vec<Hook> = tryr!(
        sqlx::query_as("SELECT * FROM hooks ORDER BY priority,name LIMIT ? OFFSET ?")
            .bind(q.limit() + 1)
            .bind(q.offset())
            .fetch_all(&st.db)
            .await
    );
    let pager = Pager::offset(&uri.to_string(), &q, hooks.len());
    hooks.truncate(q.limit() as usize);
    let attachments = tryr!(sqlx::query_as("SELECT a.id,a.hook_id,CASE WHEN a.global=1 THEN 'Global' WHEN a.route IS NOT NULL THEN 'Route: '||a.route WHEN a.team_id IS NOT NULL THEN 'Team: '||t.name ELSE 'Virtual Key: '||k.label||' (#'||k.id||')' END AS target,CASE WHEN a.route IS NOT NULL THEN '/admin/routes#r-'||a.route WHEN a.team_id IS NOT NULL THEN '/admin/teams' WHEN a.key_id IS NOT NULL THEN '/admin/keys' ELSE '' END AS href FROM hook_attachments a JOIN hooks h ON h.id=a.hook_id LEFT JOIN teams t ON t.id=a.team_id LEFT JOIN virtual_keys k ON k.id=a.key_id WHERE h.id IN (SELECT id FROM hooks ORDER BY priority,name LIMIT ? OFFSET ?) ORDER BY a.id")
        .bind(q.limit()).bind(q.offset()).fetch_all(&st.db).await);
    render(Page {
        base: Base::new(&st),
        hooks,
        attachments,
        routes: tryr!(db::small_choices(&st.db, "routes").await),
        teams: tryr!(db::small_choices(&st.db, "teams").await),
        key_choices: guardrails::key_choices(tryr!(db::list_keys(&st.db).await)),
        pager,
    })
}
#[derive(Default, Deserialize)]
#[serde(default)]
struct HookForm {
    id: Option<i64>,
    expect: Option<String>,
    name: String,
    url: String,
    pre_request: String,
    post_response: String,
    event: String,
    include_bodies: String,
    timeout_ms: Option<i64>,
    fail_closed: String,
    enabled: String,
    allow_private: String,
    priority: Option<i64>,
}
async fn save(
    _: Admin,
    State(st): State<AppState>,
    headers: HeaderMap,
    Form(f): Form<HookForm>,
) -> Response {
    let name = f.name.trim();
    if name.is_empty() || name.len() > 100 || name.chars().any(char::is_control) {
        return field_error(
            "name",
            "Use a name with 1 to 100 bytes and no control characters.",
        );
    }
    if f.pre_request.is_empty() && f.post_response.is_empty() && f.event.is_empty() {
        return field_error("pre_request", "Select at least one stage.");
    }
    let timeout = f.timeout_ms.unwrap_or(2000);
    if !(1..=30000).contains(&timeout) {
        return field_error("timeout_ms", "Use a timeout from 1 to 30000 ms.");
    }
    let url = match reqwest::Url::parse(f.url.trim()) {
        Ok(v) => v,
        Err(_) => return field_error("url", "Use a valid HTTPS URL."),
    };
    let old = match f.id {
        Some(id) => match listed(&st, id, f.expect.as_deref()).await {
            Ok(hook) => Some(hook),
            Err(r) => return r,
        },
        None => None,
    };
    // A hook must be easy to disable when its host is gone: an unchanged URL
    // of a disabled hook is not resolved. Enabling resolves it again.
    let disabling = f.enabled.is_empty() && old.as_ref().is_some_and(|h| h.url == url.as_str());
    if !disabling
        && crate::secrets::adapters::webhook_client(&url, !f.allow_private.is_empty(), &st.egress)
            .await
            .is_err()
    {
        return field_error(
            "url",
            "URL denied. Use HTTPS. For a private address, select \"Allow private addresses and private HTTP\".",
        );
    }
    let new = f.id.is_none();
    // A reload of the one-time secret page sends the create form again.
    if new
        && let Some(id) = tryr!(
            sqlx::query_scalar::<_, i64>("SELECT id FROM hooks WHERE name=?")
                .bind(name)
                .fetch_optional(&st.db)
                .await
        )
    {
        let message = format!("A hook named {name} already exists.");
        return if headers.contains_key("hx-request") {
            field_error(
                "name",
                format!("{message} Find it in the list, or use another name."),
            )
        } else {
            page_error_with(
                StatusCode::BAD_REQUEST,
                "The hook already exists",
                &message,
                (
                    &format!("/admin/hooks?created={id}#hook-{id}"),
                    "Go to the hook",
                ),
            )
        };
    }
    if new
        && tryr!(
            sqlx::query_scalar::<_, i64>("SELECT count(*) FROM hooks")
                .fetch_one(&st.db)
                .await
        ) >= 64
    {
        return form_error("At most 64 hooks can be stored. Delete an unused hook first.");
    }
    let secret = crate::hooks::new_secret();
    let encrypted = tryr!(st.secret_key.encrypt(&secret));
    let result = if let Some(old) = &old {
        sqlx::query("UPDATE hooks SET name=?,url=?,pre_request=?,post_response=?,event=?,include_bodies=?,timeout_ms=?,fail_closed=?,enabled=?,allow_private=?,priority=? WHERE id=? AND name=?")
            .bind(name).bind(url.as_str()).bind(!f.pre_request.is_empty()).bind(!f.post_response.is_empty()).bind(!f.event.is_empty())
            .bind(!f.include_bodies.is_empty()).bind(timeout).bind(!f.fail_closed.is_empty()).bind(!f.enabled.is_empty())
            .bind(!f.allow_private.is_empty()).bind(f.priority.unwrap_or(0)).bind(old.id).bind(&old.name).execute(&st.db).await
    } else {
        sqlx::query("INSERT INTO hooks(name,url,pre_request,post_response,event,include_bodies,timeout_ms,fail_closed,enabled,allow_private,priority,secret) VALUES(?,?,?,?,?,?,?,?,?,?,?,?)")
            .bind(name).bind(url.as_str()).bind(!f.pre_request.is_empty()).bind(!f.post_response.is_empty()).bind(!f.event.is_empty())
            .bind(!f.include_bodies.is_empty()).bind(timeout).bind(!f.fail_closed.is_empty()).bind(!f.enabled.is_empty())
            .bind(!f.allow_private.is_empty()).bind(f.priority.unwrap_or(0)).bind(encrypted).execute(&st.db).await
    };
    let result = match result {
        Ok(r) => r,
        Err(e) => {
            let e = e.into();
            return if is_unique_violation(&e) {
                field_error("name", "This hook name is in use. Use another name.")
            } else {
                internal(e)
            };
        }
    };
    if new {
        secret_response(&st, result.last_insert_rowid(), &secret)
    } else if result.rows_affected() == 0 {
        form_error(STALE)
    } else {
        let id = old.map_or(0, |h| h.id);
        saved(
            &back_to(&headers, "/admin/hooks", &format!("hook-{id}")),
            &format!("Hook {name} saved."),
        )
    }
}
#[derive(Template)]
#[template(path = "hook_secret.html")]
struct SecretPage<'a> {
    base: Base,
    id: i64,
    secret: &'a str,
}
fn secret_response(st: &AppState, id: i64, secret: &str) -> Response {
    let mut r = render(SecretPage {
        base: Base::new(st),
        id,
        secret,
    });
    r.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    r.headers_mut().insert(
        "x-content-type-options",
        HeaderValue::from_static("nosniff"),
    );
    r
}
async fn delete(
    _: Admin,
    State(st): State<AppState>,
    Path(id): Path<i64>,
    Form(f): Form<Expect>,
) -> Response {
    let name: Option<String> = tryr!(
        sqlx::query_scalar(
            "DELETE FROM hooks WHERE id=?1 AND (?2 IS NULL OR name=?2) RETURNING name"
        )
        .bind(id)
        .bind(f.expect)
        .fetch_optional(&st.db)
        .await
    );
    let Some(name) = name else {
        return form_error(STALE);
    };
    saved("/admin/hooks", &format!("Hook {name} deleted."))
}
async fn rotate(
    _: Admin,
    State(st): State<AppState>,
    Path(id): Path<i64>,
    Form(f): Form<Expect>,
) -> Response {
    let secret = crate::hooks::new_secret();
    let result = tryr!(
        sqlx::query("UPDATE hooks SET secret=?1 WHERE id=?2 AND (?3 IS NULL OR name=?3)")
            .bind(tryr!(st.secret_key.encrypt(&secret)))
            .bind(id)
            .bind(f.expect)
            .execute(&st.db)
            .await
    );
    if result.rows_affected() == 0 {
        return form_error(STALE);
    }
    secret_response(&st, id, &secret)
}
#[derive(Default, Deserialize)]
#[serde(default)]
struct AttachForm {
    expect: Option<String>,
    route_name: String,
    team_name: String,
    key_id: String,
    global: String,
}
async fn attach(
    _: Admin,
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<i64>,
    Form(f): Form<AttachForm>,
) -> Response {
    let route = f.route_name.trim();
    let team = f.team_name.trim();
    let key = f.key_id.trim();
    let global = !f.global.is_empty();
    if [!route.is_empty(), !team.is_empty(), !key.is_empty(), global]
        .into_iter()
        .filter(|v| *v)
        .count()
        != 1
    {
        return form_error("Select exactly one target.");
    }
    let team_id: Option<i64> = if team.is_empty() {
        None
    } else {
        let found = tryr!(
            sqlx::query_scalar("SELECT id FROM teams WHERE name=?")
                .bind(team)
                .fetch_optional(&st.db)
                .await
        );
        if found.is_none() {
            return field_error("team_name", "Select a listed Team.");
        }
        found
    };
    let key_id = if key.is_empty() {
        None
    } else {
        match key.parse::<i64>() {
            Ok(v) => Some(v),
            Err(_) => return field_error("key_id", "Select a listed Virtual Key."),
        }
    };
    if let Some(key_id) = key_id
        && !tryr!(guardrails::active_key(&st.db, key_id).await)
    {
        return field_error("key_id", "Select a listed Virtual Key.");
    }
    // One statement: the hook cannot change between the check and the write.
    let done = sqlx::query(
        "INSERT INTO hook_attachments(hook_id,route,team_id,key_id,global) SELECT h.id,?2,?3,?4,?5 FROM hooks h WHERE h.id=?1 AND (?6 IS NULL OR h.name=?6)",
    )
    .bind(id)
    .bind((!route.is_empty()).then_some(route))
    .bind(team_id)
    .bind(key_id)
    .bind(global)
    .bind(f.expect)
    .execute(&st.db)
    .await;
    // The posted target field, and the target as a message names it.
    let (field, target) = if global {
        ("global", "all requests (Global)".to_owned())
    } else if !route.is_empty() {
        ("route_name", format!("Route {route}"))
    } else if let Some(key_id) = key_id {
        ("key_id", format!("Virtual Key #{key_id}"))
    } else {
        ("team_name", format!("Team {team}"))
    };
    match done {
        Ok(done) if done.rows_affected() == 0 => form_error(STALE),
        Ok(_) => {
            let hook = match listed(&st, id, None).await {
                Ok(hook) => hook,
                Err(r) => return r,
            };
            saved(
                &back_to(&headers, "/admin/hooks", &format!("hook-{id}")),
                &format!("Hook {} attached to {target}.", hook.name),
            )
        }
        Err(e) => {
            if is_unique_violation(&e.into()) {
                field_error(
                    field,
                    "This hook is already attached to that target. Select another target.",
                )
            } else {
                field_error(field, "Select a listed Route, Team or Virtual Key.")
            }
        }
    }
}
async fn detach(
    _: Admin,
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<i64>,
    Form(f): Form<Expect>,
) -> Response {
    let found: Option<(i64, String, String)> = tryr!(
        sqlx::query_as("SELECT a.hook_id,h.name,CASE WHEN a.global=1 THEN 'Global' WHEN a.route IS NOT NULL THEN 'Route '||a.route WHEN a.team_id IS NOT NULL THEN 'Team '||(SELECT name FROM teams WHERE id=a.team_id) ELSE 'Virtual Key #'||a.key_id END FROM hook_attachments a JOIN hooks h ON h.id=a.hook_id WHERE a.id=?")
            .bind(id)
            .fetch_optional(&st.db)
            .await
    );
    let Some((hook_id, name, target)) = found else {
        return form_error(STALE);
    };
    if f.expect.is_some_and(|e| e != name) {
        return form_error(STALE);
    }
    tryr!(
        sqlx::query("DELETE FROM hook_attachments WHERE id=? AND hook_id=?")
            .bind(id)
            .bind(hook_id)
            .execute(&st.db)
            .await
    );
    saved(
        &back_to(&headers, "/admin/hooks", &format!("hook-{hook_id}")),
        &format!("Attachment {target} of hook {name} deleted."),
    )
}
#[derive(Deserialize)]
struct TestForm {
    expect: Option<String>,
    stage: String,
}
async fn test(
    _: Admin,
    State(st): State<AppState>,
    Path(id): Path<i64>,
    headers: HeaderMap,
    Form(f): Form<TestForm>,
) -> Response {
    let hook = match listed(&st, id, f.expect.as_deref()).await {
        Ok(hook) => hook,
        Err(r) => return r,
    };
    if !hook.stage(&f.stage) {
        return field_error("stage", "Select a stage enabled on this hook.");
    }
    let data = sample(&hook, &f.stage);
    let call = crate::hooks::call(&st, &hook, &f.stage, &crate::hooks::new_secret(), data).await;
    let value = serde_json::json!({"status":call.status,"latency_ms":call.ms,"outcome":call.outcome,"decision":call.decision});
    // Scripts get the JSON; the dashboard gets it with a sentence.
    if !headers.contains_key("hx-request") {
        return axum::Json(value).into_response();
    }
    render(TestResult {
        ok: call.decision.is_some(),
        reason: reason(&hook, &f.stage, &call),
        json: tryr!(serde_json::to_string_pretty(&value)),
    })
}

#[derive(Template)]
#[template(path = "hook_test.html")]
struct TestResult {
    ok: bool,
    reason: String,
    json: String,
}
/// One sentence about the result of a signed sample.
fn reason(hook: &Hook, stage: &str, call: &crate::hooks::Call) -> String {
    match call.status {
        Some(status) if call.decision.is_some() && stage == "event" => {
            format!("The receiver answered {status} and accepted the event.")
        }
        Some(status) if call.decision.is_some() => {
            format!("The receiver answered {status} with a valid decision.")
        }
        _ if call.outcome.ends_with("timeout") => {
            format!("No answer within {} ms.", hook.timeout_ms)
        }
        Some(status @ 200..300) => {
            format!("The receiver answered {status}, but the response is not a valid decision.")
        }
        Some(status) => {
            format!("The receiver answered {status}. A 2xx status is necessary.")
        }
        None => "No connection.".into(),
    }
}
/// The `data` of a signed sample: the live envelope with fictitious values.
fn sample(hook: &Hook, stage: &str) -> serde_json::Value {
    use serde_json::json;
    let body = json!({"model":"sample","messages":[{"role":"user","content":"Hook test"}]});
    let request = json!({"endpoint":"chat_completions","route":"sample","model":"sample","body":body,"key_id":0,"team_id":null,"user":"sample","metadata":{}});
    let response = json!({"choices":[{"message":{"role":"assistant","content":"Hook test"}}]});
    let mut data = match stage {
        "pre_request" => request,
        "post_response" => crate::hooks::response_data(&request, &response, 200),
        _ => {
            let entry = db::NewEntry {
                semantic_cache_hit: false,
                semantic_cache_embed: false,
                route_rule: None,
                cache_hit: false,
                ts_ms: db::now_ms(),
                user_id: 0,
                key_id: 0,
                team_id: None,
                provider: "sample".into(),
                subscription: false,
                endpoint: "chat_completions".into(),
                requested_model: Some("sample".into()),
                model: Some("sample".into()),
                status: 200,
                streamed: false,
                usage: Default::default(),
                reported_cost_micros: None,
                quote: Default::default(),
                estimated: false,
                latency_ms: 0,
                ttft_ms: None,
                client_aborted: false,
                provider_key: None,
                attempts: 1,
                session_affinity: None,
            };
            let mut data = crate::hooks::event_data(0, &entry);
            if hook.include_bodies {
                crate::hooks::event_bodies(&mut data, &body, Some(response));
            }
            data
        }
    };
    data["test"] = true.into();
    data
}
