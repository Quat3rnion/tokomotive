//! Operator rule sets and attachments. Pasted test text is not stored.
//!
//! The rule editor posts one group of fields per rule:
//! `rule[<n>][name|kind|detector|pattern|words|whole_word|case_sensitive|action|direction|remove]`.
//! The field order is the rule order; `<n>` only groups the fields. A text
//! in `rules` (a JSON array) replaces the rows: scripts and the import box
//! use it.
use super::*;
use crate::guardrails::{
    Action, DETECTORS, Direction, Engine, Kind, MAX_COMBINED_RULES, MAX_RULES, MAX_TEXT_LIMIT,
    Rule, RuleError, RuleSet, compile_rule, valid_hook_url,
};
use std::collections::{HashMap, HashSet};

pub(super) fn router() -> Router<AppState> {
    Router::new()
        .route("/admin/guardrails", get(page).post(save))
        .route("/admin/guardrails/test", post(test))
        .route("/admin/guardrails/{id}/delete", post(delete))
        .route("/admin/guardrails/{id}/attach", post(attach))
        .route("/admin/guardrails/attachments/{id}/delete", post(detach))
}

/// Empty rows after the saved rules, for new rules without JavaScript.
const EMPTY_ROWS: usize = 2;
/// Rows that one form can send, empty rows included.
const MAX_ROWS: usize = 2 * MAX_RULES;
/// The answer to a form of a rule set that was deleted, renamed or replaced.
const STALE: &str = "This rule set changed in another tab. Reload the page and try again.";

#[derive(sqlx::FromRow)]
struct Set {
    id: i64,
    name: String,
    rules: String,
    hook_url: String,
    fail_closed: bool,
    max_text_bytes: i64,
    enabled: bool,
}
impl Set {
    fn config(&self) -> anyhow::Result<RuleSet> {
        Ok(RuleSet {
            name: self.name.clone(),
            rules: serde_json::from_str(&self.rules)?,
            hook_url: self.hook_url.clone(),
            fail_closed: self.fail_closed,
            max_text_bytes: usize::try_from(self.max_text_bytes)?,
        })
    }
}

/// A detector for the select: value, label and a one-line description.
pub(super) struct Detector {
    value: &'static str,
    label: &'static str,
    about: &'static str,
}
const DETECTOR_INFO: [Detector; 5] = [
    Detector {
        value: "email",
        label: "Email address",
        about: "Finds addresses such as name@example.com.",
    },
    Detector {
        value: "phone",
        label: "Phone number",
        about: "Finds a plus sign followed by 7 to 15 digits, such as +442079460958.",
    },
    Detector {
        value: "credit_card",
        label: "Credit card number",
        about: "Finds 13 to 19 digits that pass the Luhn check. Spaces and hyphens are allowed.",
    },
    Detector {
        value: "iban",
        label: "IBAN",
        about: "Finds bank account numbers in IBAN format that pass the checksum.",
    },
    Detector {
        value: "secret",
        label: "Secret or API key",
        about: "Finds OpenAI, Anthropic, AWS, GitHub, Slack and Google keys, private key blocks and JWTs.",
    },
];

/// One row of the rule editor: the typed values, as text.
#[derive(Clone, Default)]
pub(super) struct Row {
    /// Groups the fields of the row: `rule[<key>][...]`.
    key: String,
    name: String,
    kind: String,
    detector: String,
    pattern: String,
    /// One keyword per line.
    words: String,
    whole_word: bool,
    case_sensitive: bool,
    action: String,
    direction: String,
    remove: bool,
    /// An empty row for the no-JS form. The JS removes it.
    extra: bool,
    /// The sub-field with an error ("name", "pattern", ...), or empty.
    bad: &'static str,
}
impl Row {
    fn blank(key: usize, extra: bool) -> Self {
        Self {
            key: key.to_string(),
            kind: "detector".into(),
            action: "redact".into(),
            direction: "both".into(),
            extra,
            ..Default::default()
        }
    }
    fn from_rule(key: usize, rule: &Rule) -> Self {
        let mut row = Self {
            key: key.to_string(),
            name: rule.name.clone(),
            action: action_str(rule.action).into(),
            direction: direction_str(rule.direction).into(),
            ..Default::default()
        };
        match &rule.kind {
            Kind::Detector { detector } => {
                row.kind = "detector".into();
                row.detector = detector.clone();
            }
            Kind::Regex { pattern } => {
                row.kind = "regex".into();
                row.pattern = pattern.clone();
            }
            Kind::Keywords {
                words,
                whole_word,
                case_sensitive,
            } => {
                row.kind = "keywords".into();
                row.words = words.join("\n");
                row.whole_word = *whole_word;
                row.case_sensitive = *case_sensitive;
            }
        }
        row
    }
    /// An untouched row: it is not a rule.
    fn is_empty(&self) -> bool {
        let blank = |v: &String| v.trim().is_empty();
        // Only the field of the selected kind counts: the others are ignored.
        blank(&self.name)
            && match self.kind.as_str() {
                "detector" => blank(&self.detector),
                "regex" => blank(&self.pattern),
                "keywords" => blank(&self.words),
                _ => [&self.detector, &self.pattern, &self.words]
                    .into_iter()
                    .all(blank),
            }
    }
    fn words(&self) -> Vec<String> {
        self.words
            .lines()
            .map(str::trim)
            .filter(|w| !w.is_empty())
            .map(String::from)
            .collect()
    }
    /// The one-line description of the selected detector.
    fn about(&self) -> &'static str {
        DETECTOR_INFO
            .iter()
            .find(|d| d.value == self.detector)
            .map_or("Select a detector.", |d| d.about)
    }
}

