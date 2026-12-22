//! Central role enforcement and account forms.
use super::*;
use std::collections::HashMap;
use std::sync::Mutex;

pub(crate) struct DashboardState {
    pub login: Mutex<LoginLimiter>,
    pub dummy_hash: String,
    pub mutations: tokio::sync::Mutex<()>,
    pub oidc: super::oidc::Runtime,
}
impl DashboardState {
    pub fn new() -> anyhow::Result<Self> {
        Ok(Self {
            login: Mutex::new(LoginLimiter::default()),
            dummy_hash: crate::settings::hash_password(&hex::encode(rand::random::<[u8; 32]>()))?,
            mutations: tokio::sync::Mutex::new(()),
            oidc: super::oidc::Runtime::default(),
        })
    }
}
#[derive(Default)]
pub(crate) struct LoginLimiter(HashMap<String, IpBudget>);
#[derive(Default)]
struct IpBudget {
    start: i64,
    last_seen: i64,
    attempts: u8,
    usernames: HashMap<String, (i64, u8)>,
}
#[cfg(test)]
mod tests {
    use super::LoginLimiter;

    #[test]
    fn fake_usernames_cannot_exhaust_other_ips_or_future_windows() {
        let mut limiter = LoginLimiter::default();
        for n in 0..1100 {
            limiter.allow("192.0.2.1", &format!("fake-{n}"), 0);
        }
        assert!(limiter.allow("192.0.2.2", "chief", 0));
        assert!(!limiter.allow("192.0.2.1", "chief", 0));
        assert!(limiter.allow("192.0.2.1", "chief", 300));
    }

    #[test]
    fn login_limits_evict_old_ips_and_usernames_without_global_refusal() {
        let mut limiter = LoginLimiter::default();
        for n in 0..4100 {
            assert!(limiter.allow(&format!("ip-{n}"), "chief", 5000));
        }
        for n in 0..17 {
            assert!(limiter.allow("fresh-ip", &format!("fake-{n}"), 5000));
        }
        assert!(limiter.allow("fresh-ip", "chief", 5000));
    }
}
impl LoginLimiter {
    pub fn allow(&mut self, ip: &str, username: &str, now: i64) -> bool {
        self.0.retain(|_, budget| now - budget.start < 300);
        if !self.0.contains_key(ip) && self.0.len() >= 4096 {
            let oldest = self
                .0
                .iter()
                .min_by_key(|(_, b)| b.last_seen)
                .map(|(k, _)| k.clone());
            if let Some(oldest) = oldest {
                self.0.remove(&oldest);
            }
        }
        let budget = self.0.entry(ip.to_owned()).or_insert_with(|| IpBudget {
            start: now,
            ..IpBudget::default()
        });
        budget.last_seen = now;
        // Charge the IP before looking up a username, including denied pairs.
        if budget.attempts >= 20 {
            return false;
        }
        budget.attempts += 1;
        // OIDC has no verified username yet; charge only the shared IP budget.
        if username.is_empty() {
            return true;
        }
        let key = db::hash_key(&username.to_ascii_lowercase());
        if !budget.usernames.contains_key(&key) && budget.usernames.len() >= 16 {
            let oldest = budget
                .usernames
                .iter()
                .min_by_key(|(_, (start, _))| *start)
                .map(|(k, _)| k.clone());
            if let Some(oldest) = oldest {
                budget.usernames.remove(&oldest);
            }
        }
        let entry = budget.usernames.entry(key).or_insert((now, 0));
        if entry.1 >= 5 {
            return false;
        }
        entry.1 += 1;
        true
    }
}

/// These are the only authenticated POST routes available to a Viewer.
pub(crate) const SELF_SERVICE: &[&str] = &[
    "/admin/logout",
    "/admin/settings/password",
    "/admin/oidc/link",
];
pub(crate) const READ_ONLY_POSTS: &[&str] = &["/admin/route-try"];

