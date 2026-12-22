//! Audit at the dashboard boundary. Never copy request bodies or secret columns.
use super::*;
use serde_json::{Value, json};

/// JSON fields allowed in Route, Card and runtime-setting snapshots. Unknown
/// fields are dropped, so a new secret field is private by default.
fn public_json(value: Value) -> Value {
    const FIELDS: &[&str] = &[
        "name",
        "strategy",
        "deployments",
        "provider",
        "model",
        "weight",
        "fallbacks",
        "session_affinity",
        "upstream_timeout_secs",
        "reserve_output_tokens",
        "session_days",
        "mode",
        "router",
        "failure_threshold",
        "cooldown_secs",
        "max_attempts",
        "session_affinity_ttl_secs",
        "session_affinity_capacity",
        "input",
        "output",
        "cache_read",
        "cache_write_5m",
        "cache_write_1h",
        "image_input",
        "image_output",
        "base",
        "tiers",
        "above_input_tokens",
        "rates",
        "kind",
        "markup_bp",
        // Route response cache and semantic cache settings.
        "cache",
        "semantic",
        "enabled",
        "ttl_secs",
        "scope",
        "embedding_model",
        "threshold",
        "max_chars",
        "max_vectors",
        "timeout_ms",
    ];
    match value {
        Value::Object(map) => Value::Object(
            map.into_iter()
                .filter(|(k, _)| FIELDS.contains(&k.as_str()))
                .map(|(k, v)| (k, public_json(v)))
                .collect(),
        ),
        Value::Array(values) => Value::Array(values.into_iter().map(public_json).collect()),
        v => v,
    }
}

/// Rule names, ids and actions. Conditions can hold header values and reject
/// messages are free text, so both are only counted.
fn rule_summary(rules: &Value) -> Value {
    let action = |action: &Value| {
        json!({
            "type": action["type"],
            "route": action["route"],
            "deployments": action["deployments"].as_array().map(Vec::len),
        })
    };
    let rules = rules.as_array().map(Vec::as_slice).unwrap_or_default();
    rules
        .iter()
        .map(|rule| {
            let conditions = rule["conditions"].as_object().map_or(0, |c| {
                c.values()
                    .filter(|v| !v.is_null() && v.as_str() != Some(""))
                    .count()
            });
            json!({
                "id": rule["id"],
                "name": rule["name"],
                "enabled": rule["enabled"],
                "no_fallback": rule["no_fallback"],
                "conditions": conditions,
                "action": action(&rule["action"]),
                "canary_percent_bp": rule["canary"]["percent_bp"],
                "canary_action": rule["canary"].is_object().then(|| action(&rule["canary"]["action"])),
            })
        })
        .collect()
}

/// Run a query that returns one JSON object per row.
async fn objects(st: &AppState, sql: &str) -> anyhow::Result<Value> {
    let values: Vec<String> = sqlx::query_scalar(sql).fetch_all(&st.db).await?;
    Ok(Value::Array(
        values
            .iter()
            .map(|v| serde_json::from_str(v))
            .collect::<Result<_, _>>()?,
    ))
}