/// The values of one rule set form: saved, or typed before an error.
pub(super) struct Editor {
    /// "new" for the add form, else the rule set id. Element ids use it.
    key: String,
    id: Option<i64>,
    /// The saved name, for the heading.
    title: String,
    /// The name that the posted form was rendered with.
    expect: Option<String>,
    name: String,
    max_text_bytes: String,
    hook_url: String,
    fail_closed: bool,
    enabled: bool,
    /// The posted value. `None` when the form has no such field: a new set is
    /// then enabled and a saved set keeps its value.
    posted_enabled: Option<bool>,
    rows: Vec<Row>,
    /// The saved rules as JSON, for export. Empty for the add form.
    json: String,
    /// The typed text of the import box.
    import: String,
    /// An error for this form, and the top-level field ("name", ...) it is about.
    error: String,
    bad: &'static str,
    /// The attachments of a saved rule set.
    attached: Vec<Attachment>,
}
impl Editor {
    fn new_set() -> Self {
        Self {
            key: "new".into(),
            id: None,
            title: String::new(),
            expect: None,
            name: String::new(),
            max_text_bytes: crate::guardrails::RuleSet::default()
                .max_text_bytes
                .to_string(),
            hook_url: String::new(),
            fail_closed: false,
            enabled: true,
            posted_enabled: None,
            rows: (0..=EMPTY_ROWS).map(|i| Row::blank(i, i > 0)).collect(),
            json: String::new(),
            import: String::new(),
            error: String::new(),
            bad: "",
            attached: vec![],
        }
    }
    fn saved(set: &Set) -> Self {
        let rules: Vec<Rule> = serde_json::from_str(&set.rules).unwrap_or_default();
        let mut rows: Vec<Row> = rules
            .iter()
            .enumerate()
            .map(|(i, r)| Row::from_rule(i, r))
            .collect();
        let n = rows.len();
        rows.extend((n..n + EMPTY_ROWS).map(|i| Row::blank(i, true)));
        Self {
            key: set.id.to_string(),
            id: Some(set.id),
            title: set.name.clone(),
            expect: None,
            name: set.name.clone(),
            max_text_bytes: set.max_text_bytes.to_string(),
            hook_url: set.hook_url.clone(),
            fail_closed: set.fail_closed,
            enabled: set.enabled,
            posted_enabled: None,
            rows,
            json: serde_json::to_string_pretty(&rules).unwrap_or_else(|_| set.rules.clone()),
            import: String::new(),
            error: String::new(),
            bad: "",
            attached: vec![],
        }
    }
    /// The external moderation URL without path and query, which can hold
    /// a credential.
    fn hook_origin(&self) -> String {
        reqwest::Url::parse(&self.hook_url)
            .map(|u| u.origin().ascii_serialization())
            .unwrap_or_default()
    }
    /// The row template for the JS: placeholders for the form and row keys.
    fn template() -> (Self, Row) {
        let mut ed = Self::new_set();
        ed.key = "__F__".into();
        ed.rows.clear();
        let mut row = Row::blank(0, false);
        row.key = "__I__".into();
        (ed, row)
    }
    /// Read the posted fields. Rows keep the order of their first field.
    fn from_pairs(pairs: Vec<(String, String)>) -> Result<Self, Response> {
        let mut ed = Self::new_set();
        ed.rows.clear();
        ed.max_text_bytes.clear();
        for (k, v) in pairs {
            match k.as_str() {
                "id" if !v.is_empty() => match v.parse() {
                    Ok(id) => {
                        ed.id = Some(id);
                        ed.key = v;
                    }
                    Err(_) => return Err(form_error("Reload the page and try again.")),
                },
                "name" => ed.name = v,
                "expect" => ed.expect = Some(v),
                "max_text_bytes" => ed.max_text_bytes = v,
                "hook_url" => ed.hook_url = v,
                "fail_closed" => ed.fail_closed = true,
                // A hidden "off" comes before the checkbox: the last one wins.
                "enabled" => {
                    ed.enabled = v != "off";
                    ed.posted_enabled = Some(ed.enabled);
                }
                "rules" => ed.import = v,
                _ => {
                    let Some((key, field)) = rule_key(&k) else {
                        continue;
                    };
                    let i = match ed.rows.iter().position(|r| r.key == key) {
                        Some(i) => i,
                        None if ed.rows.len() < MAX_ROWS => {
                            ed.rows.push(Row {
                                key: key.into(),
                                ..Default::default()
                            });
                            ed.rows.len() - 1
                        }
                        None => return Err(too_many()),
                    };
                    let row = &mut ed.rows[i];
                    match field {
                        "name" => row.name = v,
                        "kind" => row.kind = v,
                        "detector" => row.detector = v,
                        "pattern" => row.pattern = v,
                        "words" => row.words = v,
                        "whole_word" => row.whole_word = true,
                        "case_sensitive" => row.case_sensitive = true,
                        "action" => row.action = v,
                        "direction" => row.direction = v,
                        "remove" => row.remove = true,
                        _ => {}
                    }
                }
            }
        }
        Ok(ed)
    }
}

