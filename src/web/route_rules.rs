//! A structured rule list. Form order is rule order; IDs survive moves and saves.
use super::settings::STALE_ROUTE;
use super::*;
use crate::route_rules::{Action, Canary, Conditions, Rule};
use std::collections::BTreeMap;

pub(super) fn router() -> Router<AppState> {
    Router::new().route("/admin/routes/{name}/rules", post(save))
}

#[derive(Clone, Default)]
struct Row {
    key: String,
    fields: BTreeMap<String, Vec<String>>,
}
impl Row {
    fn summary_fields(&self) -> Vec<(&'static str, String)> {
        [
            ("key_id", "Virtual Key id"),
            ("user_id", "User id"),
            ("team_id", "Team id"),
            ("header_name", "Header name"),
            ("header_op", "Header operator"),
            ("header_value", "Header value"),
            ("model", "Requested model"),
            ("model_op", "Model operator"),
            ("endpoint", "Endpoint"),
            ("format", "Client format"),
            ("stream", "Stream"),
            ("min_tokens", "Minimum input tokens"),
            ("max_tokens", "Maximum input tokens"),
            ("has_tools", "Has tools"),
            ("has_images", "Has images"),
            ("deployments", "Deployment set"),
            ("target_route", "Target Route"),
            ("message", "Rejection message"),
            ("no_fallback", "No Fallback"),
            ("canary_action", "Canary action"),
            ("canary_deployments", "Canary Deployment set"),
            ("canary_route", "Canary Route"),
        ]
        .into_iter()
        .filter(|(field, _)| {
            !self.value(field).is_empty()
                && !(*field == "header_op" && self.value("header_name").is_empty())
                && !(*field == "model_op" && self.value("model").is_empty())
                && !(field.starts_with("canary_") && self.value("canary_percent").is_empty())
        })
        .map(|(field, label)| {
            let values = &self.fields[field];
            let text = if field.ends_with("deployments") {
                // Stored as JSON pairs; show them as `provider / model`.
                values
                    .iter()
                    .map(|v| match serde_json::from_str::<(String, String)>(v) {
                        Ok((p, m)) => format!("{p} / {m}"),
                        Err(_) => v.clone(),
                    })
                    .collect::<Vec<_>>()
                    .join(", ")
            } else {
                values.join(", ")
            };
            (label, text)
        })
        .collect()
    }
    fn value(&self, field: &str) -> &str {
        self.fields
            .get(field)
            .and_then(|v| v.first())
            .map(String::as_str)
            .unwrap_or_default()
    }
    fn selected(&self, field: &str, value: &str) -> bool {
        self.fields
            .get(field)
            .is_some_and(|vs| vs.iter().any(|v| v == value))
    }
    fn put(&mut self, field: &str, value: impl ToString) {
        self.fields.insert(field.into(), vec![value.to_string()]);
    }
    fn blank(key: usize) -> Self {
        let mut row = Self {
            key: key.to_string(),
            ..Default::default()
        };
        for (field, value) in [
            ("enabled", "on"),
            ("action", "deployments"),
            ("canary_action", "deployments"),
            ("header_op", "equals"),
            ("model_op", "equals"),
        ] {
            row.put(field, value);
        }
        row
    }
    fn from_rule(key: usize, rule: &Rule) -> anyhow::Result<Self> {
        let mut row = Self::blank(key);
        row.put("id", &rule.id);
        row.put("name", &rule.name);
        row.put("enabled", if rule.enabled { "on" } else { "off" });
        row.put("no_fallback", if rule.no_fallback { "on" } else { "off" });
        if let serde_json::Value::Object(fields) = serde_json::to_value(&rule.conditions)? {
            for (field, value) in fields {
                if !value.is_null() {
                    row.put(
                        &field,
                        value
                            .as_str()
                            .map(str::to_owned)
                            .unwrap_or_else(|| value.to_string()),
                    );
                }
            }
        }
        row.set_action(&rule.action, false)?;
        if let Some(canary) = &rule.canary {
            row.put(
                "canary_percent",
                format!("{}.{:02}", canary.percent_bp / 100, canary.percent_bp % 100),
            );
            row.put("salt", &canary.salt);
            row.set_action(&canary.action, true)?;
        }
        Ok(row)
    }
    fn set_action(&mut self, action: &Action, canary: bool) -> anyhow::Result<()> {
        match action {
            Action::Deployments { deployments } => {
                self.put(
                    if canary { "canary_action" } else { "action" },
                    "deployments",
                );
                self.fields.insert(
                    if canary {
                        "canary_deployments"
                    } else {
                        "deployments"
                    }
                    .into(),
                    deployments
                        .iter()
                        .map(serde_json::to_string)
                        .collect::<Result<_, _>>()?,
                );
            }
            Action::Route { route } => {
                self.put(if canary { "canary_action" } else { "action" }, "route");
                self.put(
                    if canary {
                        "canary_route"
                    } else {
                        "target_route"
                    },
                    route,
                );
            }
            Action::Reject { message } => {
                self.put("action", "reject");
                self.put("message", message);
            }
        }
        Ok(())
    }
}