async fn rows(st: &AppState, table: &str, fields: &[&str], extra: &str) -> anyhow::Result<Value> {
    // All SQL fragments come from the static allowlists below, never the request.
    let columns = fields
        .iter()
        .map(|f| format!("'{f}',{f}"))
        .collect::<Vec<_>>()
        .join(",");
    let mut values = objects(
        st,
        &format!("SELECT json_object({columns}) FROM {table} {extra}"),
    )
    .await?;
    for row in values.as_array_mut().into_iter().flatten() {
        for field in ["config_json", "spec", "runtime"] {
            if let Some(value) = row.get_mut(field) {
                *value = public_json(serde_json::from_str(value.as_str().unwrap_or("null"))?);
            }
        }
        if let Some(value) = row.get_mut("rules") {
            *value = rule_summary(&serde_json::from_str(value.as_str().unwrap_or("[]"))?);
        }
    }
    Ok(values)
}
async fn snapshot(st: &AppState, target: &str) -> anyhow::Result<String> {
    let mut value = serde_json::Map::new();
    macro_rules! table { ($table:expr, [$($field:expr),*], $extra:expr) => {
        value.insert($table.into(),rows(st,$table,&[$($field),*],$extra).await?);
    }; }
    match target {
        "exporters" => {
            table!(
                "exporters",
                [
                    "id",
                    "name",
                    "kind",
                    "site",
                    "repo_id",
                    "spans",
                    "metrics",
                    "enabled",
                    "sample_rate",
                    "include_bodies",
                    "tag_allowlist",
                    "batch_size",
                    "interval_ms",
                    "allow_private"
                ],
                "ORDER BY id"
            );
        }
        "hooks" => {
            table!(
                "hooks",
                [
                    "id",
                    "name",
                    "pre_request",
                    "post_response",
                    "event",
                    "include_bodies",
                    "timeout_ms",
                    "fail_closed",
                    "enabled",
                    "allow_private",
                    "priority"
                ],
                "ORDER BY id"
            );
            table!(
                "hook_attachments",
                ["id", "hook_id", "route", "team_id", "key_id", "global"],
                "ORDER BY id"
            );
        }
        "users" => {
            table!(
                "users",
                [
                    "id",
                    "name",
                    "team_id",
                    "budget_micros",
                    "budget_period",
                    "rpm_limit",
                    "tpm_limit",
                    "disabled"
                ],
                "ORDER BY id"
            );
        }
        "teams" => {
            table!(
                "teams",
                [
                    "id",
                    "name",
                    "budget_micros",
                    "budget_period",
                    "mcp_all",
                    "mcp_allow"
                ],
                "ORDER BY id"
            );
        }
        "keys" => {
            table!(
                "virtual_keys",
                [
                    "id",
                    "user_id",
                    "label",
                    "allowed_models",
                    "allowed_providers",
                    "rpm_limit",
                    "tpm_limit",
                    "budget_micros",
                    "budget_period",
                    "expires_at",
                    "revoked_at",
                    "capture_bodies",
                    "mcp_all",
                    "mcp_allow"
                ],
                "ORDER BY id"
            );
        }
        "providers" => {
            table!(
                "providers",
                [
                    "name",
                    "kind",
                    "auth",
                    "include_usage",
                    "key_header",
                    "project_id",
                    "region",
                    "preset"
                ],
                "ORDER BY name"
            );
            table!(
                "oauth_credentials",
                ["provider", "flow"],
                "ORDER BY provider,flow"
            );
            let counts:Vec<(String,i64,bool)>=sqlx::query_as("SELECT name,json_array_length(keys_json),bedrock_credentials IS NOT NULL FROM providers ORDER BY name").fetch_all(&st.db).await?;
            value.insert("credential_metadata".into(), json!(counts));
        }
        "routes" => {
            table!(
                "routes",
                ["name", "config_json", "capture_bodies", "rules"],
                "ORDER BY name"
            );
        }
        "models" => {
            table!(
                "models",
                [
                    "id",
                    "name",
                    "provider",
                    "aliases",
                    "models_dev_provider",
                    "models_dev_model",
                    "cost_pinned",
                    "context_tokens",
                    "max_output_tokens"
                ],
                "ORDER BY id"
            );
            table!(
                "cards",
                ["id", "model_id", "team_id", "kind", "spec", "source"],
                "ORDER BY id"
            );
        }
        "mcp" => {
            // No URL and no credential: only the URL scheme names the transport.
            value.insert(
                "mcp_servers".into(),
                objects(st, "SELECT json_object('id',id,'name',name,'enabled',enabled,'transport',substr(url,1,instr(url,':')-1),'auth',auth,'allow_private',allow_private,'tools',json_array_length(tools_json)) FROM mcp_servers ORDER BY id").await?,
            );
            table!(
                "settings",
                ["key", "value"],
                "WHERE key IN ('mcp_retention_days','mcp_max_rows') ORDER BY key"
            );
        }
        "guardrails" => {
            value.insert(
                "guardrail_sets".into(),
                objects(st, "SELECT json_object('id',id,'name',name,'enabled',enabled,'rules',json_array_length(rules),'fail_closed',fail_closed,'max_text_bytes',max_text_bytes) FROM guardrail_sets ORDER BY id").await?,
            );
            table!(
                "guardrail_attachments",
                ["id", "set_id", "route", "team_id", "key_id"],
                "ORDER BY id"
            );
        }
        "reprice" => {
            let counts:(i64,i64,i64,i64)=sqlx::query_as("SELECT count(*),coalesce(sum(unpriced),0),coalesce(sum(price_micros),0),coalesce(sum(cost_micros),0) FROM ledger").fetch_one(&st.db).await?;
            value.insert("ledger_totals".into(), json!(counts));
        }
        "login" | "logout" => {
            let counts: Vec<(Option<i64>, i64)> = sqlx::query_as(
                "SELECT account_id,count(*) FROM sessions GROUP BY account_id ORDER BY account_id",
            )
            .fetch_all(&st.db)
            .await?;
            value.insert("sessions".into(), json!(counts));
        }
        _ => {
            table!(
                "admin_accounts",
                ["id", "username", "role", "session_version"],
                "ORDER BY id"
            );
            table!(
                "alert_webhooks",
                ["id", "host", "format", "enabled"],
                "ORDER BY id"
            );
            // Only these scalar settings and the explicitly scrubbed runtime
            // document can enter the log. URLs, tokens and hashes cannot.
            table!(
                "settings",
                ["key", "value"],
                "WHERE key IN ('default_markup_bp','audit_retention_days','models_dev_enabled','alert_thresholds') ORDER BY key"
            );
            let runtime = crate::settings::value(&st.db, "runtime_settings")
                .await?
                .unwrap_or_else(|| "null".into());
            value.insert(
                "runtime".into(),
                public_json(serde_json::from_str(&runtime)?),
            );
        }
    }
    Ok(serde_json::to_string(&value)?)
}