/// `rule[12][name]` -> ("12", "name").
fn rule_key(k: &str) -> Option<(&str, &str)> {
    let (key, field) = k
        .strip_prefix("rule[")?
        .strip_suffix(']')?
        .split_once("][")?;
    (!key.is_empty() && key.len() <= 4 && key.bytes().all(|b| b.is_ascii_digit()))
        .then_some((key, field))
}

fn too_many() -> Response {
    form_error(format!(
        "Use at most {MAX_RULES} rules in a rule set. Remove rules, or put them in a second rule set."
    ))
}

fn action_str(a: Action) -> &'static str {
    match a {
        Action::Block => "block",
        Action::Redact => "redact",
        Action::Log => "log",
    }
}
fn direction_str(d: Direction) -> &'static str {
    match d {
        Direction::Request => "request",
        Direction::Response => "response",
        Direction::Both => "both",
    }
}

/// A validation error: the message, and the field it is about.
struct Problem {
    /// Index in `Editor::rows`, for a row field.
    row: Option<usize>,
    field: &'static str,
    message: String,
}
impl Problem {
    fn top(field: &'static str, message: impl Into<String>) -> Self {
        Self {
            row: None,
            field,
            message: message.into(),
        }
    }
    fn row(row: usize, field: &'static str, message: impl Into<String>) -> Self {
        Self {
            row: Some(row),
            field,
            message: message.into(),
        }
    }
}

/// "Rule 2" or "Rule 2 (EMAIL)".
fn label(n: usize, name: &str) -> String {
    let name = name.trim();
    if name.is_empty() {
        format!("Rule {n}")
    } else {
        format!("Rule {n} ({name})")
    }
}

/// The form-only checks of a row, then the rule.
fn row_rule(n: usize, row: &Row) -> Result<Rule, (&'static str, String)> {
    let name = row.name.trim();
    let l = label(n, name);
    if name.is_empty() {
        return Err(("name", format!("Rule {n}: enter a name.")));
    }
    let kind = match row.kind.as_str() {
        "detector" => {
            if !DETECTORS.contains(&row.detector.as_str()) {
                return Err(("detector", format!("{l}: select a detector.")));
            }
            Kind::Detector {
                detector: row.detector.clone(),
            }
        }
        "regex" => {
            if row.pattern.is_empty() {
                return Err(("pattern", format!("{l}: enter a regex pattern.")));
            }
            Kind::Regex {
                pattern: row.pattern.clone(),
            }
        }
        "keywords" => Kind::Keywords {
            words: row.words(),
            whole_word: row.whole_word,
            case_sensitive: row.case_sensitive,
        },
        _ => return Err(("kind", format!("{l}: select Detector, Regex or Keywords."))),
    };
    let action = match row.action.as_str() {
        "block" => Action::Block,
        "redact" => Action::Redact,
        "log" => Action::Log,
        _ => return Err(("action", format!("{l}: select an action."))),
    };
    let direction = match row.direction.as_str() {
        "request" => Direction::Request,
        "response" => Direction::Response,
        "both" => Direction::Both,
        _ => return Err(("direction", format!("{l}: select a direction."))),
    };
    Ok(Rule {
        name: name.into(),
        kind,
        action,
        direction,
    })
}

/// Duplicate names and compile errors, with the same limits as the Proxy.
/// `number` gives the rule number that the page shows for a rule index.
/// Returns the index of the rule, the field and the end of the message.
fn check_rules(
    rules: &[Rule],
    number: impl Fn(usize) -> usize,
) -> Result<(), (usize, &'static str, String)> {
    for (i, rule) in rules.iter().enumerate() {
        if let Some(j) = rules[..i].iter().position(|r| r.name == rule.name) {
            return Err((
                i,
                "name",
                format!(
                    "Rule {} has the same name. Use a different name.",
                    number(j)
                ),
            ));
        }
        let keywords = matches!(rule.kind, Kind::Keywords { .. });
        if let Kind::Keywords { words, .. } = &rule.kind
            && words.is_empty()
        {
            return Err((
                i,
                "words",
                "enter at least one keyword, one per line.".into(),
            ));
        }
        if let Err(e) = compile_rule(rule) {
            let (field, text) = match e {
                RuleError::Name => (
                    "name",
                    "use a name with 1 to 100 bytes, without control characters.",
                ),
                RuleError::UnknownDetector => ("detector", "select a detector."),
                RuleError::Keywords => (
                    "words",
                    "use 1 to 256 keywords, one per line, without empty keywords.",
                ),
                RuleError::PatternTooLong | RuleError::PatternInvalid if keywords => (
                    "words",
                    "the keywords are too long together. Use fewer or shorter keywords.",
                ),
                RuleError::PatternTooLong => {
                    ("pattern", "the regex pattern is longer than 8192 bytes.")
                }
                RuleError::PatternInvalid => (
                    "pattern",
                    "the regex pattern is not valid, or it is too large. Check the brackets, parentheses, repetitions and escapes.",
                ),
                RuleError::MatchesEmpty => (
                    "pattern",
                    "the regex pattern matches empty text. Change it so that each match has at least one character.",
                ),
            };
            return Err((i, field, text.into()));
        }
    }
    Ok(())
}