pub(super) fn router() -> Router<AppState> {
    Router::new()
        .route("/admin/settings/accounts", post(create_account))
        .route("/admin/settings/accounts/{id}", post(update_account))
        .route("/admin/settings/accounts/{id}/delete", post(delete_account))
        .route("/admin/audit", get(super::audit::page))
        .route("/admin/settings/audit", post(super::audit::retention))
}

/// Bound dashboard body reads before authorization can take the mutation lock.
/// This layer belongs only to the dashboard router, never to streaming /v1.
pub(super) async fn read_body(req: Request, next: Next) -> Response {
    let (parts, body) = req.into_parts();
    let bytes = match tokio::time::timeout(
        std::time::Duration::from_secs(15),
        axum::body::to_bytes(body, 2 * 1024 * 1024),
    )
    .await
    {
        Ok(Ok(bytes)) => bytes,
        Ok(Err(_)) => {
            return page_error(
                StatusCode::PAYLOAD_TOO_LARGE,
                "The dashboard body must be at most 2 MiB.",
            );
        }
        Err(_) => {
            return page_error(
                StatusCode::REQUEST_TIMEOUT,
                "The dashboard body did not arrive within 15 seconds.",
            );
        }
    };
    next.run(Request::from_parts(parts, axum::body::Body::from(bytes)))
        .await
}

pub(super) async fn authorize(
    State(st): State<AppState>,
    mut req: Request,
    next: Next,
) -> Response {
    let path = req.uri().path().to_owned();
    if req
        .extensions()
        .get::<axum::extract::MatchedPath>()
        .is_none()
    {
        return next.run(req).await;
    }
    if !path.starts_with("/admin") && path != "/setup" {
        return next.run(req).await;
    }
    if path == "/setup"
        || path == "/admin/login"
        || path == "/admin/oidc/start"
        || path == "/admin/oidc/callback"
        || path.starts_with("/admin/assets/")
        || path == "/favicon.ico"
        || path == "/.well-known/oauth-cimd"
    {
        if req.method() == axum::http::Method::POST
            && matches!(path.as_str(), "/setup" | "/admin/login")
        {
            if path == "/setup" && tryr!(crate::admin::configured(&st.db).await) {
                return next.run(req).await;
            }
            let _guard = if path == "/setup" {
                Some(st.dashboard.mutations.lock().await)
            } else {
                None
            };
            return super::audit::run(&st, req, next, None).await;
        }
        return next.run(req).await;
    }
    let mutation = !READ_ONLY_POSTS.contains(&path.as_str())
        && !matches!(
            *req.method(),
            axum::http::Method::GET | axum::http::Method::HEAD | axum::http::Method::OPTIONS
        );
    // Authenticate again only after earlier account changes have committed.
    // OIDC initiation waits on discovery before its own final session/permission
    // check under this lock. It does not mutate the database or need a snapshot.
    let serialized = mutation && path != "/admin/oidc/link";
    let _guard = if serialized {
        Some(st.dashboard.mutations.lock().await)
    } else {
        None
    };
    if !tryr!(crate::admin::configured(&st.db).await) {
        return Redirect::to("/setup").into_response();
    }
    let account = match session_cookie(req.headers()) {
        Some(token) => tryr!(crate::admin::session(&st.db, &token).await),
        None => None,
    };
    let Some(account) = account else {
        return Redirect::to("/admin/login").into_response();
    };
    if account.role == "viewer"
        && ((mutation && !SELF_SERVICE.contains(&path.as_str())) || path == "/admin/audit")
    {
        return page_error(StatusCode::FORBIDDEN, "This account has read-only access.");
    }
    if (path.starts_with("/admin/settings/accounts")
        || path == "/admin/settings/audit"
        || path.starts_with("/admin/settings/secrets")
        || path.starts_with("/admin/settings/oidc")
        || path.starts_with("/admin/secrets/"))
        && account.role != "owner"
    {
        return page_error(
            StatusCode::FORBIDDEN,
            "Only an Owner can manage admin accounts or audit retention.",
        );
    }
    // An egress proxy decides where Provider credentials are sent: Owner only,
    // like env: references and env-backed Provider destinations.
    if mutation
        && (path == "/admin/settings/egress"
            || (path.starts_with("/admin/providers/") && path.ends_with("/egress")))
        && account.role != "owner"
    {
        return page_error(
            StatusCode::FORBIDDEN,
            "Only an Owner can change an egress proxy.",
        );
    }
    // Metrics credentials are Master-Key-sensitive. Ordinary server settings
    // remain available to Admin accounts, including old scripted forms.
    if mutation && path == "/admin/settings" && account.role != "owner" {
        let (parts, body) = req.into_parts();
        let bytes = match axum::body::to_bytes(body, 2 * 1024 * 1024).await {
            Ok(b) => b,
            Err(_) => return bad("The form is too large."),
        };
        let fields =
            serde_urlencoded::from_bytes::<Vec<(String, String)>>(&bytes).unwrap_or_default();
        if fields
            .iter()
            .any(|(k, v)| (k == "metrics_token" && !v.is_empty()) || k == "clear_metrics_token")
        {
            return page_error(
                StatusCode::FORBIDDEN,
                "Only an Owner can change the metrics token.",
            );
        }
        req = Request::from_parts(parts, axum::body::Body::from(bytes));
    }
    let mut context = ctx();
    context.role = account.role.clone();
    req.extensions_mut().insert(account.clone());
    if serialized {
        CTX.scope(context, super::audit::run(&st, req, next, Some(account)))
            .await
    } else {
        CTX.scope(context, next.run(req)).await
    }
}