fn rows(pairs: Vec<(String, String)>) -> anyhow::Result<Vec<Row>> {
    let mut rows: Vec<Row> = Vec::new();
    for (key, value) in pairs {
        let Some((n, field)) = key
            .strip_prefix("rule[")
            .and_then(|k| k.split_once("]["))
            .and_then(|(n, f)| Some((n, f.strip_suffix(']')?)))
        else {
            continue;
        };
        anyhow::ensure!(
            n.len() <= 6 && n.bytes().all(|c| c.is_ascii_digit()),
            "Use valid rule rows."
        );
        let pos = if let Some(pos) = rows.iter().position(|r| r.key == n) {
            pos
        } else {
            anyhow::ensure!(rows.len() < 64, "Use at most 32 rules.");
            rows.push(Row {
                key: n.into(),
                ..Default::default()
            });
            rows.len() - 1
        };
        rows[pos]
            .fields
            .entry(field.into())
            .or_default()
            .push(value);
    }
    Ok(rows)
}

#[derive(Template)]
#[template(path = "route_rules.html")]
pub(super) struct Editor {
    route: String,
    rows: Vec<Row>,
    keys: Vec<(String, String)>,
    users: Vec<(String, String)>,
    teams: Vec<(String, String)>,
    routes: Vec<String>,
    deployments: Vec<(String, String)>,
    error: String,
    /// Digest of the stored Route that this form was drawn from.
    rev: String,
}
/// The digest of a Route configuration and its rules.
async fn revision(st: &AppState, route: &str) -> anyhow::Result<Option<String>> {
    let row: Option<(String, String)> =
        sqlx::query_as("SELECT config_json,rules FROM routes WHERE name=?")
            .bind(route)
            .fetch_optional(&st.db)
            .await?;
    Ok(row.map(|(config, rules)| super::settings::rev(&[&config, &rules])))
}
impl Editor {
    fn label<'a>(&self, choices: &'a [(String, String)], id: &'a str) -> &'a str {
        choices
            .iter()
            .find(|(key, _)| key == id)
            .map_or(id, |(_, label)| label.as_str())
    }
    pub(super) async fn load(st: &AppState, route: &str) -> anyhow::Result<Self> {
        let rev = revision(st, route)
            .await?
            .ok_or_else(|| anyhow::anyhow!("Route not found."))?;
        let rules = crate::route_rules::load(&st.db, route).await?;
        let mut rows = rules
            .iter()
            .enumerate()
            .map(|(i, r)| Row::from_rule(i, r))
            .collect::<anyhow::Result<Vec<_>>>()?;
        rows.push(Row::blank(rows.len()));
        let table = st.router_table();
        let route_cfg = table
            .routes
            .iter()
            .find(|r| r.name == route)
            .ok_or_else(|| anyhow::anyhow!("Route not found."))?;
        Ok(Self {
            route:route.into(),rows,error:String::new(),rev,
            keys:sqlx::query_as("SELECT CAST(k.id AS TEXT),u.name || ' / ' || CASE k.label WHEN '' THEN k.prefix || '…' ELSE k.label || ' (' || k.prefix || '…)' END FROM virtual_keys k JOIN users u ON u.id=k.user_id ORDER BY u.name,k.id LIMIT 200").fetch_all(&st.db).await?,
            users:sqlx::query_as("SELECT CAST(id AS TEXT),name FROM users ORDER BY name LIMIT 200").fetch_all(&st.db).await?,
            teams:sqlx::query_as("SELECT CAST(id AS TEXT),name FROM teams ORDER BY name LIMIT 200").fetch_all(&st.db).await?,
            routes:table.routes.iter().map(|r|r.name.clone()).collect(),
            deployments:route_cfg.deployments.iter().map(|d|Ok((serde_json::to_string(&(&d.provider,&d.model))?,format!("{} / {}",d.provider,d.model)))).collect::<anyhow::Result<_>>()?,
        })
    }
}