/// Validate a posted form into a rule set.
fn validate(ed: &Editor) -> Result<RuleSet, Problem> {
    let name = ed.name.trim();
    if name.is_empty() || name.len() > 100 || name.chars().any(char::is_control) {
        return Err(Problem::top(
            "name",
            "Enter a rule set name with 1 to 100 bytes, without control characters.",
        ));
    }
    let rules = if ed.import.trim().is_empty() {
        let live: Vec<usize> = (0..ed.rows.len())
            .filter(|&i| !ed.rows[i].remove && !ed.rows[i].is_empty())
            .collect();
        if live.len() > MAX_RULES {
            return Err(Problem::top(
                "",
                format!(
                    "Use at most {MAX_RULES} rules in a rule set. Remove rules, or put them in a second rule set."
                ),
            ));
        }
        let mut rules = Vec::with_capacity(live.len());
        for &i in &live {
            // Rule numbers count all rows, as the legends do.
            rules.push(row_rule(i + 1, &ed.rows[i]).map_err(|(f, m)| Problem::row(i, f, m))?);
        }
        check_rules(&rules, |r| live[r] + 1).map_err(|(r, f, m)| {
            let i = live[r];
            Problem::row(i, f, format!("{}: {m}", label(i + 1, &rules[r].name)))
        })?;
        rules
    } else {
        let rules: Vec<Rule> = serde_json::from_str(&ed.import).map_err(|_| {
            Problem::top(
                "rules",
                "Use a JSON array of rules in the import box, in the format of the saved JSON. Or clear the import box to save the rules above.",
            )
        })?;
        if rules.len() > MAX_RULES {
            return Err(Problem::top(
                "rules",
                format!("Use at most {MAX_RULES} rules in the JSON."),
            ));
        }
        // The editor has one-line inputs and one keyword per line, and trims.
        for (i, rule) in rules.iter().enumerate() {
            let line_break = |v: &str| v.contains(['\n', '\r']);
            let problem = match &rule.kind {
                Kind::Regex { pattern } if line_break(pattern) => {
                    "remove the line break from the regex pattern. Use \\n to match a line break."
                }
                Kind::Keywords { words, .. }
                    if words.iter().any(|w| line_break(w) || w.trim() != w) =>
                {
                    "remove line breaks, and spaces at the start and end, from each keyword."
                }
                _ => continue,
            };
            return Err(Problem::top(
                "rules",
                format!("{} in the JSON: {problem}", label(i + 1, &rule.name)),
            ));
        }
        check_rules(&rules, |r| r + 1).map_err(|(r, _, m)| {
            Problem::top(
                "rules",
                format!("{} in the JSON: {m}", label(r + 1, &rules[r].name)),
            )
        })?;
        rules
    };
    let max_text_bytes = ed
        .max_text_bytes
        .trim()
        .parse::<usize>()
        .ok()
        .filter(|n| (1..=MAX_TEXT_LIMIT).contains(n))
        .ok_or_else(|| {
            Problem::top(
                "max_text_bytes",
                format!("Enter a Text limit from 1 to {MAX_TEXT_LIMIT} bytes."),
            )
        })?;
    let hook_url = ed.hook_url.trim();
    if !valid_hook_url(hook_url) {
        return Err(Problem::top(
            "hook_url",
            "Use an http:// or https:// External moderation URL without a user name or password, or leave it empty.",
        ));
    }
    Ok(RuleSet {
        name: name.into(),
        rules,
        hook_url: hook_url.into(),
        fail_closed: ed.fail_closed,
        max_text_bytes,
    })
}

#[derive(sqlx::FromRow)]
struct Attachment {
    id: i64,
    set_id: i64,
    target: String,
    /// The page of the target.
    href: String,
}
#[derive(Template)]
#[template(path = "guardrails.html")]
struct Page {
    base: Base,
    /// The saved rule sets, then the add form (`id` is None).
    forms: Vec<Editor>,
    tpl_ed: Editor,
    tpl_row: Row,
    detectors: &'static [Detector],
    routes: Option<Vec<db::ControlChoice>>,
    teams: Option<Vec<db::ControlChoice>>,
    key_choices: Vec<(i64, String)>,
}