/// Find the affected identity for forms whose URL has no path ID.
fn changed_id(target: &str, before: &str, after: &str) -> Option<String> {
    let (table, key) = match target {
        "users" => ("users", "id"),
        "teams" => ("teams", "id"),
        "keys" => ("virtual_keys", "id"),
        "models" => ("models", "id"),
        "providers" => ("providers", "name"),
        "routes" => ("routes", "name"),
        "accounts" => ("admin_accounts", "id"),
        "alerts" => ("alert_webhooks", "id"),
        "hooks" => ("hooks", "id"),
        "exporters" => ("exporters", "id"),
        "mcp" => ("mcp_servers", "id"),
        "guardrails" => ("guardrail_sets", "id"),
        _ => return None,
    };
    let before: Value = serde_json::from_str(before).ok()?;
    let after: Value = serde_json::from_str(after).ok()?;
    fn keyed<'a>(rows: &'a [Value], key: &str) -> std::collections::BTreeMap<String, &'a Value> {
        rows.iter()
            .filter_map(|row| {
                row.get(key).map(|id| {
                    (
                        id.as_str()
                            .map(str::to_owned)
                            .unwrap_or_else(|| id.to_string()),
                        row,
                    )
                })
            })
            .collect()
    }
    let before = keyed(before.get(table)?.as_array()?, key);
    let after = keyed(after.get(table)?.as_array()?, key);
    let ids: std::collections::BTreeSet<String> = before
        .keys()
        .chain(after.keys())
        .filter(|id| before.get(*id) != after.get(*id))
        .cloned()
        .collect();
    if ids.len() == 1 {
        ids.into_iter().next()
    } else {
        None
    }
}