#[derive(sqlx::FromRow)]
pub(super) struct AccountView {
    pub id: i64,
    pub username: String,
    pub role: String,
    pub local_login: bool,
}
pub(super) const NO_PASSWORD: &str =
    "This account signs in with Single sign-on. It has no password here.";
/// The username that `TOKOMOTIVE_ADMIN_PASSWORD` recovers.
const RECOVERY_USERNAME: &str = "admin";
/// Whether the account can log in with a password. `None`: no such account.
pub(super) async fn local_login(st: &AppState, id: i64) -> anyhow::Result<Option<bool>> {
    Ok(
        sqlx::query_scalar("SELECT local_login FROM admin_accounts WHERE id=?")
            .bind(id)
            .fetch_optional(&st.db)
            .await?,
    )
}
pub(super) async fn list(st: &AppState) -> anyhow::Result<Vec<AccountView>> {
    Ok(
        sqlx::query_as("SELECT id,username,role,local_login FROM admin_accounts ORDER BY username")
            .fetch_all(&st.db)
            .await?,
    )
}

#[derive(Deserialize)]
struct AccountForm {
    username: String,
    role: String,
    #[serde(default)]
    password: String,
}
fn valid_role(value: &str) -> bool {
    matches!(value, "owner" | "admin" | "viewer")
}
const BAD_ROLE: &str = "Choose Owner, Admin or Viewer.";
const SHORT_PASSWORD: &str = "Use at least 8 characters for the password.";
const TAKEN: &str = "This username is already in use. Choose another username.";
const NOT_FOUND: &str = "Admin account not found. Reload the page.";