/// The page, with the typed values of a failed save in its form.
async fn render_page(st: &AppState, draft: Option<Editor>) -> Response {
    let sets: Vec<Set> = tryr!(
        sqlx::query_as("SELECT * FROM guardrail_sets ORDER BY name LIMIT 64")
            .fetch_all(&st.db)
            .await
    );
    let attachments: Vec<Attachment> = tryr!(sqlx::query_as("SELECT a.id,a.set_id,CASE WHEN a.route IS NOT NULL THEN 'Route: '||a.route WHEN a.team_id IS NOT NULL THEN 'Team: '||t.name ELSE 'Virtual Key: '||k.label||' (#'||k.id||')' END AS target,CASE WHEN a.route IS NOT NULL THEN '/admin/routes#r-'||a.route WHEN a.team_id IS NOT NULL THEN '/admin/teams' ELSE '/admin/keys' END AS href FROM guardrail_attachments a LEFT JOIN teams t ON t.id=a.team_id LEFT JOIN virtual_keys k ON k.id=a.key_id WHERE a.set_id IN (SELECT id FROM guardrail_sets ORDER BY name LIMIT 64) ORDER BY a.id").fetch_all(&st.db).await);
    let mut add = Editor::new_set();
    let mut sets: Vec<Editor> = sets.iter().map(Editor::saved).collect();
    for a in attachments {
        if let Some(ed) = sets.iter_mut().find(|e| e.id == Some(a.set_id)) {
            ed.attached.push(a);
        }
    }
    if let Some(mut draft) = draft {
        match draft.id {
            None => add = draft,
            Some(id) => {
                if let Some(ed) = sets.iter_mut().find(|e| e.id == Some(id)) {
                    draft.title = std::mem::take(&mut ed.title);
                    draft.enabled = draft.posted_enabled.unwrap_or(ed.enabled);
                    draft.json = std::mem::take(&mut ed.json);
                    draft.attached = std::mem::take(&mut ed.attached);
                    *ed = draft;
                }
            }
        }
    }
    sets.push(add);
    let (tpl_ed, tpl_row) = Editor::template();
    let mut r = render(Page {
        base: Base::new(st),
        forms: sets,
        tpl_ed,
        tpl_row,
        detectors: &DETECTOR_INFO,
        routes: tryr!(db::small_choices(&st.db, "routes").await),
        teams: tryr!(db::small_choices(&st.db, "teams").await),
        key_choices: key_choices(tryr!(db::list_keys(&st.db).await)),
    });
    r.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    r
}

async fn page(_: Admin, State(st): State<AppState>) -> Response {
    render_page(&st, None).await
}

/// An error for a save: next to the field for htmx, else the page again
/// with the typed values, the message and the field marked.
async fn reject(st: &AppState, htmx: bool, mut ed: Editor, p: Problem) -> Response {
    if htmx {
        let field = match p.row {
            Some(i) => format!("rule[{}][{}]", ed.rows[i].key, p.field),
            None => p.field.to_owned(),
        };
        return if field.is_empty() {
            form_error(p.message)
        } else {
            field_error(&field, p.message)
        };
    }
    match p.row {
        Some(i) => ed.rows[i].bad = p.field,
        None => ed.bad = p.field,
    }
    ed.error = p.message;
    let mut r = render_page(st, Some(ed)).await;
    if r.status().is_success() {
        *r.status_mut() = StatusCode::BAD_REQUEST;
    }
    r
}

async fn save(
    _: Admin,
    State(st): State<AppState>,
    headers: HeaderMap,
    Form(pairs): Form<Vec<(String, String)>>,
) -> Response {
    let htmx = headers.contains_key("hx-request");
    let ed = match Editor::from_pairs(pairs) {
        Ok(ed) => ed,
        Err(r) => return r,
    };
    let set = match validate(&ed) {
        Ok(set) => set,
        Err(p) => return reject(&st, htmx, ed, p).await,
    };
    if Engine::new(vec![set.clone()]).is_err() {
        return form_error(
            "Check the rule names, patterns, detector names, text limit and hook URL. Patterns must not match empty text.",
        );
    }
    let name = set.name.as_str();
    let rules = tryr!(serde_json::to_string_pretty(&set.rules));
    let _guard = st.settings_write.lock().await;
    let mut tx = tryr!(db::begin_write(&st.db, "guardrail_set").await);
    let result = if let Some(id) = ed.id {
        let old: Option<(String, i64, bool)> = tryr!(
            sqlx::query_as(
                "SELECT name,json_array_length(rules),enabled FROM guardrail_sets WHERE id=?"
            )
            .bind(id)
            .fetch_optional(&mut *tx)
            .await
        );
        let Some((old_name, old_rules, was_enabled)) = old else {
            return form_error(STALE);
        };
        if ed.expect.as_ref().is_some_and(|e| *e != old_name) {
            return form_error(STALE);
        }
        let result = sqlx::query("UPDATE guardrail_sets SET name=?,rules=?,hook_url=?,fail_closed=?,max_text_bytes=?,enabled=? WHERE id=?").bind(name).bind(rules).bind(&set.hook_url).bind(set.fail_closed).bind(set.max_text_bytes as i64).bind(ed.posted_enabled.unwrap_or(was_enabled)).bind(id).execute(&mut *tx).await;
        // Only more rules, or a set that is enabled again, can break the
        // combined limit.
        let grows =
            set.rules.len() as i64 > old_rules || (!was_enabled && ed.posted_enabled == Some(true));
        if result.is_ok() && grows && tryr!(over_rule_limit(&mut tx, id).await) {
            // The error page reads the pool: end the write first.
            drop(tx);
            drop(_guard);
            return reject(&st, htmx, ed, Problem::top("", OVER_LIMIT)).await;
        }
        result
    } else {
        let count: i64 = tryr!(
            sqlx::query_scalar("SELECT count(*) FROM guardrail_sets")
                .fetch_one(&mut *tx)
                .await
        );
        if count >= 64 {
            return form_error("Delete a rule set before you add another. The limit is 64.");
        }
        sqlx::query("INSERT INTO guardrail_sets(name,rules,hook_url,fail_closed,max_text_bytes,enabled) VALUES(?,?,?,?,?,?)").bind(name).bind(rules).bind(&set.hook_url).bind(set.fail_closed).bind(set.max_text_bytes as i64).bind(ed.posted_enabled.unwrap_or(true)).execute(&mut *tx).await
    };
    if let Err(e) = result {
        let e = e.into();
        drop(tx);
        drop(_guard);
        return if is_unique_violation(&e) {
            reject(
                &st,
                htmx,
                ed,
                Problem::top("name", "This rule set name is in use. Use another name."),
            )
            .await
        } else {
            internal(e)
        };
    }
    let set_id = match ed.id {
        Some(id) => id,
        None => tryr!(
            sqlx::query_scalar::<_, i64>("SELECT last_insert_rowid()")
                .fetch_one(&mut *tx)
                .await
        ),
    };
    tryr!(tx.commit().await);
    let verb = if ed.id.is_some() { "saved" } else { "added" };
    let mut message = format!("Guardrail rule set {name} {verb}.");
    if set.rules.is_empty() && set.hook_url.is_empty() {
        message.push_str(" It has no rules, so it does nothing.");
    }
    saved(
        &back_to(&headers, "/admin/guardrails", &format!("set-{set_id}")),
        &message,
    )
}