#[derive(Template)]
#[template(path = "route_rule_error.html")]
struct ErrorPage {
    base: Base,
    editor: String,
}

async fn save(
    _: Admin,
    State(st): State<AppState>,
    Path(name): Path<String>,
    headers: HeaderMap,
    Form(pairs): Form<Vec<(String, String)>>,
) -> Response {
    let _guard = st.settings_write.lock().await;
    let submitted = pairs
        .iter()
        .find(|(k, _)| k == "rev")
        .map(|(_, v)| v.clone());
    let rows = match rows(pairs) {
        Ok(r) => r,
        Err(e) => return form_error(e),
    };
    let Some(current) = tryr!(revision(&st, &name).await) else {
        return form_error("Route not found.");
    };
    let existing = tryr!(crate::route_rules::load(&st.db, &name).await);
    let table = st.router_table();
    let Some(route) = table.routes.iter().find(|r| r.name == name) else {
        return form_error("Route not found.");
    };
    let result = if submitted.as_ref().is_some_and(|rev| rev != &current) {
        Err(RuleError::general(STALE_ROUTE))
    } else {
        match parse(&rows, &existing, &table, route) {
            Ok(rules) => match tryr!(check_stored(&st, &name, &rows, &rules).await) {
                Ok(()) => Ok(rules),
                Err(e) => Err(e),
            },
            Err(e) => Err(e),
        }
    };
    let rules = match result {
        Ok(rules) => rules,
        Err(e) => {
            if headers.get("hx-request").is_some_and(|v| v == "true") {
                return match e.field {
                    Some(field) => field_error(&field, e.message),
                    None => form_error(e.message),
                };
            }
            let mut editor = tryr!(Editor::load(&st, &name).await);
            editor.rows = rows;
            editor.error = e.message;
            // A second submit of the stale page stays refused.
            if let Some(rev) = submitted {
                editor.rev = rev;
            }
            let page = ErrorPage {
                base: Base::new(&st),
                editor: tryr!(editor.render()),
            };
            return (StatusCode::BAD_REQUEST, render(page)).into_response();
        }
    };
    let raw = tryr!(serde_json::to_string(&rules));
    tryr!(
        sqlx::query("UPDATE routes SET rules=? WHERE name=?")
            .bind(raw)
            .bind(&name)
            .execute(&st.db)
            .await
    );
    saved(
        &back_to(&headers, "/admin/routes", &format!("r-{name}")),
        &format!("Route {name} rules saved."),
    )
}

/// A refused rule list: the message and the form field that it is about.
struct RuleError {
    field: Option<String>,
    message: String,
}
impl RuleError {
    fn general(message: impl Into<String>) -> Self {
        Self {
            field: None,
            message: message.into(),
        }
    }
    /// An error of one rule: `rule[2][model]`, "Rule 3 (pilot): ...".
    fn at(row: &Row, field: &str, message: impl std::fmt::Display) -> Self {
        let number = row.key.parse::<usize>().map_or(0, |n| n + 1);
        let name = row.value("name").trim();
        let name = if name.is_empty() {
            String::new()
        } else {
            format!(" ({name})")
        };
        Self {
            field: Some(format!("rule[{}][{field}]", row.key)),
            message: format!("Rule {number}{name}: {message}"),
        }
    }
}