pub(super) async fn run(
    st: &AppState,
    req: Request,
    next: Next,
    account: Option<crate::admin::Account>,
) -> Response {
    let matched = req
        .extensions()
        .get::<axum::extract::MatchedPath>()
        .map(|p| p.as_str())
        .unwrap_or("unknown")
        .to_owned();
    let path = req.uri().path();
    let target = if matched.starts_with("/admin/settings/exporters") {
        "exporters"
    } else if matched.starts_with("/admin/settings/accounts") {
        "accounts"
    } else if matched.starts_with("/admin/settings/alerts") {
        "alerts"
    } else if path == "/setup" {
        "setup"
    } else {
        path.split('/').nth(2).unwrap_or("dashboard")
    }
    .to_owned();
    let id = matched
        .split('/')
        .zip(path.split('/'))
        .find_map(|(pattern, value)| pattern.starts_with('{').then(|| value.to_owned()))
        .unwrap_or_default();
    let action = format!("{} {matched}", req.method());
    let scope = if matched == "/admin/settings/models-dev/refresh" {
        "models"
    } else {
        &target
    };
    let before = tryr!(snapshot(st, scope).await);
    if target == "login" || target == "setup" {
        // Authentication failures do not mutate dashboard state. Do not let
        // an unauthenticated flood fill the durable audit log.
        let response = next.run(req).await;
        if let Some(account) = response.extensions().get::<crate::admin::Account>() {
            let after = tryr!(snapshot(st, scope).await);
            tryr!(sqlx::query("INSERT INTO admin_audit(account_id,account,action,target_type,target_id,summary,before_json,after_json) VALUES(?,?,?,?,?,?,?,?)")
                .bind(account.id).bind(&account.username).bind(&action).bind(&target).bind(account.id.to_string()).bind(if target=="login" {"Local password login succeeded."} else {"Setup completed."}).bind(&before).bind(after).execute(&st.db).await);
        }
        return response;
    }
    // Reserve a durable entry before dispatch. A crash leaves an explicit
    // interrupted entry instead of silently losing the dashboard operation.
    let audit_id=tryr!(sqlx::query("INSERT INTO admin_audit(account_id,account,action,target_type,target_id,summary,before_json,after_json) VALUES(?,?,?,?,?,'Started; outcome not recorded.',?,'null')")
        .bind(account.as_ref().map(|a|a.id)).bind(account.as_ref().map_or("anonymous",|a|a.username.as_str()))
        .bind(&action).bind(&target).bind(&id).bind(&before).execute(&st.db).await).last_insert_rowid();
    let response = next.run(req).await;
    let account = response
        .extensions()
        .get::<crate::admin::Account>()
        .or(account.as_ref());
    let after = tryr!(snapshot(st, scope).await);
    let id = if id.is_empty() {
        changed_id(&target, &before, &after).unwrap_or_default()
    } else {
        id
    };
    let summary = format!(
        "HTTP {}. {}",
        response.status().as_u16(),
        if before == after {
            "No public fields changed; secrets are omitted."
        } else {
            "Public fields changed; secrets are omitted."
        }
    );
    tryr!(
        sqlx::query(
            "UPDATE admin_audit SET account_id=?,account=?,summary=?,after_json=?,target_id=? WHERE id=?"
        )
        .bind(account.map(|a| a.id))
        .bind(account.map_or("anonymous", |a| a.username.as_str()))
        .bind(summary)
        .bind(after)
        .bind(id)
        .bind(audit_id)
        .execute(&st.db)
        .await
    );
    response
}