const OVER_LIMIT: &str = "This change would apply more than 256 rules to one request. Remove rules, or remove an attachment of the same Route, Team or Virtual Key.";

/// set_id, route, team_id, key_id.
type AttachmentRow = (i64, Option<String>, Option<i64>, Option<i64>);

/// The rule sets of each attachment target, as one bit per set (there are at
/// most 64 sets).
struct Targets {
    /// The bit and the rule count of each set. A disabled set counts no rules.
    sets: HashMap<i64, (u64, usize)>,
    /// The set combinations of the Routes, and 0 for a request without one.
    routes: HashSet<u64>,
    teams: HashMap<i64, u64>,
    keys: HashMap<i64, u64>,
}

impl Targets {
    async fn load(c: &mut sqlx::SqliteConnection) -> anyhow::Result<Self> {
        let sizes: Vec<(i64, i64)> = sqlx::query_as(
            "SELECT id,CASE WHEN enabled THEN json_array_length(rules) ELSE 0 END FROM guardrail_sets ORDER BY id",
        )
        .fetch_all(&mut *c)
        .await?;
        let sets: HashMap<i64, (u64, usize)> = sizes
            .iter()
            .enumerate()
            .map(|(i, (id, n))| (*id, (1 << i, *n as usize)))
            .collect();
        let attachments: Vec<AttachmentRow> =
            sqlx::query_as("SELECT set_id,route,team_id,key_id FROM guardrail_attachments")
                .fetch_all(&mut *c)
                .await?;
        let (mut routes, mut teams, mut keys) = (HashMap::new(), HashMap::new(), HashMap::new());
        for (set, route, team, key) in attachments {
            let set = sets[&set].0;
            if let Some(route) = route {
                *routes.entry(route).or_insert(0) |= set;
            } else if let Some(team) = team {
                *teams.entry(team).or_insert(0) |= set;
            } else if let Some(key) = key {
                *keys.entry(key).or_insert(0) |= set;
            }
        }
        Ok(Self {
            sets,
            routes: routes.into_values().chain([0]).collect(),
            teams,
            keys,
        })
    }

    /// True when the sets of `union` have more rules than the Proxy accepts.
    fn too_many_rules(&self, union: u64) -> bool {
        self.sets
            .values()
            .filter(|(bit, _)| union & bit != 0)
            .map(|(_, n)| n)
            .sum::<usize>()
            > MAX_COMBINED_RULES
    }
}

/// True when a request that uses rule set `set_id` would combine more rules
/// than the Proxy accepts. A request has at most one Route, and the Team
/// and Virtual Key of its caller.
async fn over_rule_limit(c: &mut sqlx::SqliteConnection, set_id: i64) -> anyhow::Result<bool> {
    let t = Targets::load(c).await?;
    let mut callers: HashSet<u64> = t.teams.values().copied().chain([0]).collect();
    let live: Vec<(i64, Option<i64>)> = sqlx::query_as(
        "SELECT k.id,u.team_id FROM virtual_keys k JOIN users u ON u.id=k.user_id WHERE k.revoked_at IS NULL",
    )
    .fetch_all(&mut *c)
    .await?;
    for (key, team) in live {
        let team = team.and_then(|id| t.teams.get(&id)).copied().unwrap_or(0);
        callers.insert(team | t.keys.get(&key).copied().unwrap_or(0));
    }
    let changed = t.sets[&set_id].0;
    Ok(t.routes.iter().any(|r| {
        callers
            .iter()
            .any(|c| (r | c) & changed != 0 && t.too_many_rules(r | c))
    }))
}

/// The form error for `rule_limit_exceeded`.
pub(crate) const RULE_LIMIT_MESSAGE: &str = "This change would apply more than 256 Guardrail rules to one request. Remove rules, or remove a rule set attachment on the Guardrails page.";

/// True when a caller of Team `team_id` with Virtual Key `key_id` would
/// combine more rules than the Proxy accepts, on any Route or without one.
/// Call it in the transaction that changes the caller, before the commit.
pub(crate) async fn rule_limit_exceeded(
    c: &mut sqlx::SqliteConnection,
    team_id: Option<i64>,
    key_id: Option<i64>,
) -> anyhow::Result<bool> {
    let t = Targets::load(c).await?;
    let caller = team_id
        .and_then(|id| t.teams.get(&id))
        .copied()
        .unwrap_or(0)
        | key_id.and_then(|id| t.keys.get(&id)).copied().unwrap_or(0);
    Ok(t.routes.iter().any(|r| t.too_many_rules(r | caller)))
}