/// A blank name is allowed only on a new row that has no settings.
fn untouched(row: &Row) -> bool {
    let blank = Row::blank(0);
    row.value("id").is_empty()
        && row.fields.iter().all(|(field, values)| {
            matches!(field.as_str(), "id" | "name" | "enabled" | "remove")
                || values
                    .iter()
                    .all(|v| v.is_empty() || v == blank.value(field))
        })
}

/// The checks that need the stored records: identities and the Route graph.
async fn check_stored(
    st: &AppState,
    name: &str,
    rows: &[Row],
    rules: &[Rule],
) -> anyhow::Result<Result<(), RuleError>> {
    let kept: Vec<&Row> = rows
        .iter()
        .filter(|r| r.value("remove") != "on" && !r.value("name").trim().is_empty())
        .collect();
    for (row, rule) in kept.iter().zip(rules) {
        for (id, field, noun, sql) in [
            (
                rule.conditions.key_id,
                "key_id",
                "Virtual Key",
                "SELECT EXISTS(SELECT 1 FROM virtual_keys WHERE id=?)",
            ),
            (
                rule.conditions.user_id,
                "user_id",
                "User",
                "SELECT EXISTS(SELECT 1 FROM users WHERE id=?)",
            ),
            (
                rule.conditions.team_id,
                "team_id",
                "Team",
                "SELECT EXISTS(SELECT 1 FROM teams WHERE id=?)",
            ),
        ] {
            let Some(id) = id else { continue };
            let found: bool = sqlx::query_scalar(sql).bind(id).fetch_one(&st.db).await?;
            if !found {
                return Ok(Err(RuleError::at(
                    row,
                    field,
                    format!("This {noun} no longer exists. Choose another {noun} or Any."),
                )));
            }
        }
    }
    let Err(error) = crate::route_rules::validate_graph(&st.db, name, rules).await else {
        return Ok(Ok(()));
    };
    // Name the first rule that breaks the graph.
    for (i, row) in kept.iter().enumerate() {
        if crate::route_rules::validate_graph(&st.db, name, &rules[..=i])
            .await
            .is_err()
        {
            let field = if matches!(rules[i].action, Action::Route { .. }) {
                "target_route"
            } else {
                "canary_route"
            };
            return Ok(Err(RuleError::at(row, field, error)));
        }
    }
    Err(error)
}