/// Every value arrives as text, so that the page can name a bad one.
#[derive(Default, Deserialize)]
pub(super) struct AuditQuery {
    #[serde(default)]
    account: String,
    #[serde(default)]
    action: String,
    #[serde(default)]
    target: String,
    #[serde(default)]
    since: String,
    #[serde(default)]
    until: String,
    #[serde(default)]
    limit: String,
    #[serde(default)]
    before: String,
    #[serde(default)]
    after: String,
}
impl AuditQuery {
    fn filtered(&self) -> bool {
        [
            &self.account,
            &self.action,
            &self.target,
            &self.since,
            &self.until,
        ]
        .into_iter()
        .any(|v| !v.is_empty())
    }
    fn page(&self) -> Result<PageQuery, &'static str> {
        let number = |v: &str, error: &'static str| {
            (!v.is_empty())
                .then(|| v.parse::<i64>().map_err(|_| error))
                .transpose()
        };
        Ok(PageQuery {
            limit: number(
                &self.limit,
                "Page size must be a whole number from 1 to 200.",
            )?
            .or(Some(25)),
            before: number(
                &self.before,
                "The page position \"before\" must be a number.",
            )?,
            after: number(&self.after, "The page position \"after\" must be a number.")?,
            ..Default::default()
        })
    }
}
/// A UTC date and time of a `datetime-local` filter.
fn filter_time(value: &str) -> Result<Option<i64>, ()> {
    if value.is_empty() {
        return Ok(None);
    }
    chrono::NaiveDateTime::parse_from_str(value, "%Y-%m-%dT%H:%M")
        .map(|d| Some(d.and_utc().timestamp()))
        .map_err(|_| ())
}
#[derive(sqlx::FromRow)]
struct AuditRow {
    id: i64,
    time: i64,
    account: String,
    action: String,
    target_type: String,
    target_id: String,
    summary: String,
    before_json: String,
    after_json: String,
    /// "users 3 name: \"a\" -> \"b\"", one line per changed public field.
    #[sqlx(skip)]
    changes: Vec<String>,
}
impl AuditRow {
    fn result(&self) -> &str {
        self.summary.split('.').next().unwrap_or(&self.summary)
    }
    fn stamp(&self) -> String {
        chrono::DateTime::from_timestamp(self.time, 0)
            .map(|d| d.format("%Y-%m-%d %H:%M:%S UTC").to_string())
            .unwrap_or_default()
    }
    fn account_link(&self) -> String {
        filter_link("account", &self.account)
    }
    fn target_link(&self) -> String {
        if self.target_id.is_empty() {
            filter_link("target", &self.target_type)
        } else {
            filter_link(
                "target",
                &format!("{}/{}", self.target_type, self.target_id),
            )
        }
    }
    /// List the changed fields and indent the JSON. Equal documents are not
    /// shown: they are cleared.
    fn prepare(&mut self) {
        if self.before_json == self.after_json {
            self.before_json.clear();
            self.after_json.clear();
            return;
        }
        let before = serde_json::from_str::<Value>(&self.before_json);
        let after = serde_json::from_str::<Value>(&self.after_json);
        // `null` after is an operation that did not report its outcome.
        if let (Ok(before), Ok(after)) = (&before, &after)
            && !before.is_null()
            && !after.is_null()
        {
            diff("", before, after, &mut self.changes);
        }
        for (text, value) in [
            (&mut self.before_json, before),
            (&mut self.after_json, after),
        ] {
            if let Some(pretty) = value
                .ok()
                .and_then(|v| serde_json::to_string_pretty(&v).ok())
            {
                *text = pretty;
            }
        }
    }
}
fn filter_link(name: &str, value: &str) -> String {
    crate::pagination::link("/admin/audit", &[(name, Some(value.to_owned()))])
}

/// Rows of an unordered snapshot collection, by their identity. None when
/// the identities are not unique.
fn keyed(value: &Value) -> Option<std::collections::BTreeMap<String, &Value>> {
    let text = |v: &Value| {
        v.as_str()
            .map(str::to_owned)
            .unwrap_or_else(|| v.to_string())
    };
    let rows = value.as_array()?;
    let map = rows
        .iter()
        .map(|row| {
            let id = ["id", "name", "key", "provider"]
                .iter()
                .find_map(|k| row.get(k))?;
            let mut id = text(id);
            // One Provider can hold a login of each flow.
            if let Some(flow) = row.get("flow") {
                id = format!("{id} {}", text(flow));
            }
            Some((id, row))
        })
        .collect::<Option<std::collections::BTreeMap<_, _>>>()?;
    (map.len() == rows.len()).then_some(map)
}
fn diff(path: &str, before: &Value, after: &Value, out: &mut Vec<String>) {
    if before == after {
        return;
    }
    let join = |key: &str| {
        if path.is_empty() {
            key.to_owned()
        } else {
            format!("{path} {key}")
        }
    };
    if let (Value::Object(a), Value::Object(b)) = (before, after) {
        let names: std::collections::BTreeSet<&String> = a.keys().chain(b.keys()).collect();
        for name in names {
            diff(
                &join(name),
                a.get(name).unwrap_or(&Value::Null),
                b.get(name).unwrap_or(&Value::Null),
                out,
            );
        }
    } else if let (Value::Array(a), Value::Array(b)) = (before, after)
        // The order of these decides dispatch: compare them by position.
        && (path.ends_with(" deployments") || path.ends_with(" rules"))
    {
        for i in 0..a.len().max(b.len()) {
            let at = join(&(i + 1).to_string());
            match (a.get(i), b.get(i)) {
                (Some(x), Some(y)) => diff(&at, x, y, out),
                (Some(_), None) => out.push(format!("{at}: removed")),
                _ => out.push(format!("{at}: added")),
            }
        }
    } else if let (Some(a), Some(b)) = (keyed(before), keyed(after)) {
        let ids: std::collections::BTreeSet<&String> = a.keys().chain(b.keys()).collect();
        for id in ids {
            match (a.get(id), b.get(id)) {
                (Some(x), Some(y)) => diff(&join(id), x, y, out),
                (Some(_), None) => out.push(format!("{}: removed", join(id))),
                _ => out.push(format!("{}: added", join(id))),
            }
        }
    } else {
        out.push(format!("{path}: {before} -> {after}"));
    }
}