async fn create_account(
    _: Admin,
    State(st): State<AppState>,
    Form(f): Form<AccountForm>,
) -> Response {
    let username = match crate::admin::username(&f.username) {
        Ok(username) => username,
        Err(e) => return field_error("username", e),
    };
    if !valid_role(&f.role) {
        return field_error("role", BAD_ROLE);
    }
    if f.password.chars().count() < 8 {
        return field_error("password", SHORT_PASSWORD);
    }
    let hash = tryr!(crate::settings::hash_password(&f.password));
    match sqlx::query("INSERT INTO admin_accounts(username,password_hash,role) VALUES(?,?,?)")
        .bind(username)
        .bind(hash)
        .bind(f.role)
        .execute(&st.db)
        .await
    {
        Ok(r) => saved(
            &format!("/admin/settings#account-{}", r.last_insert_rowid()),
            &format!("Admin account {username} added."),
        ),
        Err(e) => account_error(e),
    }
}
async fn update_account(
    _: Admin,
    State(st): State<AppState>,
    Path(id): Path<i64>,
    Form(f): Form<AccountForm>,
) -> Response {
    let username = match crate::admin::username(&f.username) {
        Ok(username) => username,
        Err(e) => return field_error("username", e),
    };
    if !valid_role(&f.role) {
        return field_error("role", BAD_ROLE);
    }
    let Some(local) = tryr!(local_login(&st, id).await) else {
        return bad(NOT_FOUND);
    };
    if !local && !f.password.is_empty() {
        return field_error("password", NO_PASSWORD);
    }
    if !local && username.eq_ignore_ascii_case(RECOVERY_USERNAME) {
        return field_error(
            "username",
            "The username admin is reserved for password recovery. Choose another username.",
        );
    }
    if !f.password.is_empty() && f.password.chars().count() < 8 {
        return field_error("password", SHORT_PASSWORD);
    }
    let hash = tryr!(
        (!f.password.is_empty())
            .then(|| crate::settings::hash_password(&f.password))
            .transpose()
    );
    let result = sqlx::query("UPDATE admin_accounts SET username=?,role=?,password_hash=COALESCE(?,password_hash) WHERE id=?")
        .bind(username).bind(f.role).bind(hash).bind(id).execute(&st.db).await;
    match result {
        Ok(r) if r.rows_affected() > 0 => saved(
            &format!("/admin/settings#account-{id}"),
            &format!("Admin account {username} saved."),
        ),
        Ok(_) => bad(NOT_FOUND),
        Err(e) => account_error(e),
    }
}
async fn delete_account(_: Admin, State(st): State<AppState>, Path(id): Path<i64>) -> Response {
    let result: Result<Option<String>, _> =
        sqlx::query_scalar("DELETE FROM admin_accounts WHERE id=? RETURNING username")
            .bind(id)
            .fetch_optional(&st.db)
            .await;
    match result {
        Ok(Some(username)) => saved(
            "/admin/settings#accounts",
            &format!("Admin account {username} deleted."),
        ),
        Ok(None) => bad(NOT_FOUND),
        Err(e) => account_error(e),
    }
}
fn account_error(e: sqlx::Error) -> Response {
    let message = e.to_string();
    if message.contains("Owner with a local password") {
        return bad(
            "Keep at least one Owner with a password. Give the Owner role to another account with a password first.",
        );
    }
    if message.contains("Keep at least one Owner") {
        return bad("Keep at least one Owner account.");
    }
    let e: anyhow::Error = e.into();
    if is_unique_violation(&e) {
        field_error("username", TAKEN)
    } else {
        internal(e)
    }
}

/// Remove mutation forms on the server, including fragments, for Viewers.
/// Authorization above is independent of this presentation-only pass.
pub(super) fn visible_forms(html: String, role: &str) -> String {
    if role != "viewer" {
        return html;
    }
    let mut out = String::with_capacity(html.len());
    let mut rest = html.as_str();
    while let Some(start) = rest.find("<form") {
        out.push_str(&rest[..start]);
        let form = &rest[start..];
        let Some(end) = form.find("</form>").map(|n| n + 7) else {
            out.push_str(form);
            return out;
        };
        let tag = form.split('>').next().unwrap_or_default();
        let read = tag.contains("method=\"get\"")
            || READ_ONLY_POSTS
                .iter()
                .any(|p| tag.contains(&format!("action=\"{p}\"")))
            || SELF_SERVICE
                .iter()
                .any(|p| tag.contains(&format!("action=\"{p}\"")));
        if read {
            out.push_str(&form[..end]);
        }
        rest = &form[end..];
    }
    out.push_str(rest);
    out
}