/// The first choices of a Virtual Key picker: the active keys, with the text
/// of `GET /admin/search/keys` (pickers.rs).
pub(super) fn key_choices(keys: Vec<db::KeyRow>) -> Vec<(i64, String)> {
    keys.into_iter()
        .filter(|k| k.revoked_at.is_none())
        .map(|k| (k.id, format!("{} ({}) - {}", k.label, k.prefix, k.user)))
        .collect()
}

/// True when `id` names a Virtual Key that is not revoked.
pub(super) async fn active_key(c: impl sqlx::SqliteExecutor<'_>, id: i64) -> anyhow::Result<bool> {
    Ok(sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM virtual_keys WHERE id=? AND revoked_at IS NULL)",
    )
    .bind(id)
    .fetch_one(c)
    .await?)
}

/// The hidden `expect` field: the name that the form was rendered with.
#[derive(Deserialize)]
struct Expect {
    expect: Option<String>,
}

async fn delete(
    _: Admin,
    State(st): State<AppState>,
    Path(id): Path<i64>,
    Form(f): Form<Expect>,
) -> Response {
    let _guard = st.settings_write.lock().await;
    let name: Option<String> = tryr!(
        sqlx::query_scalar(
            "DELETE FROM guardrail_sets WHERE id=?1 AND (?2 IS NULL OR name=?2) RETURNING name"
        )
        .bind(id)
        .bind(f.expect)
        .fetch_optional(&st.db)
        .await
    );
    let Some(name) = name else {
        return form_error(STALE);
    };
    saved(
        "/admin/guardrails",
        &format!("Guardrail rule set {name} deleted."),
    )
}
#[derive(Deserialize)]
struct AttachForm {
    expect: Option<String>,
    #[serde(default)]
    route_name: String,
    #[serde(default)]
    team_name: String,
    #[serde(default)]
    key_id: String,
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
    if [!route.is_empty(), !team.is_empty(), !key.is_empty()]
        .into_iter()
        .filter(|v| *v)
        .count()
        != 1
    {
        return form_error("Select one Route, Team or Virtual Key.");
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
    let key_id: Option<i64> = if key.is_empty() {
        None
    } else {
        match key.parse() {
            Ok(v) => Some(v),
            Err(_) => return field_error("key_id", "Select a listed Virtual Key."),
        }
    };
    let _guard = st.settings_write.lock().await;
    let mut tx = tryr!(db::begin_write(&st.db, "guardrail_attach").await);
    let found: Option<String> = tryr!(
        sqlx::query_scalar("SELECT name FROM guardrail_sets WHERE id=?")
            .bind(id)
            .fetch_optional(&mut *tx)
            .await
    );
    let Some(name) = found else {
        return form_error(STALE);
    };
    if f.expect.is_some_and(|e| e != name) {
        return form_error(STALE);
    }
    if let Some(key_id) = key_id
        && !tryr!(active_key(&mut *tx, key_id).await)
    {
        return field_error("key_id", "Select a listed Virtual Key.");
    }
    let result = sqlx::query(
        "INSERT INTO guardrail_attachments(set_id,route,team_id,key_id) VALUES(?,?,?,?)",
    )
    .bind(id)
    .bind((!route.is_empty()).then_some(route))
    .bind(team_id)
    .bind(key_id)
    .execute(&mut *tx)
    .await;
    // The posted target field, and the target as a message names it.
    let (field, target) = if !route.is_empty() {
        ("route_name", format!("Route {route}"))
    } else if let Some(key_id) = key_id {
        ("key_id", format!("Virtual Key #{key_id}"))
    } else {
        ("team_name", format!("Team {team}"))
    };
    if let Err(e) = result {
        return if is_unique_violation(&e.into()) {
            field_error(
                field,
                "This rule set is already attached to that target. Select another target.",
            )
        } else {
            field_error(field, "Select a listed Route, Team or Virtual Key.")
        };
    }
    if tryr!(over_rule_limit(&mut tx, id).await) {
        return form_error(OVER_LIMIT);
    }
    tryr!(tx.commit().await);
    saved(
        &back_to(&headers, "/admin/guardrails", &format!("set-{id}")),
        &format!("Rule set {name} attached to {target}."),
    )
}
async fn detach(
    _: Admin,
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<i64>,
    Form(f): Form<Expect>,
) -> Response {
    let _guard = st.settings_write.lock().await;
    let found: Option<(i64, String, String)> = tryr!(
        sqlx::query_as("SELECT a.set_id,s.name,CASE WHEN a.route IS NOT NULL THEN 'Route '||a.route WHEN a.team_id IS NOT NULL THEN 'Team '||(SELECT name FROM teams WHERE id=a.team_id) ELSE 'Virtual Key #'||a.key_id END FROM guardrail_attachments a JOIN guardrail_sets s ON s.id=a.set_id WHERE a.id=?")
            .bind(id)
            .fetch_optional(&st.db)
            .await
    );
    let Some((set_id, name, target)) = found else {
        return form_error(STALE);
    };
    if f.expect.is_some_and(|e| e != name) {
        return form_error(STALE);
    }
    tryr!(
        sqlx::query("DELETE FROM guardrail_attachments WHERE id=?")
            .bind(id)
            .execute(&st.db)
            .await
    );
    saved(
        &back_to(&headers, "/admin/guardrails", &format!("set-{set_id}")),
        &format!("Attachment {target} of rule set {name} deleted."),
    )
}
#[derive(Deserialize)]
struct TestForm {
    set_id: i64,
    text: String,
    direction: Direction,
    /// `expect_{id}`: the name of each listed rule set.
    #[serde(flatten)]
    expect: std::collections::HashMap<String, String>,
}
/// The matches of one rule in a test.
struct Hit {
    rule: String,
    action: &'static str,
    count: usize,
    /// "0 to 17, 22 to 39", at most 10 ranges.
    spans: String,
}
#[derive(Template)]
#[template(path = "guardrail_test.html")]
struct TestResult {
    verdict: crate::guardrails::Verdict,
    hits: Vec<Hit>,
}
async fn test(_: Admin, State(st): State<AppState>, Form(f): Form<TestForm>) -> Response {
    let set: Option<Set> = tryr!(
        sqlx::query_as("SELECT * FROM guardrail_sets WHERE id=?")
            .bind(f.set_id)
            .fetch_optional(&st.db)
            .await
    );
    let Some(set) = set else {
        return form_error(STALE);
    };
    if f.expect
        .get(&format!("expect_{}", set.id))
        .is_some_and(|e| *e != set.name)
    {
        return form_error(STALE);
    }
    if f.direction == Direction::Both {
        return field_error("direction", "Select request or response.");
    }
    let mut config = tryr!(set.config());
    // A test must not send pasted text to an external service.
    config.hook_url.clear();
    let engine = tryr!(Engine::new(vec![config]));
    let verdict = engine.inspect(f.direction, &f.text).await;
    let mut hits: Vec<(Hit, Vec<String>)> = vec![];
    for m in &verdict.matches {
        let i = match hits.iter().position(|(h, _)| h.rule == m.rule) {
            Some(i) => i,
            None => {
                hits.push((
                    Hit {
                        rule: m.rule.clone(),
                        action: action_str(m.action),
                        count: 0,
                        spans: String::new(),
                    },
                    vec![],
                ));
                hits.len() - 1
            }
        };
        let (hit, spans) = &mut hits[i];
        hit.count += 1;
        if spans.len() < 10 {
            spans.push(format!("{} to {}", m.start, m.end));
        }
    }
    let hits = hits
        .into_iter()
        .map(|(mut h, spans)| {
            h.spans = spans.join(", ");
            if h.count > spans.len() {
                h.spans
                    .push_str(&format!(" and {} more", h.count - spans.len()));
            }
            h
        })
        .collect();
    Html(tryr!(TestResult { verdict, hits }.render())).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn rule_limit_counts_the_route_team_and_key_sets_together() {
        let dir = tempfile::tempdir().unwrap();
        let db = db::connect(&format!("sqlite://{}/db.sqlite", dir.path().display()))
            .await
            .unwrap();
        let mut c = db.acquire().await.unwrap();
        // Sets 1 to 3 have 100 rules each; set 4 has 100 rules and is disabled.
        let rules = serde_json::to_string(&vec![0; 100]).unwrap();
        for (id, enabled) in [(1, true), (2, true), (3, true), (4, false)] {
            sqlx::query("INSERT INTO guardrail_sets(id,name,rules,enabled) VALUES(?,?,?,?)")
                .bind(id)
                .bind(id.to_string())
                .bind(&rules)
                .bind(enabled)
                .execute(&mut *c)
                .await
                .unwrap();
        }
        for sql in [
            "INSERT INTO teams(id,name,created_at) VALUES(1,'t',0)",
            "INSERT INTO users(id,name,created_at) VALUES(1,'u',0)",
            "INSERT INTO virtual_keys(id,user_id,key_hash,prefix,created_at) VALUES(1,1,'h','p',0)",
            "INSERT INTO routes(name,config_json) VALUES('chat','{}')",
            "INSERT INTO guardrail_attachments(set_id,route) VALUES(1,'chat')",
            "INSERT INTO guardrail_attachments(set_id,team_id) VALUES(2,1)",
            "INSERT INTO guardrail_attachments(set_id,key_id) VALUES(4,1)",
        ] {
            sqlx::query(sql).execute(&mut *c).await.unwrap();
        }
        // 200 rules: the disabled set does not count.
        assert!(!rule_limit_exceeded(&mut c, Some(1), Some(1)).await.unwrap());
        sqlx::query("INSERT INTO guardrail_attachments(set_id,key_id) VALUES(3,1)")
            .execute(&mut *c)
            .await
            .unwrap();
        // Route and key, or Route and Team: 200. All three: 300.
        assert!(!rule_limit_exceeded(&mut c, None, Some(1)).await.unwrap());
        assert!(!rule_limit_exceeded(&mut c, Some(1), None).await.unwrap());
        assert!(rule_limit_exceeded(&mut c, Some(1), Some(1)).await.unwrap());
        // A set on two targets counts once.
        sqlx::query("UPDATE guardrail_attachments SET set_id=2 WHERE set_id=3")
            .execute(&mut *c)
            .await
            .unwrap();
        assert!(!rule_limit_exceeded(&mut c, Some(1), Some(1)).await.unwrap());
    }
}