#[derive(Template)]
#[template(path = "audit.html")]
struct AuditPage {
    base: Base,
    rows: Vec<AuditRow>,
    q: AuditQuery,
    limit: i64,
    filtered: bool,
    /// Label and address of each quick range.
    ranges: [(&'static str, String); 3],
    pager: Pager,
}

pub(super) async fn page(
    _: Admin,
    State(st): State<AppState>,
    OriginalUri(uri): OriginalUri,
    Query(q): Query<AuditQuery>,
) -> Response {
    let bad_filter = |message: &str| {
        page_error_with(
            StatusCode::BAD_REQUEST,
            "The filter was not applied",
            message,
            ("/admin/audit", "Clear filters"),
        )
    };
    let paging = match q.page() {
        Ok(paging) => paging,
        Err(message) => return bad_filter(message),
    };
    let Ok(since) = filter_time(&q.since) else {
        return bad_filter(
            "From (UTC) is not a date and time. Use a value such as 2026-01-31T14:30.",
        );
    };
    let Ok(until) = filter_time(&q.until) else {
        return bad_filter(
            "Until (UTC) is not a date and time. Use a value such as 2026-01-31T14:30.",
        );
    };
    let mut query = sqlx::QueryBuilder::new(
        "SELECT id,time,account,action,target_type,target_id,summary,before_json,after_json FROM admin_audit WHERE 1=1",
    );
    if !q.account.is_empty() {
        query.push(" AND account=").push_bind(&q.account);
    }
    if !q.action.is_empty() {
        query
            .push(" AND instr(action,")
            .push_bind(&q.action)
            .push(")>0");
    }
    if !q.target.is_empty() {
        query
            .push(" AND (target_type=")
            .push_bind(&q.target)
            .push(" OR target_id=")
            .push_bind(&q.target)
            .push(" OR target_type||'/'||target_id=")
            .push_bind(&q.target)
            .push(")");
    }
    if let Some(since) = since {
        query.push(" AND time>=").push_bind(since);
    }
    // The filter has minutes: the whole end minute counts.
    if let Some(until) = until {
        query.push(" AND time<").push_bind(until.saturating_add(60));
    }
    paging.keyset_desc(&mut query, "id");
    let rows = tryr!(query.build_query_as::<AuditRow>().fetch_all(&st.db).await);
    let mut page = crate::pagination::Page::new(rows, &paging, |r| r.id);
    let pager = Pager::keyset(&uri.to_string(), &paging, &page);
    page.items.iter_mut().for_each(AuditRow::prepare);
    let now = chrono::Utc::now();
    let ranges = [("Today", 0), ("Last 7 days", 6), ("Last 30 days", 29)].map(|(label, days)| {
        let since = (now - chrono::Duration::days(days))
            .format("%Y-%m-%dT00:00")
            .to_string();
        (label, filter_link("since", &since))
    });
    render(AuditPage {
        base: Base::new(&st),
        rows: page.items,
        limit: paging.limit(),
        filtered: q.filtered(),
        ranges,
        q,
        pager,
    })
}
#[derive(Deserialize)]
pub(super) struct RetentionForm {
    days: i64,
}
pub(super) async fn retention(
    _: Admin,
    State(st): State<AppState>,
    Form(f): Form<RetentionForm>,
) -> Response {
    if !(1..=36500).contains(&f.days) {
        return bad("Use 1 to 36500 days for audit retention.");
    }
    tryr!(crate::settings::put(&st.db, "audit_retention_days", &f.days.to_string()).await);
    saved("/admin/settings#audit", "Audit retention saved.")
}