fn parse(
    rows: &[Row],
    existing: &[Rule],
    table: &crate::routing::RouterTable,
    route: &crate::routing::Route,
) -> Result<Vec<Rule>, RuleError> {
    let mut rules: Vec<Rule> = Vec::new();
    for row in rows {
        let get = |k: &str| row.value(k);
        let fail = |field: &str, message: &str| RuleError::at(row, field, message);
        if get("remove") == "on" {
            continue;
        }
        if get("name").trim().is_empty() {
            if !untouched(row) {
                return Err(fail("name", "Enter a name for this rule."));
            }
            continue;
        }
        if rules.len() >= 32 {
            return Err(fail("name", "Use at most 32 rules."));
        }
        if get("name").len() > 80 {
            return Err(fail("name", "Use a name of at most 80 characters."));
        }
        let primary_action = action(row, false, table, route)?;
        let mut conditions = serde_json::Map::new();
        for k in [
            "key_id",
            "user_id",
            "team_id",
            "header_name",
            "header_op",
            "header_value",
            "model",
            "model_op",
            "endpoint",
            "format",
            "stream",
            "min_tokens",
            "max_tokens",
            "has_tools",
            "has_images",
        ] {
            let v = get(k);
            if v.is_empty() {
                continue;
            }
            let value: Option<serde_json::Value> = match k {
                "key_id" | "user_id" | "team_id" => v.parse::<i64>().ok().map(Into::into),
                "min_tokens" | "max_tokens" => v.parse::<u64>().ok().map(Into::into),
                "stream" | "has_tools" | "has_images" => v.parse::<bool>().ok().map(Into::into),
                _ => Some(v.into()),
            };
            let Some(value) = value else {
                return Err(fail(k, "Use a whole number, 0 or more, or a listed value."));
            };
            conditions.insert(k.into(), value);
        }
        let conditions: Conditions = serde_json::from_value(serde_json::Value::Object(conditions))
            .map_err(|_| fail("name", "Check the conditions of this rule."))?;
        conditions
            .validate()
            .map_err(|(field, message)| fail(field, message))?;
        let original = existing.iter().find(|r| r.id == get("id"));
        if !get("id").is_empty() && original.is_none() {
            return Err(fail("name", "The rule changed. Reload the Route."));
        }
        let id = original
            .map(|r| r.id.clone())
            .unwrap_or_else(|| hex::encode(rand::random::<[u8; 16]>()));
        if rules
            .iter()
            .any(|r| r.id == id || r.name == get("name").trim())
        {
            return Err(fail("name", "Use a different name for each rule."));
        }
        let canary = if get("canary_percent").is_empty() {
            None
        } else {
            let p = get("canary_percent").parse::<f64>().unwrap_or(f64::NAN);
            if !(p.is_finite()
                && (0.0..=100.0).contains(&p)
                && (p * 100.0 - (p * 100.0).round()).abs() < 0.000001)
            {
                return Err(fail(
                    "canary_percent",
                    "Use a Canary percentage from 0 to 100, with at most two decimal places.",
                ));
            }
            let salt = if get("salt").is_empty() {
                original
                    .and_then(|r| r.canary.as_ref())
                    .map(|c| c.salt.clone())
                    .unwrap_or_else(|| hex::encode(rand::random::<[u8; 16]>()))
            } else {
                get("salt").into()
            };
            if salt.len() > 128 {
                return Err(fail(
                    "salt",
                    "Use at most 128 characters for the Canary salt.",
                ));
            }
            Some(Canary {
                percent_bp: (p * 100.0).round() as u16,
                salt,
                action: action(row, true, table, route)?,
            })
        };
        rules.push(Rule {
            id,
            name: get("name").trim().into(),
            enabled: get("enabled") == "on",
            conditions,
            action: primary_action,
            no_fallback: get("no_fallback") == "on",
            canary,
        });
    }
    Ok(rules)
}
fn action(
    row: &Row,
    canary: bool,
    table: &crate::routing::RouterTable,
    route: &crate::routing::Route,
) -> Result<Action, RuleError> {
    let (kind, set, target) = if canary {
        ("canary_action", "canary_deployments", "canary_route")
    } else {
        ("action", "deployments", "target_route")
    };
    match row.value(kind) {
        "deployments" => {
            let choose = || RuleError::at(row, set, "Choose Deployments from this Route.");
            let deployments: Vec<(String, String)> = row
                .fields
                .get(set)
                .into_iter()
                .flatten()
                .filter(|v| !v.is_empty())
                .map(|v| serde_json::from_str(v))
                .collect::<Result<_, _>>()
                .map_err(|_| choose())?;
            if deployments.is_empty()
                || !deployments.iter().all(|(p, m)| {
                    route
                        .deployments
                        .iter()
                        .any(|d| &d.provider == p && &d.model == m)
                })
            {
                return Err(choose());
            }
            Ok(Action::Deployments { deployments })
        }
        "route" => {
            let name = row.value(target);
            if !table.routes.iter().any(|r| r.name == name) {
                return Err(RuleError::at(
                    row,
                    target,
                    "Choose an existing target Route.",
                ));
            }
            Ok(Action::Route { route: name.into() })
        }
        "reject" if !canary => {
            let message = row.value("message");
            if message.trim().is_empty() || message.len() > 500 {
                return Err(RuleError::at(
                    row,
                    "message",
                    "Enter a rejection message of at most 500 characters.",
                ));
            }
            Ok(Action::Reject {
                message: message.into(),
            })
        }
        _ => Err(RuleError::at(
            row,
            kind,
            "Choose a Deployment set, Route or rejection action.",
        )),
    }
}
