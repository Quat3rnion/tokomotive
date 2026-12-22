//! The Operator dashboard: server-rendered HTML with askama and htmx.
// Form helpers return a ready error page as the Err value.
#![allow(clippy::result_large_err)]

mod chart;
mod views;

use askama::Template;
use axum::Router;
use axum::extract::{FromRequest, FromRequestParts, OriginalUri, Path, Request, State};
use axum::http::request::Parts;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::middleware::Next;
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use base64::Engine;
use rand::RngCore;
use serde::Deserialize;
use sha2::{Digest, Sha256};

use crate::config::percent_to_bp;
use crate::db::{self, LedgerFilter};
use crate::pagination::{PageQuery, Pager};
use crate::pricing::{
    CardRates, ContextTier, MAX_MARKUP_BP, MAX_RATE_MICROS, PriceSpec, Rates, parse_usd,
};
use crate::ratelimit::Limits;
use crate::state::AppState;
use views::*;

const COOKIE: &str = "tokomotive_session";
const FLASH: &str = "tokomotive_flash";

macro_rules! tryr {
    ($e:expr) => {
        match $e {
            Ok(v) => v,
            Err(e) => return internal(e.into()),
        }
    };
}
macro_rules! tryform {
    ($e:expr) => {
        match $e {
            Ok(v) => v,
            Err(e) => return form_error(e),
        }
    };
}

pub(crate) mod accounts;
mod audit;
mod exporters;
mod guardrails;
mod hooks;
mod live;
mod mcp;
mod models_dev;
mod oauth;
mod oidc;
mod pickers;
mod quota;
mod route_rules;
mod secrets;
mod settings;

pub fn router(st: AppState) -> Router<AppState> {
    Router::new()
        .route("/admin", get(overview))
        .route("/admin/login", get(login_page).post(login))
        .route("/admin/logout", post(logout))
        .route("/admin/assets/htmx.min.js", get(htmx))
        .route(
            "/admin/assets/secret-store-form.js",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
                    include_str!("../../assets/secret-store-form.js"),
                )
            }),
        )
        .route(
            "/admin/assets/secret-picker.js",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
                    include_str!("../../assets/secret-picker.js"),
                )
            }),
        )
        .route("/admin/assets/favicon.svg", get(favicon))
        .route("/admin/assets/ibm-plex-sans-latin.woff2", get(font_latin))
        .route(
            "/admin/assets/ibm-plex-sans-latin-ext.woff2",
            get(font_latin_ext),
        )
        .route("/favicon.ico", get(favicon))
        .route("/admin/users", get(users).post(create_user))
        .route("/admin/users/{id}", post(update_user))
        .route("/admin/teams", get(teams).post(create_team))
        .route("/admin/teams/{id}", post(rename_team))
        .route("/admin/teams/{id}/delete", post(delete_team))
        .route("/admin/keys", get(keys).post(create_key))
        .route("/admin/keys/{id}", post(update_key))
        .route("/admin/keys/{id}/limits", post(update_key_limits))
        .route("/admin/keys/{id}/providers", post(update_key_providers))
        .route("/admin/keys/{id}/revoke", post(revoke_key))
        .route("/admin/models", get(models).post(create_model))
        .route("/admin/models/{id}", get(model_detail).post(update_model))
        .route("/admin/models/{id}/delete", post(delete_model))
        .route("/admin/models/{id}/cost", post(set_cost))
        .route("/admin/models/{id}/price", post(set_price))
        .route("/admin/models/{id}/team-price", post(set_team_price))
        .route("/admin/settings/markup", post(set_settings))
        .route("/admin/ledger", get(ledger))
        .route("/admin/ledger/live", get(live::watch))
        .route("/admin/ledger.csv", get(ledger_csv))
        .route("/admin/usage", get(usage))
        .route("/admin/search/models", get(search_models))
        .route("/admin/search/{kind}", get(pickers::search))
        .route("/admin/reprice", post(reprice))
        .merge(settings::router())
        .merge(secrets::router())
        .merge(guardrails::router())
        .merge(hooks::router())
        .merge(exporters::router())
        .merge(route_rules::router())
        .merge(models_dev::router())
        .merge(mcp::router())
        .merge(oauth::router())
        .merge(accounts::router())
        .merge(oidc::router())
        .fallback(not_found)
        .layer(axum::middleware::from_fn(account_name))
        .layer(axum::middleware::from_fn_with_state(
            st.clone(),
            accounts::authorize,
        ))
        .layer(axum::middleware::from_fn(accounts::read_body))
        .layer(axum::middleware::from_fn(same_origin))
        .layer(axum::middleware::from_fn_with_state(st, htmx_redirect))
        .layer(axum::middleware::from_fn(context))
}

// ---------------------------------------------------------------- context

/// Facts about the current request that every page needs. The `context`
/// layer sets them, so handlers keep calling `Base::new(&st)` only.
#[derive(Clone, Default)]
pub(crate) struct RequestCtx {
    /// The one-time success message from the flash cookie.
    pub flash: Option<String>,
    /// The Proxy base URL as the browser sees it, for example
    /// `https://llm.example.com/v1`.
    pub proxy_url: String,
    /// True when the request carries a session cookie. Only used to hide the
    /// navigation on error pages for visitors who are not logged in.
    pub session: bool,
    pub role: String,
    pub username: String,
}

tokio::task_local! {
    static CTX: RequestCtx;
}

pub(crate) fn ctx() -> RequestCtx {
    CTX.try_with(Clone::clone).unwrap_or_default()
}

async fn context(req: Request, next: Next) -> Response {
    let h = req.headers();
    // Only a full page shows the flash. htmx requests leave it for the
    // page that HX-Redirect loads next.
    let page = req.method() == axum::http::Method::GET && !h.contains_key("hx-request");
    let flash = cookie(h, FLASH)
        .filter(|_| page)
        .and_then(|v| {
            base64::engine::general_purpose::URL_SAFE_NO_PAD
                .decode(v)
                .ok()
        })
        .and_then(|v| String::from_utf8(v).ok())
        .filter(|v| !v.is_empty());
    let shown = flash.is_some();
    let ctx = RequestCtx {
        flash,
        proxy_url: proxy_url(h),
        session: cookie(h, COOKIE).is_some(),
        role: String::new(),
        username: String::new(),
    };
    let mut resp = CTX.scope(ctx, next.run(req)).await;
    if shown && resp.status() == StatusCode::OK {
        resp.headers_mut().append(
            header::SET_COOKIE,
            HeaderValue::from_static(
                "tokomotive_flash=; HttpOnly; SameSite=Strict; Path=/admin; Max-Age=0",
            ),
        );
    }
    resp
}

/// Adds the signed-in account to the context. It runs inside
/// `accounts::authorize`, which puts the account in the request extensions.
async fn account_name(req: Request, next: Next) -> Response {
    let Some(account) = req.extensions().get::<crate::admin::Account>() else {
        return next.run(req).await;
    };
    let mut context = ctx();
    context.username = account.username.clone();
    CTX.scope(context, next.run(req)).await
}

/// The Proxy base URL from `X-Forwarded-Proto`, `X-Forwarded-Host` and
/// `Host`. It is only displayed, so a forged header changes only the text.
fn proxy_url(h: &HeaderMap) -> String {
    let first = |name: &str| {
        h.get(name)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.split(',').next())
            .map(str::trim)
            .filter(|v| !v.is_empty())
    };
    let scheme = match first("x-forwarded-proto") {
        Some("https") => "https",
        _ => "http",
    };
    let host = first("x-forwarded-host")
        .or_else(|| first("host"))
        .filter(|v| {
            v.bytes()
                .all(|c| c.is_ascii_alphanumeric() || b".-:[]_".contains(&c))
        })
        .unwrap_or("localhost");
    format!("{scheme}://{host}/v1")
}

// ------------------------------------------------------- errors and flash

/// A message for the Operator. Handlers return it through [`form_error`],
/// [`page_error`] or [`internal`]. The `htmx_redirect` layer renders it: as
/// a small fragment for the form's `.form-error` slot for htmx requests, or
/// as the full error page for plain requests.
#[derive(Clone)]
struct UserError {
    heading: Option<String>,
    message: String,
    back: Option<(String, String)>,
    /// The `name` of the form field that the message is about.
    field: Option<String>,
}

fn user_error(status: StatusCode, message: impl Into<String>) -> Response {
    let mut r = status.into_response();
    r.extensions_mut().insert(UserError {
        heading: None,
        message: message.into(),
        back: None,
        field: None,
    });
    r
}

/// The error for a form that the Operator can correct: status 400, shown
/// next to the submitted form. Write a full sentence that says what to do.
pub(crate) fn form_error(e: impl std::fmt::Display) -> Response {
    user_error(StatusCode::BAD_REQUEST, e.to_string())
}

/// A [`form_error`] about one field: the dashboard JS marks the field
/// with the `name` `field` and shows the message next to it.
pub(crate) fn field_error(field: &str, e: impl std::fmt::Display) -> Response {
    let mut r = form_error(e);
    if let Some(err) = r.extensions_mut().get_mut::<UserError>() {
        err.field = Some(field.into());
    }
    r
}

fn bad(msg: impl Into<String>) -> Response {
    form_error(msg.into())
}

fn page_error(status: StatusCode, msg: &str) -> Response {
    user_error(status, msg)
}

/// An error page with its own heading and a link to the next step.
fn page_error_with(status: StatusCode, heading: &str, msg: &str, back: (&str, &str)) -> Response {
    let mut r = status.into_response();
    r.extensions_mut().insert(UserError {
        heading: Some(heading.into()),
        message: msg.into(),
        back: Some((back.0.into(), back.1.into())),
        field: None,
    });
    r
}

fn internal(e: anyhow::Error) -> Response {
    tracing::error!(error = %e, "dashboard error");
    user_error(
        StatusCode::INTERNAL_SERVER_ERROR,
        "Something went wrong on the server. Try again. If it happens again, see the server log.",
    )
}

/// A unique-constraint violation from SQLite.
fn is_unique_violation(e: &anyhow::Error) -> bool {
    e.chain().any(|c| {
        c.downcast_ref::<sqlx::Error>()
            .and_then(|e| e.as_database_error())
            .is_some_and(|d| d.is_unique_violation())
    })
}

/// Redirect after a successful save, with a one-time success message.
pub(crate) fn saved(path: &str, message: &str) -> Response {
    let value = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(message);
    (
        [(
            header::SET_COOKIE,
            format!("{FLASH}={value}; HttpOnly; SameSite=Strict; Path=/admin; Max-Age=60"),
        )],
        Redirect::to(path),
    )
        .into_response()
}

/// `axum::Form` with a plain-language rejection. Every dashboard handler
/// uses it; the internal parser message goes to the log only.
///
/// The model picker sends one field per chip plus the text field, so the
/// repeated values of [`MULTI_FIELDS`] are joined with ", " into one value
/// before parsing. A form with one comma-separated value is unchanged.
pub(crate) struct Form<T>(pub T);

/// Comma-separated list fields that also arrive as repeated fields.
pub(crate) const MULTI_FIELDS: &[&str] = &["aliases", "allowed_models", "fallbacks", "mcp_allow"];

/// Join the repeated values of [`MULTI_FIELDS`] into the first one, in order.
pub(crate) fn join_multi(pairs: Vec<(String, String)>) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::with_capacity(pairs.len());
    for (k, v) in pairs {
        if MULTI_FIELDS.contains(&k.as_str())
            && let Some((_, first)) = out.iter_mut().find(|(n, _)| *n == k)
        {
            let v = v.trim();
            if !v.is_empty() {
                if !first.trim().is_empty() {
                    first.push_str(", ");
                }
                first.push_str(v);
            }
            continue;
        }
        out.push((k, v));
    }
    out
}

impl<T, S> FromRequest<S> for Form<T>
where
    T: serde::de::DeserializeOwned,
    axum::Form<T>: FromRequest<S, Rejection = axum::extract::rejection::FormRejection>,
    S: Send + Sync,
{
    type Rejection = Response;

    async fn from_request(req: Request, st: &S) -> Result<Self, Self::Rejection> {
        let incomplete = |status: StatusCode| {
            user_error(
                status,
                "The form is incomplete. Reload the page and try again.",
            )
        };
        let form_body = req
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.starts_with("application/x-www-form-urlencoded"));
        // A script can post an action without a body and without a
        // Content-Type. That is a form with no fields. A chunked request has
        // no Content-Length, so only the body itself shows that it is empty.
        if req.method() == axum::http::Method::POST
            && !req.headers().contains_key(header::CONTENT_TYPE)
        {
            let body = axum::body::Bytes::from_request(req, st)
                .await
                .map_err(|e| incomplete(e.status()))?;
            return match serde_urlencoded::from_str::<T>("") {
                Ok(v) if body.is_empty() => Ok(Form(v)),
                _ => Err(incomplete(StatusCode::UNSUPPORTED_MEDIA_TYPE)),
            };
        }
        if req.method() == axum::http::Method::GET || !form_body {
            return match axum::Form::<T>::from_request(req, st).await {
                Ok(axum::Form(v)) => Ok(Form(v)),
                Err(e) => {
                    tracing::warn!(error = %e, "dashboard form rejected");
                    Err(incomplete(e.status()))
                }
            };
        }
        let body = match axum::body::Bytes::from_request(req, st).await {
            Ok(b) => b,
            Err(e) => {
                tracing::warn!(error = %e, "dashboard form body rejected");
                return Err(incomplete(e.status()));
            }
        };
        let parsed = serde_urlencoded::from_bytes::<Vec<(String, String)>>(&body)
            .map_err(|e| e.to_string())
            .and_then(|pairs| {
                serde_urlencoded::to_string(join_multi(pairs)).map_err(|e| e.to_string())
            })
            .and_then(|text| serde_urlencoded::from_str::<T>(&text).map_err(|e| e.to_string()));
        match parsed {
            Ok(v) => Ok(Form(v)),
            Err(e) => {
                tracing::warn!(error = %e, "dashboard form rejected");
                Err(incomplete(StatusCode::UNPROCESSABLE_ENTITY))
            }
        }
    }
}

/// `axum::extract::Query` with a plain-language error page. The dashboard
/// modules get it through `use super::*`.
pub(crate) struct Query<T>(pub T);

impl<T, S> FromRequestParts<S> for Query<T>
where
    T: serde::de::DeserializeOwned,
    S: Send + Sync,
{
    type Rejection = Response;

    async fn from_request_parts(parts: &mut Parts, st: &S) -> Result<Self, Self::Rejection> {
        match axum::extract::Query::<T>::from_request_parts(parts, st).await {
            Ok(q) => Ok(Query(q.0)),
            Err(e) => {
                tracing::warn!(error = %e, "dashboard query rejected");
                Err(page_error_with(
                    e.status(),
                    "This page address is not valid.",
                    "A value in the address is not correct. Open the page again and set the filters there.",
                    (parts.uri.path(), "Open the page without these values"),
                ))
            }
        }
    }
}

/// A local dashboard address that sign-in may redirect to.
fn safe_next(next: &str) -> Option<&str> {
    let rest = next.strip_prefix("/admin")?;
    let ours = rest.is_empty() || rest.starts_with(['/', '?', '#']);
    let plain = next.bytes().all(|b| b.is_ascii_graphic() && b != b'\\');
    let auth = rest.starts_with("/login") || rest.starts_with("/logout");
    (ours && plain && !auth && !next.contains("//") && next.len() <= 2000).then_some(next)
}

/// `path` with the list parameters of the same-origin Referer, when that is
/// the same page, and `#fragment` when it is not empty. For redirects after a
/// save, so that the Operator returns to the same place in a list.
pub(crate) fn back_to(headers: &HeaderMap, path: &str, fragment: &str) -> String {
    let mut out = path.to_owned();
    if let Some(url) = referer_path(headers)
        .and_then(|p| reqwest::Url::parse(&format!("http://local{p}")).ok())
        .filter(|u| u.path() == path)
    {
        let mut kept = url.clone();
        kept.set_query(None);
        kept.query_pairs_mut()
            .extend_pairs(url.query_pairs().filter(|(k, _)| {
                matches!(
                    k.as_ref(),
                    "q" | "page"
                        | "after"
                        | "before"
                        | "limit"
                        | "team"
                        | "user"
                        | "user_id"
                        | "revoked_after"
                        | "revoked_before"
                        | "overrides_after"
                        | "overrides_before"
                        | "pool_page"
                        | "pool_provider"
                        | "deployments_page"
                        | "deployments_route"
                        | "added"
                        | "created"
                        | "range"
                        | "group"
                        | "sort"
                        | "direction"
                )
            }));
        if let Some(query) = kept.query().filter(|q| !q.is_empty()) {
            out = format!("{out}?{query}");
        }
    }
    if !fragment.is_empty() {
        out = format!("{out}#{fragment}");
    }
    out
}

fn esc(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// The same-origin path of the Referer, for the link back from an error page.
fn referer_path(h: &HeaderMap) -> Option<String> {
    let r = h.get(header::REFERER)?.to_str().ok()?;
    let uri: axum::http::Uri = r.parse().ok()?;
    let host = h.get(header::HOST)?.to_str().ok()?;
    if uri.authority().map(|a| a.as_str()) != Some(host) {
        return None;
    }
    let pq = uri.path_and_query()?.as_str();
    (pq == "/setup" || pq.starts_with("/admin")).then(|| pq.to_owned())
}

/// The page frame of an error page. Errors are rendered outside the
/// authorization layer, so read the account of the session again. This keeps
/// the role and Simple Mode in the header.
async fn error_base(st: &AppState, session: Option<String>) -> Base {
    let mut base = Base::anonymous();
    if let Some(token) = session
        && let Ok(Some(account)) = crate::admin::session(&st.db, &token).await
    {
        base.owner = account.role == "owner";
        base.viewer = account.role == "viewer";
        base.simple = st.settings().mode == "simple";
        base.logged_in = true;
        base.username = account.username;
    }
    base
}

fn render_user_error(
    status: StatusCode,
    err: UserError,
    htmx: bool,
    referer: Option<String>,
    base: Base,
) -> Response {
    if htmx {
        return (
            status,
            [
                ("hx-retarget", "find .form-error"),
                ("hx-reswap", "innerHTML"),
                // An element with hx-select must still get the message.
                ("hx-reselect", "p"),
            ],
            Html(match &err.field {
                Some(f) => format!("<p data-field=\"{}\">{}</p>", esc(f), esc(&err.message)),
                None => format!("<p>{}</p>", esc(&err.message)),
            }),
        )
            .into_response();
    }
    let heading = err.heading.unwrap_or_else(|| {
        match status {
            StatusCode::NOT_FOUND => "Page not found",
            StatusCode::FORBIDDEN => "Not allowed",
            s if s.is_server_error() => "Something went wrong",
            _ => "The change was not saved",
        }
        .into()
    });
    let (back_href, back_label) = err.back.unwrap_or_else(|| match referer {
        Some(r) if status.is_client_error() && status != StatusCode::NOT_FOUND => {
            (r, "Go back to the form".into())
        }
        _ if base.logged_in => ("/admin".into(), "Go to the Overview".into()),
        _ => ("/admin/login".into(), "Log in".into()),
    });
    let mut r = render(ErrorPage {
        base,
        heading,
        message: err.message,
        back_href,
        back_label,
    });
    *r.status_mut() = status;
    r
}

/// Shapes dashboard responses for htmx and plain requests:
/// - an htmx request follows a 303 inside the XHR and would swap the target
///   page into the form. Answer a redirect with 200 and `HX-Redirect`
///   instead, so that the browser navigates (cookies are kept);
/// - a [`UserError`] becomes a fragment for the form's `.form-error` slot
///   (htmx) or the full error page (plain).
async fn htmx_redirect(State(st): State<AppState>, req: Request, next: Next) -> Response {
    let session = session_cookie(req.headers());
    let get = req.method() == axum::http::Method::GET;
    // A page load, not a script or API client.
    let navigation = req
        .headers()
        .get(header::ACCEPT)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.contains("text/html"));
    let requested = req.uri().path_and_query().map(|pq| pq.as_str().to_owned());
    let htmx = req.headers().contains_key("hx-request");
    let referer = referer_path(req.headers());
    // The page that sent the htmx request, without its #fragment.
    let current = req
        .headers()
        .get("hx-current-url")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<axum::http::Uri>().ok())
        .and_then(|u| u.path_and_query().map(|pq| pq.as_str().to_owned()))
        .or_else(|| referer.clone());
    let mut resp = next.run(req).await;
    // Sign-in returns to the page that needed it. An htmx request asks for a
    // fragment, so keep the page that sent it.
    let from = if htmx {
        current.as_deref()
    } else {
        requested.as_deref().filter(|_| navigation)
    };
    if get
        && resp.status().is_redirection()
        && resp
            .headers()
            .get(header::LOCATION)
            .is_some_and(|v| v == "/admin/login")
        && let Some(to) = from.and_then(safe_next).filter(|to| *to != "/admin")
        && let Ok(location) = HeaderValue::from_str(&crate::pagination::link(
            "/admin/login",
            &[("next", Some(to.into()))],
        ))
    {
        resp.headers_mut().insert(header::LOCATION, location);
    }
    if let Some(err) = resp.extensions_mut().remove::<UserError>() {
        let base = if htmx {
            Base::anonymous()
        } else {
            error_base(&st, session).await
        };
        let mut out = render_user_error(resp.status(), err, htmx, referer, base);
        out.headers_mut().extend(std::mem::take(resp.headers_mut()));
        return out;
    }
    if htmx
        && resp.status().is_redirection()
        && let Some(to) = resp.headers_mut().remove(header::LOCATION)
    {
        let mut out = StatusCode::OK.into_response();
        // A redirect to `#fragment` on the same page changes only the hash,
        // so the browser would not load the page. Ask htmx to reload it.
        // Not for another page: the reload would load the old address.
        if to.to_str().is_ok_and(|v| {
            v.split_once('#')
                .is_some_and(|(page, _)| current.as_deref().is_none_or(|c| c == page))
        }) {
            out.headers_mut()
                .insert("hx-refresh", HeaderValue::from_static("true"));
        }
        out.headers_mut().insert("hx-redirect", to);
        for value in resp.headers().get_all(header::SET_COOKIE) {
            out.headers_mut().append(header::SET_COOKIE, value.clone());
        }
        resp = out;
    }
    resp
}

async fn same_origin(req: Request, next: Next) -> Response {
    if !matches!(
        *req.method(),
        axum::http::Method::GET | axum::http::Method::HEAD | axum::http::Method::OPTIONS
    ) || req.uri().path() == "/admin/ledger/live"
    {
        let h = req.headers();
        let cross_site = h
            .get("sec-fetch-site")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v != "same-origin" && v != "none");
        let wrong_origin = h.get(header::ORIGIN).is_some_and(|v| {
            let origin = v
                .to_str()
                .ok()
                .and_then(|v| v.parse::<axum::http::Uri>().ok());
            !origin.is_some_and(|u| {
                matches!(u.scheme_str(), Some("http" | "https"))
                    && u.authority().map(|a| a.as_str())
                        == h.get(header::HOST).and_then(|v| v.to_str().ok())
            })
        });
        if cross_site || wrong_origin {
            return page_error(
                StatusCode::FORBIDDEN,
                "Cross-origin form submission refused. Open the dashboard at its own address and try again.",
            );
        }
    }
    next.run(req).await
}

async fn not_found() -> Response {
    page_error(
        StatusCode::NOT_FOUND,
        "No dashboard page has this address. Check the address, or use the navigation.",
    )
}

async fn favicon() -> Response {
    (
        [
            (header::CONTENT_TYPE, "image/svg+xml"),
            (header::CACHE_CONTROL, "public, max-age=86400"),
        ],
        include_str!("../../assets/favicon.svg"),
    )
        .into_response()
}

/// IBM Plex Sans Variable (SIL OFL 1.1, assets/fonts/OFL.txt). The files do
/// not change between releases, so browsers may keep them for a year.
fn font(bytes: &'static [u8]) -> Response {
    (
        [
            (header::CONTENT_TYPE, "font/woff2"),
            (header::CACHE_CONTROL, "public, max-age=31536000, immutable"),
        ],
        bytes,
    )
        .into_response()
}

async fn font_latin() -> Response {
    font(include_bytes!(
        "../../assets/fonts/ibm-plex-sans-latin.woff2"
    ))
}

async fn font_latin_ext() -> Response {
    font(include_bytes!(
        "../../assets/fonts/ibm-plex-sans-latin-ext.woff2"
    ))
}

// -------------------------------------------------------------------- auth

/// Extractor: present only for a logged-in Operator.
pub struct Admin(pub(crate) crate::admin::Account);

impl FromRequestParts<AppState> for Admin {
    type Rejection = Response;

    async fn from_request_parts(parts: &mut Parts, st: &AppState) -> Result<Self, Self::Rejection> {
        if !crate::admin::configured(&st.db).await.map_err(internal)? {
            return Err(Redirect::to("/setup").into_response());
        }
        if let Some(account) = parts.extensions.get::<crate::admin::Account>() {
            Ok(Admin(account.clone()))
        } else {
            Err(Redirect::to("/admin/login").into_response())
        }
    }
}

fn session_cookie(h: &HeaderMap) -> Option<String> {
    cookie(h, COOKIE)
}

fn cookie(h: &HeaderMap, name: &str) -> Option<String> {
    h.get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .filter_map(|kv| kv.trim().split_once('='))
        .find(|(k, v)| *k == name && !v.is_empty())
        .map(|(_, v)| v.to_owned())
}

pub fn ct_eq(a: &str, b: &str) -> bool {
    let (x, y) = (Sha256::digest(a.as_bytes()), Sha256::digest(b.as_bytes()));
    x.iter()
        .zip(y.iter())
        .fold(0u8, |acc, (p, q)| acc | (p ^ q))
        == 0
}

#[derive(Deserialize)]
struct LoginQ {
    #[serde(default)]
    next: String,
}

async fn login_page(State(st): State<AppState>, Query(q): Query<LoginQ>) -> Response {
    if !tryr!(crate::admin::configured(&st.db).await) {
        return Redirect::to("/setup").into_response();
    }
    render(LoginPage {
        base: Base::anonymous(),
        username: "admin".into(),
        next: safe_next(&q.next).unwrap_or_default().into(),
        error: None,
        sso: tryr!(oidc::label(&st).await),
    })
}

#[derive(Deserialize)]
struct LoginForm {
    #[serde(default)]
    username: String,
    password: String,
    #[serde(default)]
    next: String,
}

async fn login(
    State(st): State<AppState>,
    peer: Result<
        axum::extract::ConnectInfo<std::net::SocketAddr>,
        axum::extract::rejection::ExtensionRejection,
    >,
    Form(f): Form<LoginForm>,
) -> Response {
    if !tryr!(crate::admin::configured(&st.db).await) {
        return Redirect::to("/setup").into_response();
    }
    let username = f.username.trim();
    let username = if username.is_empty() {
        "admin"
    } else {
        username
    };
    let ip = peer
        .ok()
        .map(|p| p.0.ip().to_string())
        .unwrap_or_else(|| "local".into());
    if !st
        .dashboard
        .login
        .lock()
        .expect("login limiter")
        .allow(&ip, username, db::now_s())
    {
        let mut response = page_error(
            StatusCode::TOO_MANY_REQUESTS,
            "Too many login attempts. Wait 5 minutes and try again.",
        );
        response
            .headers_mut()
            .insert(header::RETRY_AFTER, HeaderValue::from_static("300"));
        return response;
    }
    let account = tryr!(crate::admin::by_username(&st.db, username).await);
    // Verify a valid dummy hash for unknown usernames to avoid a cheap enumeration oracle.
    let hash = account
        .as_ref()
        .map(|a| a.password_hash.as_str())
        .unwrap_or(&st.dashboard.dummy_hash);
    let local: bool = if let Some(a) = &account {
        tryr!(
            sqlx::query_scalar("SELECT local_login FROM admin_accounts WHERE id=?")
                .bind(a.id)
                .fetch_one(&st.db)
                .await
        )
    } else {
        false
    };
    if !crate::settings::verify_password(&f.password, hash) || !local {
        let mut r = render(LoginPage {
            base: Base::anonymous(),
            username: username.into(),
            next: safe_next(&f.next).unwrap_or_default().into(),
            error: Some("Incorrect username or password. Try again.".into()),
            sso: tryr!(oidc::label(&st).await),
        });
        *r.status_mut() = StatusCode::UNAUTHORIZED;
        return r;
    }
    let account = account.expect("verified account");
    let cookie = tryr!(start_session(&st, &account).await);
    let mut response = (
        [(header::SET_COOKIE, cookie)],
        Redirect::to(safe_next(&f.next).unwrap_or("/admin")),
    )
        .into_response();
    response.extensions_mut().insert(account);
    response
}

/// Creates a session for the account's verified hash and version, then returns
/// its Set-Cookie value. Login and Setup use it.
async fn start_session(st: &AppState, account: &crate::admin::Account) -> anyhow::Result<String> {
    let secure = if oidc::secure_session(st).await? {
        "; Secure"
    } else {
        ""
    };
    let mut b = [0u8; 32];
    rand::rng().fill_bytes(&mut b);
    let token = hex::encode(b);
    crate::admin::create_session(&st.db, &token, st.settings().session_days, account).await?;
    let max_age = st.settings().session_days * 86_400;
    Ok(format!(
        "{COOKIE}={token}; HttpOnly; SameSite=Strict; Path=/admin; Max-Age={max_age}{secure}"
    ))
}

async fn logout(State(st): State<AppState>, headers: HeaderMap) -> Response {
    if let Some(s) = session_cookie(&headers)
        && let Err(e) = db::delete_session(&st.db, &s).await
    {
        return internal(e);
    }
    (
        [(
            header::SET_COOKIE,
            format!("{COOKIE}=; HttpOnly; SameSite=Strict; Path=/admin; Max-Age=0"),
        )],
        Redirect::to("/admin/login"),
    )
        .into_response()
}

async fn htmx() -> Response {
    (
        [
            (header::CONTENT_TYPE, "application/javascript"),
            (header::CACHE_CONTROL, "public, max-age=86400"),
        ],
        include_str!("../../assets/htmx.min.js"),
    )
        .into_response()
}

// ----------------------------------------------------------------- helpers

fn render<T: Template>(t: T) -> Response {
    match t.render() {
        Ok(s) => Html(accounts::visible_forms(s, &ctx().role)).into_response(),
        Err(e) => {
            tracing::error!(error = %e, "template render failed");
            (StatusCode::INTERNAL_SERVER_ERROR, "template error").into_response()
        }
    }
}

fn period_field(value: Option<&str>, monthly: bool) -> anyhow::Result<String> {
    let value = value
        .filter(|v| !v.is_empty())
        .unwrap_or(if monthly { "monthly" } else { "none" });
    crate::budgets::Period::parse(value)?;
    Ok(value.to_owned())
}
#[derive(Default, Deserialize)]
struct BudgetWindowForm {
    budget_window: Option<String>,
    budget_days: Option<String>,
}
impl BudgetWindowForm {
    fn checked(&self) -> Result<(&str, i64), Response> {
        self.parse().map_err(|e| {
            let text = e.to_string();
            let field = if text.contains("days") {
                "budget_days"
            } else {
                "budget_window"
            };
            field_error(field, text)
        })
    }
    fn parse(&self) -> anyhow::Result<(&str, i64)> {
        let kind = self
            .budget_window
            .as_deref()
            .filter(|s| !s.is_empty())
            .unwrap_or("calendar");
        let days = self
            .budget_days
            .as_deref()
            .filter(|s| !s.is_empty())
            .unwrap_or("30")
            .parse::<i64>()
            .map_err(|_| anyhow::anyhow!("Enter rolling days from 1 to 366."))?;
        crate::budgets::Window::parse(kind, days)?;
        Ok((kind, days))
    }
}
fn parse_expiry(value: &str) -> anyhow::Result<Option<i64>> {
    if value.trim().is_empty() {
        return Ok(None);
    }
    let date = chrono::NaiveDateTime::parse_from_str(value, "%Y-%m-%dT%H:%M")
        .or_else(|_| chrono::NaiveDateTime::parse_from_str(value, "%Y-%m-%dT%H:%M:%S"))
        .map_err(|_| anyhow::anyhow!("Enter the expiry date and time in UTC."))?;
    Ok(Some(date.and_utc().timestamp()))
}
async fn set_budget(
    st: &AppState,
    table: &str,
    id: i64,
    budget: Option<i64>,
    period: &str,
    window: (&str, i64),
) -> anyhow::Result<()> {
    sqlx::query(&format!(
        "UPDATE {table} SET budget_micros=?, budget_period=?, budget_window=?, budget_days=? WHERE id=?"
    ))
    .bind(budget)
    .bind(period)
    .bind(window.0)
    .bind(window.1)
    .bind(id)
    .execute(&st.db)
    .await?;
    Ok(())
}
/// A Budget in USD: blank for no Budget, else 0 or more.
fn opt_budget(s: &str) -> Result<Option<i64>, Response> {
    match opt_usd(s)? {
        Some(v) if v < 0 => Err(field_error(
            "budget_usd",
            "A Budget must be 0 or more, or blank for no Budget.",
        )),
        v => Ok(v),
    }
}

fn opt_usd(s: &str) -> Result<Option<i64>, Response> {
    if s.trim().is_empty() {
        return Ok(None);
    }
    parse_usd(s).map(Some).ok_or_else(|| {
        field_error(
            "budget_usd",
            format!("{s} is not a dollar amount. Use digits and a dot, for example 12.50."),
        )
    })
}

/// A Markup in percent as basis points, within the range that cannot
/// overflow a derived rate.
fn percent(field: &str, s: &str) -> Result<i64, Response> {
    let Some(p) = s.trim().parse::<f64>().ok().filter(|p| p.is_finite()) else {
        return Err(field_error(
            field,
            format!("Enter the Markup as a number, for example 20. \"{s}\" is not a number."),
        ));
    };
    let bp = percent_to_bp(p);
    if bp < -10_000 {
        return Err(field_error(
            field,
            "A Markup below -100% gives a negative Price. Enter -100 or more.",
        ));
    }
    if bp > MAX_MARKUP_BP {
        return Err(field_error(field, "Enter a Markup of 1,000,000% or less."));
    }
    Ok(bp)
}

/// Forms that hide money in Simple Mode send the mode that drew them, so a
/// form from the other mode cannot clear Budgets and Rate Limits.
fn same_mode(st: &AppState, rendered: Option<&str>) -> Result<(), Response> {
    let now = if st.settings().mode == "simple" {
        "simple"
    } else {
        "full"
    };
    match rendered {
        Some(mode) if mode != now => Err(bad(
            "The dashboard mode changed after you opened this page. Reload the page and enter the change again.",
        )),
        _ => Ok(()),
    }
}

fn parse_period(value: Option<&str>, monthly: bool) -> Result<String, Response> {
    period_field(value, monthly).map_err(|e| field_error("budget_period", e))
}

fn expiry(value: &str) -> Result<Option<i64>, Response> {
    parse_expiry(value).map_err(|e| field_error("expires_at", e))
}

fn csv(s: &str) -> Vec<String> {
    s.split(',')
        .map(str::trim)
        .filter(|x| !x.is_empty())
        .map(str::to_owned)
        .collect()
}

#[derive(Deserialize, Default)]
struct LimitsForm {
    #[serde(default)]
    rpm_limit: String,
    #[serde(default)]
    tpm_limit: String,
}

impl LimitsForm {
    fn parse(&self) -> Result<Limits, Response> {
        let limit = |field: &str, s: &str| {
            let s = s.trim();
            if s.is_empty() {
                return Ok(None);
            }
            s.parse::<i64>()
                .ok()
                .filter(|&n| n >= 0)
                .map(Some)
                .ok_or_else(|| {
                    field_error(
                        field,
                        "Rate Limits must be whole numbers of 0 or more, or blank for unlimited.",
                    )
                })
        };
        Ok(Limits {
            rpm: limit("rpm_limit", &self.rpm_limit)?,
            tpm: limit("tpm_limit", &self.tpm_limit)?,
        })
    }
}

// --------------------------------------------------------------- overview

#[derive(Deserialize, Default)]
struct RangeQ {
    range: Option<String>,
}

async fn overview(_: Admin, State(st): State<AppState>, Query(q): Query<RangeQ>) -> Response {
    let range = Range::parse(q.range.as_deref());
    let now = db::now_s();
    let since = range.since(now);
    let totals = tryr!(db::totals_since(&st.db, since).await);
    let series = tryr!(db::series(&st.db, since, range.bucket()).await);
    let by_model = tryr!(db::by_model(&st.db, since).await);
    let by_provider = tryr!(db::by_provider(&st.db, since).await);
    let by_user = tryr!(db::by_user(&st.db, since).await);
    let by_team = tryr!(db::by_team(&st.db, since).await);
    let (unpriced, estimated) = tryr!(db::count_flags_since(&st.db, since).await);
    let cache_hits = tryr!(
        sqlx::query_scalar::<_, i64>(
            "SELECT COUNT(*) FROM ledger WHERE cache_hit=1 AND semantic_cache_hit=0 AND ts_ms>=?"
        )
        .bind(since.saturating_mul(1000))
        .fetch_one(&st.db)
        .await
    );
    let semantic_cache_hits = tryr!(
        sqlx::query_scalar::<_, i64>(
            "SELECT COUNT(*) FROM ledger WHERE semantic_cache_hit=1 AND ts_ms>=?"
        )
        .bind(since.saturating_mul(1000))
        .fetch_one(&st.db)
        .await
    );
    let (users, keys, requests): (bool, bool, bool) = tryr!(
        sqlx::query_as(
            "SELECT EXISTS(SELECT 1 FROM users), \
             EXISTS(SELECT 1 FROM virtual_keys WHERE revoked_at IS NULL), \
             EXISTS(SELECT 1 FROM ledger)"
        )
        .fetch_one(&st.db)
        .await
    );
    let table = st.router_table();
    let setup = SetupState {
        providers: !table.providers.is_empty(),
        models_or_routes: !table.routes.is_empty() || !st.catalog().models.is_empty(),
        users,
        keys,
        requests,
    };
    let mut page = OverviewPage::build(
        Base::new(&st),
        range,
        OverviewData {
            cache_hits,
            semantic_cache_hits,
            totals: &totals,
            series: &series,
            by_model: &by_model,
            by_provider: &by_provider,
            by_user: &by_user,
            by_team: &by_team,
            unpriced,
            estimated,
            setup,
            now,
        },
    );
    let (attempts, retried): (i64, i64) = tryr!(
        sqlx::query_as(
            "SELECT IFNULL(SUM(attempts),0),IFNULL(SUM(attempts>1),0) FROM ledger WHERE ts_ms>=?"
        )
        .bind(since * 1000)
        .fetch_one(&st.db)
        .await
    );
    page.model_price_alerts = tryr!(models_dev::alerts(&st).await);
    // Overview: only accounts that report quota or need attention. The
    // Providers page keeps the full list.
    page.quota = tryr!(quota::views(&st, None, 200).await)
        .into_iter()
        .filter(|a| !a.windows.is_empty() || a.skipped || a.state != "ok")
        .take(10)
        .collect();
    for (label, value) in &mut page.more {
        if *label == "Attempts" {
            *value = int(attempts);
        }
        if *label == "Retried requests" {
            *value = int(retried);
        }
    }
    render(page)
}

#[derive(Deserialize, Default)]
struct UsageQ {
    #[serde(flatten)]
    page: PageQuery,
    group: Option<String>,
    range: Option<String>,
    sort: Option<String>,
    direction: Option<String>,
    /// Only requests for this upstream or requested model name.
    model: Option<String>,
}

#[derive(Template)]
#[template(path = "usage.html")]
struct UsagePage {
    base: Base,
    pager: Pager,
    rows: Vec<GroupView>,
    group: String,
    range: String,
    sort: String,
    direction: &'static str,
    limit: i64,
    model: String,
    sort_options: Vec<(&'static str, &'static str)>,
    headers: Vec<UsageHeader>,
}

/// One sortable column of the Usage table.
struct UsageHeader {
    label: &'static str,
    href: String,
    numeric: bool,
    /// The `aria-sort` value of the sorted column, else empty.
    order: &'static str,
}

async fn usage(
    _: Admin,
    State(st): State<AppState>,
    OriginalUri(uri): OriginalUri,
    Query(q): Query<UsageQ>,
) -> Response {
    let base = Base::new(&st);
    let group = q.group.as_deref().unwrap_or("model");
    let range = q.range.as_deref().unwrap_or("24h");
    let mut columns = vec![
        ("Name", "key"),
        ("Requests", "requests"),
        ("Errors", "errors"),
        ("Input", "input"),
        ("Output", "output"),
        ("Latency", "latency"),
    ];
    if !base.simple {
        columns.extend([
            ("Price", "price_micros"),
            ("Cost", "cost_micros"),
            ("Profit", "profit"),
        ]);
    }
    let model = q
        .model
        .as_deref()
        .map(str::trim)
        .filter(|m| !m.is_empty())
        .map(str::to_owned);
    let requested_sort = q.sort.as_deref().unwrap_or("requests");
    let sort = columns
        .iter()
        .find_map(|(_, column)| (*column == requested_sort).then_some(*column))
        .unwrap_or("requests");
    let since = Range::parse(Some(range)).since(db::now_s());
    let mut rows = tryr!(
        db::usage_page(
            &st.db,
            since,
            group,
            sort,
            q.direction.as_deref() == Some("asc"),
            &q.page,
            model.as_deref(),
        )
        .await
    );
    let pager = Pager::offset(&uri.to_string(), &q.page, rows.len());
    rows.truncate(q.page.limit() as usize);
    let ascending = q.direction.as_deref() == Some("asc");
    let header = |&(label, column): &(&'static str, &str)| {
        // Names start A to Z, numbers start with the largest.
        let numeric = column != "key";
        let sorted = sort == column;
        let direction = match (sorted, ascending) {
            (true, true) => "desc",
            (true, false) => "asc",
            (false, _) if numeric => "desc",
            (false, _) => "asc",
        };
        UsageHeader {
            label,
            href: crate::pagination::link(
                &uri.to_string(),
                &[
                    ("page", None),
                    ("sort", Some(column.into())),
                    ("direction", Some(direction.into())),
                ],
            ),
            numeric,
            order: match (sorted, ascending) {
                (false, _) => "",
                (true, true) => "ascending",
                (true, false) => "descending",
            },
        }
    };
    let headers = columns.iter().map(header).collect();
    let group_name = match group {
        "user" | "team" | "provider" => group,
        _ => "model",
    };
    let from = day(since);
    render(UsagePage {
        base,
        pager,
        rows: rows
            .iter()
            .map(|g| {
                let mut row = GroupView::new(g);
                row.href = ledger_href(group_name, &g.key, &from);
                // A Model row replaces the Model filter; the others keep it.
                if group_name != "model" {
                    row.href = row
                        .href
                        .map(|h| crate::pagination::link(&h, &[("model", model.clone())]));
                }
                row
            })
            .collect(),
        group: group.into(),
        range: range.into(),
        sort: sort.into(),
        direction: if q.direction.as_deref() == Some("asc") {
            "asc"
        } else {
            "desc"
        },
        limit: q.page.limit(),
        model: model.unwrap_or_default(),
        headers,
        sort_options: columns,
    })
}

// ------------------------------------------------------------------ users

#[derive(Default, Deserialize)]
struct ListQ {
    #[serde(flatten)]
    page: PageQuery,
    team: Option<i64>,
    user: Option<String>,
    user_id: Option<i64>,
    revoked_after: Option<i64>,
    revoked_before: Option<i64>,
    overrides_after: Option<i64>,
    overrides_before: Option<i64>,
    /// Models: the Provider that "Add a Model" preselects.
    provider: Option<String>,
}

#[derive(Deserialize, Default)]
struct ModelSearchQ {
    #[serde(default)]
    q: String,
    #[serde(default)]
    provider: String,
    #[serde(default)]
    limit: String,
    /// Comma-separated source names, for example `route,model`.
    #[serde(default)]
    src: String,
}

/// One option of the model picker list.
struct ModelOption {
    id: String,
    source: &'static str,
    tag: &'static str,
    meta: String,
}

#[derive(Template)]
#[template(path = "model_options.html")]
struct ModelOptions {
    hits: Vec<ModelOption>,
    note: String,
}

/// "128K" or "1M" tokens.
fn context_text(n: u64) -> String {
    if n >= 1_000_000 {
        let tenths = (n + 50_000) / 100_000;
        if tenths.is_multiple_of(10) {
            format!("{}M", tenths / 10)
        } else {
            format!("{}.{}M", tenths / 10, tenths % 10)
        }
    } else if n >= 1000 {
        format!("{}K", (n + 500) / 1000)
    } else {
        n.to_string()
    }
}

/// The model picker search: `<li role="option">` items for the picker and
/// htmx, or JSON for `Accept: application/json`.
async fn search_models(
    _: Admin,
    State(st): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<ModelSearchQ>,
) -> Response {
    use crate::model_search::{DEFAULT_LIMIT, SearchCtx};
    let text: String = q.q.trim().chars().take(200).collect();
    let provider = Some(q.provider.trim().to_owned()).filter(|p| !p.is_empty());
    let scoped = provider.is_some();
    let only = Some(csv(&q.src)).filter(|v| !v.is_empty());
    let limit = q.limit.trim().parse().unwrap_or(DEFAULT_LIMIT);
    let ctx = SearchCtx {
        provider,
        state: st.clone(),
    };
    let mut hits = st
        .model_sources
        .search(&ctx, &text, limit, only.as_deref())
        .await;
    if st.settings().mode == "simple" {
        // Simple Mode shows no money.
        hits.iter_mut().for_each(|h| h.price = None);
    }
    let accept = headers
        .get(header::ACCEPT)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if !headers.contains_key("hx-request") && !accept.contains("text/html") {
        return axum::Json(hits).into_response();
    }
    let hits = hits
        .into_iter()
        .map(|h| {
            let mut meta = Vec::new();
            if h.label != h.id {
                meta.push(h.label.clone());
            }
            if !scoped
                && let Some(p) = &h.provider
                && !h.id.starts_with(&format!("{p}/"))
            {
                meta.push(p.clone());
            }
            if let Some(c) = h.context {
                meta.push(format!("{} context", context_text(c)));
            }
            if let Some(p) = &h.price {
                meta.push(p.clone());
            }
            ModelOption {
                tag: if h.source == "route" { "info" } else { "" },
                source: h.source,
                id: h.id,
                meta: meta.join(", "),
            }
        })
        .collect();
    let note = st.model_sources.connection_note(ctx.provider.as_deref());
    let mut r = render(ModelOptions { hits, note });
    r.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    r.headers_mut()
        .insert(header::VARY, HeaderValue::from_static("Accept, HX-Request"));
    r
}

/// The list that a form was sent from, and its parameters.
fn list_context(headers: &HeaderMap, path: &str) -> (String, ListQ) {
    let back = back_to(headers, path, "");
    let q = back
        .parse()
        .ok()
        .and_then(|uri| axum::extract::Query::<ListQ>::try_from_uri(&uri).ok())
        .map(|q| q.0)
        .unwrap_or_default();
    (back, q)
}

/// `back` without its cursor, for a removal that left the page empty.
fn first_page(back: &str) -> String {
    crate::pagination::link(back, &[("after", None), ("before", None)])
}

async fn chosen_id(
    st: &AppState,
    field: &str,
    kind: &str,
    value: &str,
    optional: bool,
    exact_name: bool,
) -> Result<Option<i64>, Response> {
    if optional && value.trim().is_empty() {
        return Ok(None);
    }
    let id = db::resolve_name(&st.db, kind, value, !exact_name)
        .await
        .map_err(internal)?;
    id.map(Some).ok_or_else(|| {
        field_error(
            field,
            format!(
                "No {} matches this name. Enter an exact name from the {} page.",
                if kind == "teams" { "Team" } else { "User" },
                if kind == "teams" { "Teams" } else { "Users" }
            ),
        )
    })
}

async fn users(
    _: Admin,
    State(st): State<AppState>,
    OriginalUri(uri): OriginalUri,
    Query(q): Query<ListQ>,
) -> Response {
    let users = tryr!(db::users_page(&st.db, &q.page, q.team).await);
    let mut page = UsersPage::build(Base::new(&st), &users.items);
    for user in &mut page.users {
        user.budget_view =
            tryr!(views::BudgetView::load(&st, crate::budgets::Subject::User(user.id)).await);
    }
    if let Some(id) = q.team {
        page.filter_team = tryr!(team_name(&st, id).await);
    }
    page.team_choices = tryr!(db::small_choices(&st.db, "teams").await);
    page.pager = Pager::keyset(&uri.to_string(), &q.page, &users);
    render(page)
}

async fn team_name(st: &AppState, id: i64) -> sqlx::Result<Option<String>> {
    sqlx::query_scalar("SELECT name FROM teams WHERE id=?")
        .bind(id)
        .fetch_optional(&st.db)
        .await
}

#[derive(Deserialize)]
struct UserForm {
    rendered_mode: Option<String>,
    #[serde(default)]
    name: String,
    #[serde(default)]
    team_id: String,
    team_name: Option<String>,
    #[serde(default)]
    budget_usd: String,
    monthly: Option<String>,
    budget_period: Option<String>,
    #[serde(flatten)]
    window: BudgetWindowForm,
    disabled: Option<String>,
    #[serde(flatten)]
    limits: LimitsForm,
}

async fn create_user(
    _: Admin,
    State(st): State<AppState>,
    headers: HeaderMap,
    Form(f): Form<UserForm>,
) -> Response {
    if let Err(r) = same_mode(&st, f.rendered_mode.as_deref()) {
        return r;
    }
    let window = match f.window.checked() {
        Ok(w) => w,
        Err(r) => return r,
    };
    let period = match parse_period(f.budget_period.as_deref(), f.monthly.is_some()) {
        Ok(p) => p,
        Err(r) => return r,
    };
    let name = f.name.trim();
    if name.is_empty() {
        return field_error("name", "A User needs a name.");
    }
    let budget = match opt_budget(&f.budget_usd) {
        Ok(b) => b,
        Err(r) => return r,
    };
    let limits = match f.limits.parse() {
        Ok(l) => l,
        Err(r) => return r,
    };
    let team = match chosen_id(
        &st,
        "team_name",
        "teams",
        f.team_name.as_deref().unwrap_or(&f.team_id),
        true,
        f.team_name.is_some(),
    )
    .await
    {
        Ok(id) => id,
        Err(r) => return r,
    };
    let id =
        match db::create_user_with_limits(&st.db, name, team, budget, period == "monthly", limits)
            .await
        {
            Ok(id) => id,
            Err(e) => {
                if is_unique_violation(&e) {
                    return field_error("name", format!("A User named {name} already exists."));
                }
                return internal(e);
            }
        };
    tryr!(set_budget(&st, "users", id, budget, &period, window).await);
    // Show a list that holds the new row.
    let (back, q) = list_context(&headers, "/admin/users");
    let page = tryr!(db::users_page(&st.db, &q.page, q.team).await);
    let to = if page.items.iter().any(|u| u.id == id) {
        format!("{back}#u{id}")
    } else {
        format!("/admin/users?after={}#u{id}", id - 1)
    };
    saved(&to, &format!("User {name} added."))
}

async fn update_user(
    _: Admin,
    State(st): State<AppState>,
    Path(id): Path<i64>,
    headers: HeaderMap,
    Form(f): Form<UserForm>,
) -> Response {
    if let Err(r) = same_mode(&st, f.rendered_mode.as_deref()) {
        return r;
    }
    let simple = st.settings().mode == "simple";
    let window = match f.window.checked() {
        Ok(w) => w,
        Err(r) => return r,
    };
    let period = match parse_period(f.budget_period.as_deref(), f.monthly.is_some()) {
        Ok(p) => p,
        Err(r) => return r,
    };
    // Simple Mode hides Budgets and Rate Limits; keep the stored values.
    let money = if simple {
        None
    } else {
        let budget = match opt_budget(&f.budget_usd) {
            Ok(b) => b,
            Err(r) => return r,
        };
        let limits = match f.limits.parse() {
            Ok(l) => l,
            Err(r) => return r,
        };
        Some((budget, limits))
    };
    let team = match chosen_id(
        &st,
        "team_name",
        "teams",
        f.team_name.as_deref().unwrap_or(&f.team_id),
        true,
        f.team_name.is_some(),
    )
    .await
    {
        Ok(id) => id,
        Err(r) => return r,
    };
    let mut tx = tryr!(db::begin_write(&st.db, "user_settings").await);
    // A blank name keeps the current name.
    let name = f.name.trim();
    if !name.is_empty()
        && let Err(e) = sqlx::query("UPDATE users SET name=? WHERE id=?")
            .bind(name)
            .bind(id)
            .execute(&mut *tx)
            .await
    {
        let e = anyhow::Error::from(e);
        if is_unique_violation(&e) {
            return field_error("name", format!("A User named {name} already exists."));
        }
        return internal(e);
    }
    tryr!(
        sqlx::query("UPDATE users SET team_id=?, disabled=? WHERE id=?")
            .bind(team)
            .bind(f.disabled.is_some())
            .bind(id)
            .execute(&mut *tx)
            .await
    );
    if let Some((budget, limits)) = money {
        tryr!(
            sqlx::query(
                "UPDATE users SET budget_micros=?, budget_monthly=?, budget_period=?, budget_window=?, budget_days=?, rpm_limit=?, tpm_limit=? WHERE id=?"
            )
            .bind(budget)
            .bind(period=="monthly")
            .bind(&period)
            .bind(window.0)
            .bind(window.1)
            .bind(limits.rpm)
            .bind(limits.tpm)
            .bind(id)
            .execute(&mut *tx)
            .await
        );
    }
    // The Team's rule sets now apply to each key of this User.
    if team.is_some() {
        let keys: Vec<i64> = tryr!(
            sqlx::query_scalar(
                "SELECT id FROM virtual_keys WHERE user_id=? AND revoked_at IS NULL"
            )
            .bind(id)
            .fetch_all(&mut *tx)
            .await
        );
        for key in keys {
            if tryr!(guardrails::rule_limit_exceeded(&mut tx, team, Some(key)).await) {
                return field_error("team_name", guardrails::RULE_LIMIT_MESSAGE);
            }
        }
    }
    tryr!(tx.commit().await);
    let label = if name.is_empty() {
        "User saved.".to_owned()
    } else {
        format!("User {name} saved.")
    };
    saved(
        &back_to(&headers, "/admin/users", &format!("u{id}")),
        &label,
    )
}

// ------------------------------------------------------------------ teams

async fn teams(
    _: Admin,
    State(st): State<AppState>,
    OriginalUri(uri): OriginalUri,
    Query(q): Query<PageQuery>,
) -> Response {
    let teams = tryr!(db::teams_page(&st.db, &q).await);
    let mut page = TeamsPage::build(Base::new(&st), &teams.items, &st.catalog());
    for team in &mut page.teams {
        team.mcp_access = tryr!(crate::mcp::data::access(&st.db, "teams", team.id).await);
        team.budget_view =
            tryr!(views::BudgetView::load(&st, crate::budgets::Subject::Team(team.id)).await);
    }
    page.pager = Pager::keyset(&uri.to_string(), &q, &teams);
    render(page)
}

#[derive(Deserialize)]
struct NameForm {
    rendered_mode: Option<String>,
    #[serde(default)]
    name: String,
    #[serde(default)]
    budget_usd: String,
    budget_period: Option<String>,
    #[serde(flatten)]
    window: BudgetWindowForm,
}

async fn create_team(_: Admin, State(st): State<AppState>, Form(f): Form<NameForm>) -> Response {
    if let Err(r) = same_mode(&st, f.rendered_mode.as_deref()) {
        return r;
    }
    let window = match f.window.checked() {
        Ok(w) => w,
        Err(r) => return r,
    };
    let period = match parse_period(f.budget_period.as_deref(), false) {
        Ok(p) => p,
        Err(r) => return r,
    };
    let budget = match opt_budget(&f.budget_usd) {
        Ok(b) => b,
        Err(r) => return r,
    };
    let name = f.name.trim();
    if name.is_empty() {
        return field_error("name", "A Team needs a name.");
    }
    let id = match db::create_team(&st.db, name).await {
        Ok(id) => id,
        Err(e) => {
            if is_unique_violation(&e) {
                return field_error("name", format!("A Team named {name} already exists."));
            }
            return internal(e);
        }
    };
    if st.settings().mode != "simple" {
        tryr!(set_budget(&st, "teams", id, budget, &period, window).await);
    }
    saved("/admin/teams", &format!("Team {name} added."))
}

async fn rename_team(
    _: Admin,
    State(st): State<AppState>,
    Path(id): Path<i64>,
    headers: HeaderMap,
    Form(f): Form<NameForm>,
) -> Response {
    if let Err(r) = same_mode(&st, f.rendered_mode.as_deref()) {
        return r;
    }
    let window = match f.window.checked() {
        Ok(w) => w,
        Err(r) => return r,
    };
    let period = match parse_period(f.budget_period.as_deref(), false) {
        Ok(p) => p,
        Err(r) => return r,
    };
    let budget = match opt_budget(&f.budget_usd) {
        Ok(b) => b,
        Err(r) => return r,
    };
    let name = f.name.trim();
    if name.is_empty() {
        return field_error("name", "A Team needs a name.");
    }
    if let Err(e) = sqlx::query("UPDATE teams SET name=? WHERE id=?")
        .bind(name)
        .bind(id)
        .execute(&st.db)
        .await
    {
        let e = anyhow::Error::from(e);
        if is_unique_violation(&e) {
            return field_error("name", format!("A Team named {name} already exists."));
        }
        return internal(e);
    }
    // Overrides show the Team name from the catalog.
    if st.settings().mode != "simple" {
        tryr!(set_budget(&st, "teams", id, budget, &period, window).await);
    }
    tryr!(st.reload_catalog().await);
    saved(
        &back_to(&headers, "/admin/teams", &format!("t{id}")),
        &format!("Team {name} saved."),
    )
}

/// The first Route with a request rule for this Team.
async fn route_for_team(st: &AppState, team: i64) -> anyhow::Result<Option<String>> {
    let rows: Vec<(String, String)> =
        sqlx::query_as("SELECT name, rules FROM routes ORDER BY name")
            .fetch_all(&st.db)
            .await?;
    for (name, raw) in rows {
        let rules: Vec<crate::route_rules::Rule> = serde_json::from_str(&raw)?;
        if rules.iter().any(|r| r.conditions.team_id == Some(team)) {
            return Ok(Some(name));
        }
    }
    Ok(None)
}

async fn delete_team(
    _: Admin,
    State(st): State<AppState>,
    Path(id): Path<i64>,
    headers: HeaderMap,
) -> Response {
    let batch: bool = tryr!(
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM batch_jobs WHERE team_id=?)")
            .bind(id)
            .fetch_one(&st.db)
            .await
    );
    // A Team id can be used again, and a rule would then apply to the new Team.
    if let Some(route) = tryr!(route_for_team(&st, id).await) {
        return bad(format!(
            "A request rule of Route {route} uses this Team. Change that rule first."
        ));
    }
    let (users, used): (i64, bool) = tryr!(
        sqlx::query_as(
            "SELECT (SELECT COUNT(*) FROM users WHERE team_id=?1), \
             EXISTS(SELECT 1 FROM cards WHERE team_id=?1) OR EXISTS(SELECT 1 FROM ledger WHERE team_id=?1)"
        )
        .bind(id)
        .fetch_one(&st.db)
        .await
    );
    if users > 0 {
        return bad("This Team has Users. Move its Users to another Team first.");
    }
    if used {
        return bad(
            "This Team has price overrides or Ledger Entries, so it stays for the records. Rename it instead.",
        );
    }
    if batch {
        return bad(
            "Batch jobs refer to this Team, so it stays for the records. Rename it instead.",
        );
    }
    let name: Option<String> = tryr!(
        sqlx::query_scalar("DELETE FROM teams WHERE id=? RETURNING name")
            .bind(id)
            .fetch_optional(&st.db)
            .await
    );
    match name {
        Some(name) => {
            let (mut back, q) = list_context(&headers, "/admin/teams");
            if tryr!(db::teams_page(&st.db, &q.page).await)
                .items
                .is_empty()
            {
                back = first_page(&back);
            }
            saved(&back, &format!("Team {name} deleted."))
        }
        None => bad("Team not found. Reload the page."),
    }
}

// ------------------------------------------------------------------- keys

/// The User filter of the key list: `user_id` is an ID, `user` is a name.
async fn key_filter(st: &AppState, q: &ListQ) -> Result<Option<i64>, Response> {
    if q.user_id.is_some() {
        return Ok(q.user_id);
    }
    match q.user.as_deref() {
        Some(v) if !v.is_empty() => chosen_id(st, "user", "users", v, false, true).await,
        _ => Ok(None),
    }
}

async fn keys_page(st: &AppState, q: ListQ, uri: &str) -> Response {
    let filter = match key_filter(st, &q).await {
        Ok(id) => id,
        Err(r) => return r,
    };
    let active = tryr!(db::keys_page(&st.db, &q.page, filter, false).await);
    let revoked_q = PageQuery {
        after: q.revoked_after,
        before: q.revoked_before,
        ..q.page.clone()
    };
    let revoked = tryr!(db::keys_page(&st.db, &revoked_q, filter, true).await);
    let pager = Pager::keyset(uri, &q.page, &active);
    let mut revoked_pager = Pager::keyset(uri, &revoked_q, &revoked);
    revoked_pager.next = revoked.next.map(|id| {
        crate::pagination::link(
            uri,
            &[
                ("revoked_before", None),
                ("revoked_after", Some(id.to_string())),
            ],
        )
    });
    revoked_pager.prev = revoked.prev.map(|id| {
        crate::pagination::link(
            uri,
            &[
                ("revoked_after", None),
                ("revoked_before", Some(id.to_string())),
            ],
        )
    });
    let mut keys = active.items;
    keys.extend(revoked.items);
    let mut page = KeysPage::build(
        Base::new(st),
        KeysData {
            keys: &keys,
            new_key: None,
        },
    );
    page.pager = pager;
    for key in page.keys.iter_mut().chain(page.revoked.iter_mut()) {
        key.mcp_access = tryr!(crate::mcp::data::access(&st.db, "keys", key.id).await);
        key.budget_view =
            tryr!(views::BudgetView::load(st, crate::budgets::Subject::Key(key.id)).await);
        let expires: Option<i64> = tryr!(
            sqlx::query_scalar("SELECT expires_at FROM virtual_keys WHERE id=?")
                .bind(key.id)
                .fetch_one(&st.db)
                .await
        );
        key.unavailable = key
            .provider_names
            .split(", ")
            .filter(|n| !n.is_empty())
            .filter(|n| !st.router_table().providers.iter().any(|p| p.name == *n))
            .map(str::to_owned)
            .collect();
        key.expired = expires.is_some_and(|t| t <= db::now_s());
        key.expires = expires
            .and_then(|t| chrono::DateTime::from_timestamp(t, 0))
            .map(|t| t.format("%Y-%m-%dT%H:%M").to_string())
            .unwrap_or_default();
    }
    page.provider_choices = tryr!(db::small_choices(&st.db, "providers").await);
    page.user_choices = tryr!(db::small_choices(&st.db, "users").await);
    page.revoked_total = tryr!(db::revoked_key_count(&st.db, &q.page.q, filter).await);
    page.revoked_pager = revoked_pager;
    page.pager.label = "Active key pages".into();
    page.pager.search_label = "Search by label, User or key prefix";
    page.revoked_pager.label = "Revoked key pages".into();
    page.revoked_open = q.revoked_after.is_some() || q.revoked_before.is_some();
    page.filter_user = match filter {
        Some(id) => tryr!(
            sqlx::query_scalar("SELECT name FROM users WHERE id=?")
                .bind(id)
                .fetch_optional(&st.db)
                .await
        ),
        None => None,
    };
    page.has_users = tryr!(
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM users)")
            .fetch_one(&st.db)
            .await
    );
    render(page)
}

async fn keys(
    _: Admin,
    State(st): State<AppState>,
    OriginalUri(uri): OriginalUri,
    Query(q): Query<ListQ>,
) -> Response {
    keys_page(&st, q, &uri.to_string()).await
}

/// Checks Allowed models: each name must be a Route, a catalog Model (or
/// alias), or `provider/model` with a known Provider. Names that the key
/// already `stored` stay valid.
fn validate_allowed_models(
    st: &AppState,
    names: &[String],
    stored: &[String],
) -> Result<(), Response> {
    let table = st.router_table();
    let catalog = st.catalog();
    for name in names {
        let known = stored.contains(name)
            || table.routes.iter().any(|r| &r.name == name)
            || catalog.resolve(name).is_some()
            || name
                .split_once('/')
                .is_some_and(|(p, m)| !m.is_empty() && table.providers.iter().any(|x| x.name == p));
        if !known {
            return Err(field_error(
                "allowed_models",
                format!(
                    "Unknown model: {name}. Use a Model name, a Route name, or provider/model."
                ),
            ));
        }
    }
    Ok(())
}

#[derive(Deserialize)]
struct KeyForm {
    user_id: i64,
    #[serde(default)]
    label: String,
    #[serde(default)]
    allowed_models: String,
    #[serde(flatten)]
    limits: LimitsForm,
}

async fn create_key(
    _: Admin,
    State(st): State<AppState>,
    headers: HeaderMap,
    Form(pairs): Form<Vec<(String, String)>>,
) -> Response {
    let access: Vec<String> = pairs
        .iter()
        .filter(|(k, _)| k == "allowed_providers")
        .flat_map(|(_, v)| csv(v))
        .collect();
    if let Err(r) = validate_provider_access(&st, &access, &[]) {
        return r;
    }
    let fields: std::collections::HashMap<_, _> = pairs.into_iter().collect();
    let window_form = BudgetWindowForm {
        budget_window: fields.get("budget_window").cloned(),
        budget_days: fields.get("budget_days").cloned(),
    };
    if let Err(r) = same_mode(&st, fields.get("rendered_mode").map(String::as_str)) {
        return r;
    }
    let window = match window_form.checked() {
        Ok(w) => w,
        Err(r) => return r,
    };
    let period = match parse_period(fields.get("budget_period").map(String::as_str), false) {
        Ok(p) => p,
        Err(r) => return r,
    };
    let budget = match opt_budget(
        fields
            .get("budget_usd")
            .map(String::as_str)
            .unwrap_or_default(),
    ) {
        Ok(b) => b,
        Err(r) => return r,
    };
    let expires = match expiry(
        fields
            .get("expires_at")
            .map(String::as_str)
            .unwrap_or_default(),
    ) {
        Ok(e) => e,
        Err(r) => return r,
    };
    let user_id = match chosen_id(
        &st,
        "user_name",
        "users",
        fields
            .get("user_name")
            .or_else(|| fields.get("user_id"))
            .map(String::as_str)
            .unwrap_or_default(),
        false,
        fields.contains_key("user_name"),
    )
    .await
    {
        Ok(Some(id)) => id,
        Ok(None) => unreachable!(),
        Err(r) => return r,
    };
    let f = KeyForm {
        user_id,
        label: fields.get("label").cloned().unwrap_or_default(),
        allowed_models: fields.get("allowed_models").cloned().unwrap_or_default(),
        limits: LimitsForm {
            rpm_limit: fields.get("rpm_limit").cloned().unwrap_or_default(),
            tpm_limit: fields.get("tpm_limit").cloned().unwrap_or_default(),
        },
    };
    let limits = match f.limits.parse() {
        Ok(l) => l,
        Err(r) => return r,
    };
    let allowed = csv(&f.allowed_models);
    if let Err(r) = validate_allowed_models(&st, &allowed, &[]) {
        return r;
    }
    let allowed = if allowed.is_empty() {
        None
    } else {
        Some(allowed)
    };
    let (id, key) =
        tryr!(db::create_key_with_limits(&st.db, f.user_id, f.label.trim(), allowed, limits).await);
    tryr!(db::update_key_providers(&st.db, id, &access).await);
    tryr!(
        sqlx::query("UPDATE virtual_keys SET expires_at=? WHERE id=?")
            .bind(expires)
            .bind(id)
            .execute(&st.db)
            .await
    );
    if st.settings().mode != "simple" {
        tryr!(set_budget(&st, "virtual_keys", id, budget, &period, window).await);
    }
    // The key shows once, on a page without other forms. "Done" goes back to
    // a list that holds the new row.
    let (back, q) = list_context(&headers, "/admin/keys");
    let filter = key_filter(&st, &q).await.unwrap_or_default();
    let shown = tryr!(db::keys_page(&st.db, &q.page, filter, false).await)
        .items
        .iter()
        .any(|k| k.id == id);
    let back = if shown {
        back
    } else {
        format!("/admin/keys?after={}", id - 1)
    };
    // `done` makes the address differ, so that the link loads the list.
    let done = format!(
        "{}#k{id}",
        crate::pagination::link(&back, &[("done", Some(id.to_string()))])
    );
    let user: String = tryr!(
        sqlx::query_scalar("SELECT name FROM users WHERE id=?")
            .bind(f.user_id)
            .fetch_one(&st.db)
            .await
    );
    let base = Base::new(&st);
    let example = format!(
        "curl {}/chat/completions \\\n  -H \"Authorization: Bearer {key}\" \\\n  -H \"Content-Type: application/json\" \\\n  -d '{{\"model\": \"MODEL\", \"messages\": [{{\"role\": \"user\", \"content\": \"Hello\"}}]}}'",
        base.proxy_url
    );
    render(KeysPage::build(
        base,
        KeysData {
            keys: &[],
            new_key: Some(NewKey {
                secret: key,
                user,
                label: f.label.trim().to_owned(),
                example,
                done,
            }),
        },
    ))
}

/// Names that the key already `stored` stay valid, also when their Provider
/// is deleted.
fn validate_provider_access(
    st: &AppState,
    access: &[String],
    stored: &[String],
) -> Result<(), Response> {
    if access.iter().any(|name| {
        !stored.contains(name) && !st.router_table().providers.iter().any(|p| &p.name == name)
    }) {
        return Err(field_error(
            "allowed_providers",
            "Unknown Provider in Provider Access. Reload the page and try again.",
        ));
    }
    Ok(())
}

/// The stored Provider Access and Allowed models of one key.
async fn key_lists(st: &AppState, id: i64) -> anyhow::Result<(Vec<String>, Vec<String>)> {
    let row: Option<(Option<String>, Option<String>)> =
        sqlx::query_as("SELECT allowed_providers, allowed_models FROM virtual_keys WHERE id=?")
            .bind(id)
            .fetch_optional(&st.db)
            .await?;
    let list = |s: Option<String>| -> Vec<String> {
        s.and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    };
    Ok(row.map_or_else(Default::default, |(p, m)| (list(p), list(m))))
}

/// An empty Provider Access allows every API-key Provider, so a restricted key
/// loses its restriction only on an explicit choice.
fn keeps_restriction(access: &[String], stored: &[String], clear: bool) -> Result<(), Response> {
    if access.is_empty() && !stored.is_empty() && !clear {
        return Err(field_error(
            "allowed_providers",
            "Choose Providers, or select \"Allow all API-key Providers\" to remove the restriction.",
        ));
    }
    Ok(())
}

/// The label of a key, or its prefix, for messages.
async fn key_name(st: &AppState, id: i64) -> sqlx::Result<Option<String>> {
    sqlx::query_scalar("SELECT COALESCE(NULLIF(label,''),prefix) FROM virtual_keys WHERE id=?")
        .bind(id)
        .fetch_optional(&st.db)
        .await
}
/// The edit form of one key: label, Allowed models, Provider Access, expiry
/// and, in Full Mode, Budget and Rate Limits.
async fn update_key(
    _: Admin,
    State(st): State<AppState>,
    Path(id): Path<i64>,
    headers: HeaderMap,
    Form(pairs): Form<Vec<(String, String)>>,
) -> Response {
    let sent = |name: &str| {
        pairs
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.clone())
    };
    let field = |name: &str| sent(name).unwrap_or_default();
    if let Err(r) = same_mode(&st, sent("rendered_mode").as_deref()) {
        return r;
    }
    let mut access: Vec<String> = pairs
        .iter()
        .filter(|(k, _)| k == "allowed_providers")
        .flat_map(|(_, v)| csv(v))
        .collect();
    let (stored_access, stored_models) = tryr!(key_lists(&st, id).await);
    let clear = sent("clear_providers").is_some();
    if clear {
        access.clear();
    }
    if let Err(r) = validate_provider_access(&st, &access, &stored_access)
        .and_then(|()| keeps_restriction(&access, &stored_access, clear))
    {
        return r;
    }
    let models = sent("allowed_models").map(|v| csv(&v));
    if let Some(models) = &models
        && let Err(r) = validate_allowed_models(&st, models, &stored_models)
    {
        return r;
    }
    let limits = LimitsForm {
        rpm_limit: field("rpm_limit"),
        tpm_limit: field("tpm_limit"),
    };
    let expires = match expiry(&field("expires_at")) {
        Ok(e) => e,
        Err(r) => return r,
    };
    let window_form = BudgetWindowForm {
        budget_window: Some(field("budget_window")),
        budget_days: Some(field("budget_days")),
    };
    let window = match window_form.checked() {
        Ok(w) => w,
        Err(r) => return r,
    };
    let period = match parse_period(Some(&field("budget_period")), false) {
        Ok(p) => p,
        Err(r) => return r,
    };
    let budget = match opt_budget(&field("budget_usd")) {
        Ok(b) => b,
        Err(r) => return r,
    };
    // Simple Mode hides Rate Limits; keep the stored values.
    if st.settings().mode != "simple" {
        let limits = match limits.parse() {
            Ok(l) => l,
            Err(r) => return r,
        };
        tryr!(db::update_key_limits(&st.db, id, limits).await);
        tryr!(set_budget(&st, "virtual_keys", id, budget, &period, window).await);
    }
    tryr!(
        sqlx::query("UPDATE virtual_keys SET expires_at=?, label=COALESCE(?, label) WHERE id=?")
            .bind(expires)
            .bind(sent("label").map(|l| l.trim().to_owned()))
            .bind(id)
            .execute(&st.db)
            .await
    );
    if let Some(models) = models {
        let models =
            (!models.is_empty()).then(|| serde_json::to_string(&models).unwrap_or_default());
        tryr!(
            sqlx::query("UPDATE virtual_keys SET allowed_models=? WHERE id=?")
                .bind(models)
                .bind(id)
                .execute(&st.db)
                .await
        );
    }
    tryr!(db::update_key_providers(&st.db, id, &access).await);
    let name = tryr!(key_name(&st, id).await).unwrap_or_default();
    saved(
        &back_to(&headers, "/admin/keys", &format!("k{id}")),
        &format!("Virtual Key {name} saved."),
    )
}

async fn update_key_providers(
    _: Admin,
    State(st): State<AppState>,
    Path(id): Path<i64>,
    headers: HeaderMap,
    Form(pairs): Form<Vec<(String, String)>>,
) -> Response {
    let clear = pairs.iter().any(|(k, _)| k == "clear_providers");
    let mut access: Vec<String> = pairs
        .into_iter()
        .filter(|(k, _)| k == "allowed_providers")
        .flat_map(|(_, v)| csv(&v))
        .collect();
    let (stored, _) = tryr!(key_lists(&st, id).await);
    if clear {
        access.clear();
    }
    if let Err(r) = validate_provider_access(&st, &access, &stored)
        .and_then(|()| keeps_restriction(&access, &stored, clear))
    {
        return r;
    }
    tryr!(db::update_key_providers(&st.db, id, &access).await);
    saved(
        &back_to(&headers, "/admin/keys", &format!("k{id}")),
        "Provider Access saved.",
    )
}

async fn update_key_limits(
    _: Admin,
    State(st): State<AppState>,
    Path(id): Path<i64>,
    headers: HeaderMap,
    Form(f): Form<LimitsForm>,
) -> Response {
    let limits = match f.parse() {
        Ok(l) => l,
        Err(r) => return r,
    };
    tryr!(db::update_key_limits(&st.db, id, limits).await);
    saved(
        &back_to(&headers, "/admin/keys", &format!("k{id}")),
        "Rate Limits saved.",
    )
}

async fn revoke_key(
    _: Admin,
    State(st): State<AppState>,
    Path(id): Path<i64>,
    headers: HeaderMap,
) -> Response {
    tryr!(db::revoke_key(&st.db, id).await);
    let name = tryr!(key_name(&st, id).await).unwrap_or_default();
    let (mut back, q) = list_context(&headers, "/admin/keys");
    let user = key_filter(&st, &q).await.unwrap_or_default();
    if tryr!(db::keys_page(&st.db, &q.page, user, false).await)
        .items
        .is_empty()
    {
        back = first_page(&back);
    }
    saved(&back, &format!("Virtual Key {name} revoked."))
}

// ----------------------------------------------------------------- models

async fn models(
    _: Admin,
    State(st): State<AppState>,
    OriginalUri(uri): OriginalUri,
    Query(q): Query<ListQ>,
) -> Response {
    let ids = tryr!(db::model_ids_page(&st.db, &q.page, q.team).await);
    let cat = st.catalog();
    let wanted: std::collections::HashSet<_> = ids.items.iter().copied().collect();
    let mut selected: Vec<_> = cat
        .models
        .iter()
        .filter(|m| wanted.contains(&m.id))
        .collect();
    selected.sort_by_key(|m| m.id);
    let providers = st
        .router_table()
        .providers
        .iter()
        .take(1)
        .map(|p| p.name.clone())
        .collect();
    let mut page = ModelsPage::build(Base::new(&st), &selected, cat.default_markup_bp, providers);
    page.provider_choices = tryr!(db::small_choices(&st.db, "providers").await);
    if let Some(p) = q.provider.as_deref().filter(|p| {
        st.router_table()
            .providers
            .iter()
            .any(|known| known.name == *p)
    }) {
        page.new_provider = p.into();
    }
    if let Some(id) = q.team {
        page.filter_team = tryr!(team_name(&st, id).await);
    }
    page.pager = Pager::keyset(&uri.to_string(), &q.page, &ids);
    render(page)
}

/// Form fields for one set of rates plus Context Tiers.
#[derive(Deserialize, Default)]
struct RatesForm {
    #[serde(default)]
    input: String,
    #[serde(default)]
    output: String,
    #[serde(default)]
    cache_read: String,
    #[serde(default)]
    cache_write_5m: String,
    #[serde(default)]
    cache_write_1h: String,
    #[serde(default)]
    image_input: String,
    #[serde(default)]
    image_output: String,
    #[serde(default)]
    service_units: String,
    #[serde(default)]
    batch_multiplier_bp: String,
    #[serde(default)]
    tiers: String,
    /// The check box "Input and Output are $0 on purpose".
    #[serde(default)]
    allow_zero: String,
}

/// What a set of rates is for. It selects the error messages.
#[derive(Clone, Copy)]
enum CardUse {
    NewModel,
    Cost,
    Price,
}

const RATE_LABELS: [&str; 8] = [
    "Input",
    "Output",
    "Cache read",
    "Cache write 5m",
    "Cache write 1h",
    "Image input",
    "Image output",
    "Service units",
];

const RATE_FIELDS: [&str; 8] = [
    "input",
    "output",
    "cache_read",
    "cache_write_5m",
    "cache_write_1h",
    "image_input",
    "image_output",
    "service_units",
];

/// One rate in dollars per million tokens. Blank is 0; negative is refused.
fn rate(field: &str, label: &str, s: &str) -> Result<i64, Response> {
    let t = s.trim();
    if t.is_empty() {
        return Ok(0);
    }
    match parse_usd(t) {
        Some(v) if (0..=MAX_RATE_MICROS).contains(&v) => Ok(v),
        Some(v) if v > 0 => Err(field_error(
            field,
            format!("The {label} rate must be $1,000,000 or less per million tokens."),
        )),
        Some(_) => Err(field_error(
            field,
            format!("The {label} rate must be 0 or more."),
        )),
        None => Err(field_error(
            field,
            format!(
                "The {label} rate \"{t}\" is not a dollar amount. Use digits and a dot, for example 2.50."
            ),
        )),
    }
}

fn rates_of(v: [i64; 8]) -> Rates {
    Rates {
        input: v[0],
        output: v[1],
        cache_read: v[2],
        cache_write_5m: v[3],
        cache_write_1h: v[4],
        image_input: v[5],
        image_output: v[6],
        service_units: v[7],
    }
}

impl RatesForm {
    fn fields(&self) -> [&str; 8] {
        [
            &self.input,
            &self.output,
            &self.cache_read,
            &self.cache_write_5m,
            &self.cache_write_1h,
            &self.image_input,
            &self.image_output,
            &self.service_units,
        ]
    }

    /// The card in the form. All fields blank gives `None`: the caller
    /// decides what no card means, and never saves a $0 card for it. A card
    /// with Input and Output both 0 needs the `allow_zero` check box.
    fn card(&self, card: CardUse) -> Result<Option<CardRates>, Response> {
        if self.fields().iter().all(|s| s.trim().is_empty()) && self.tiers.trim().is_empty() {
            return Ok(None);
        }
        let mut v = [0; 8];
        for (i, s) in self.fields().iter().enumerate() {
            v[i] = rate(RATE_FIELDS[i], RATE_LABELS[i], s)?;
        }
        let base = rates_of(v);
        let tiers = parse_tiers(&self.tiers)?;
        if base.input == 0
            && base.output == 0
            && base.service_units == 0
            && self.allow_zero.is_empty()
        {
            return Err(field_error(
                "input",
                match card {
                    CardUse::NewModel => {
                        "The Input and Output rates are 0, so the requests of this Model would have no Cost and would not be flagged as Unpriced. Select \"Input and Output are $0 on purpose\" to save a $0 Cost Card, or leave all rates blank to keep the Model Unpriced."
                    }
                    CardUse::Cost => {
                        "The Input and Output rates are 0, so the requests of this Model would have no Cost. Select \"Input and Output are $0 on purpose\" to save a $0 Cost Card."
                    }
                    CardUse::Price => {
                        "The Input and Output rates are 0, so Users would pay nothing for this Model. Select \"Input and Output are $0 on purpose\" to save a $0 Price."
                    }
                },
            ));
        }
        let batch_multiplier_bp = if self.batch_multiplier_bp.trim().is_empty() {
            None
        } else {
            Some(
                self.batch_multiplier_bp
                    .trim()
                    .parse::<u16>()
                    .map_err(|_| {
                        field_error(
                            "batch_multiplier_bp",
                            "Batch multiplier must be whole basis points from 0 to 65535.",
                        )
                    })?,
            )
        };
        Ok(Some(CardRates {
            base,
            tiers,
            batch_multiplier_bp,
        }))
    }
}

/// One tier per line: `above_input_tokens input output cache_read
/// cache_write_5m cache_write_1h [image_input image_output]`.
fn parse_tiers(s: &str) -> Result<Vec<ContextTier>, Response> {
    const HELP: &str = "Write 6, 8 or 9 numbers: the input tokens above which the tier applies, then the Input, Output, Cache read, Cache write 5m and Cache write 1h rates, optionally Image input and Image output, then Service units.";
    let mut out = vec![];
    for (n, line) in s.lines().map(str::trim).enumerate() {
        let n = n + 1;
        if line.is_empty() {
            continue;
        }
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() != 6 && parts.len() != 8 && parts.len() != 9 {
            return Err(field_error(
                "tiers",
                format!("Context Tier line {n} has {} numbers. {HELP}", parts.len()),
            ));
        }
        let above: i64 = parts[0].parse().ok().filter(|v| *v >= 0).ok_or_else(|| {
            field_error(
                "tiers",
                format!(
                    "Context Tier line {n} must start with a whole number of input tokens, for example 200000. \"{}\" is not one.",
                    parts[0]
                ),
            )
        })?;
        let mut v = [0; 8];
        for (i, p) in parts[1..].iter().enumerate() {
            v[i] = rate(
                "tiers",
                &format!("Context Tier line {n} {}", RATE_LABELS[i]),
                p,
            )?;
        }
        out.push(ContextTier {
            above_input_tokens: above,
            rates: rates_of(v),
        });
    }
    Ok(out)
}

/// A note for the success message when Input or Output is 0 but not both.
fn zero_note(r: &Rates) -> &'static str {
    match (r.input == 0, r.output == 0) {
        (true, false) => " The Input rate is 0, so input tokens are free.",
        (false, true) => " The Output rate is 0, so output tokens are free.",
        _ => "",
    }
}

const COMMA_NAME: &str =
    "A Model name cannot contain a comma, because lists of allowed Models use commas.";

/// Model names and aliases must not overlap, so that each model string
/// resolves to one Model. `own` is the Model that is being changed.
fn check_names(
    st: &AppState,
    own: Option<i64>,
    name: &str,
    aliases: &[String],
) -> Result<(), Response> {
    let cat = st.catalog();
    let others: Vec<_> = cat.models.iter().filter(|m| Some(m.id) != own).collect();
    if let Some(m) = others.iter().find(|m| m.aliases.iter().any(|a| a == name)) {
        return Err(field_error(
            "name",
            format!(
                "{name} is already an alias of Model {}. Choose another name, or remove the alias from that Model first.",
                m.name
            ),
        ));
    }
    for a in aliases {
        if a == name {
            return Err(field_error(
                "aliases",
                format!("The alias {a} is the same as the Model name. Remove it from the aliases."),
            ));
        }
        if let Some(m) = others
            .iter()
            .find(|m| &m.name == a || m.aliases.contains(a))
        {
            return Err(field_error(
                "aliases",
                format!(
                    "The alias {a} is already used by Model {}. Choose another alias.",
                    m.name
                ),
            ));
        }
    }
    Ok(())
}

#[derive(Deserialize)]
struct NewModelForm {
    #[serde(default)]
    name: String,
    #[serde(default)]
    provider: String,
    #[serde(default)]
    aliases: String,
    #[serde(flatten)]
    rates: RatesForm,
}

async fn create_model(
    _: Admin,
    State(st): State<AppState>,
    Form(f): Form<NewModelForm>,
) -> Response {
    let _guard = st.settings_write.lock().await;
    let name = f.name.trim();
    if name.is_empty() {
        return field_error("name", "Enter a name for the Model, for example gpt-4o.");
    }
    if name.contains(',') {
        return field_error("name", COMMA_NAME);
    }
    if f.provider.is_empty() {
        return field_error(
            "provider",
            "Add a Provider first. A Model needs a Provider.",
        );
    }
    if !st
        .router_table()
        .providers
        .iter()
        .any(|p| p.name == f.provider)
    {
        return field_error(
            "provider",
            "Unknown Provider. Reload the page and choose a Provider from the list.",
        );
    }
    let aliases = csv(&f.aliases);
    if let Err(r) = check_names(&st, None, name, &aliases) {
        return r;
    }
    let simple = st.settings().mode == "simple";
    // Simple Mode has no cards. In Full Mode, blank rates give no Cost Card:
    // the Model stays Unpriced and its requests are flagged.
    let rates = if simple {
        None
    } else {
        match f.rates.card(CardUse::NewModel) {
            Ok(r) => r,
            Err(r) => return r,
        }
    };
    let id = match db::create_model(&st.db, name, &f.provider, &aliases).await {
        Ok(id) => id,
        Err(e) if is_unique_violation(&e) => {
            return field_error(
                "name",
                format!(
                    "A Model named {name} already exists. Choose another name, or open that Model to change it."
                ),
            );
        }
        Err(e) => return internal(e),
    };
    if let Some(rates) = &rates {
        tryr!(db::add_cost_card(&st.db, id, rates).await);
    }
    tryr!(st.reload_catalog().await);
    let message = match &rates {
        Some(r) => format!("Model {name} added.{}", zero_note(&r.base)),
        None if !simple => format!(
            "Model {name} added with no Cost Card. Its requests are Unpriced until you add a Cost Card."
        ),
        None => format!("Model {name} added."),
    };
    saved(&format!("/admin/models/{id}"), &message)
}

async fn model_detail(
    _: Admin,
    State(st): State<AppState>,
    Path(id): Path<i64>,
    OriginalUri(uri): OriginalUri,
    Query(mut q): Query<ListQ>,
) -> Response {
    let cat = st.catalog();
    let Some(m) = cat.models.iter().find(|m| m.id == id) else {
        return page_error_with(
            StatusCode::NOT_FOUND,
            "Model not found",
            "No Model has this ID. It was deleted, or the address is wrong.",
            ("/admin/models", "Go to Models"),
        );
    };
    q.page.limit = Some(20);
    let history = tryr!(db::history_page(&st.db, id, &q.page).await);
    let override_q = PageQuery {
        after: q.overrides_after,
        before: q.overrides_before,
        limit: Some(20),
        ..Default::default()
    };
    let teams = tryr!(db::override_teams_page(&st.db, id, &override_q).await);
    let mut page = ModelPage::build(
        Base::new(&st),
        m,
        cat.default_markup_bp,
        &history.items,
        &teams.items,
    );
    page.pager = Pager::keyset(&uri.to_string(), &q.page, &history);
    page.team_choices = tryr!(db::small_choices(&st.db, "teams").await);
    page.provider_choices = tryr!(db::small_choices(&st.db, "providers").await);
    page.pager.label = "Card history pages".into();
    page.models_dev = tryr!(models_dev::detail_view(&st, id).await);
    page.override_pager = Pager::keyset(&uri.to_string(), &override_q, &teams);
    page.override_pager.label = "Team override pages".into();
    page.override_pager.next = teams.next.map(|id| {
        crate::pagination::link(
            &uri.to_string(),
            &[
                ("overrides_before", None),
                ("overrides_after", Some(id.to_string())),
            ],
        )
    });
    page.override_pager.prev = teams.prev.map(|id| {
        crate::pagination::link(
            &uri.to_string(),
            &[
                ("overrides_after", None),
                ("overrides_before", Some(id.to_string())),
            ],
        )
    });
    render(page)
}

/// The name of the Model that a form was rendered for. SQLite can give a
/// deleted Model's id to a new Model, so `expect` must match when it is sent.
/// The caller holds `settings_write`.
async fn listed_model(st: &AppState, id: i64, expect: Option<&str>) -> Result<String, Response> {
    // The database decides: the catalog in memory can be older than a row.
    let name: Option<String> = sqlx::query_scalar("SELECT name FROM models WHERE id=?")
        .bind(id)
        .fetch_optional(&st.db)
        .await
        .map_err(|e| internal(e.into()))?;
    name.filter(|name| expect.is_none_or(|e| e == name))
        .ok_or_else(|| bad("This Model changed in another tab. Reload the page and try again."))
}

#[derive(Deserialize)]
struct ExpectForm {
    expect: Option<String>,
}

#[derive(Deserialize)]
struct CostForm {
    expect: Option<String>,
    #[serde(flatten)]
    rates: RatesForm,
}

#[derive(Deserialize)]
struct ModelForm {
    expect: Option<String>,
    /// Blank keeps the name.
    #[serde(default)]
    name: String,
    #[serde(default)]
    provider: String,
    #[serde(default)]
    aliases: String,
    /// The context length in tokens. Empty clears it; absent keeps it.
    context_tokens: Option<String>,
    /// The output limit in tokens. Empty clears it; absent keeps it.
    max_output_tokens: Option<String>,
}

/// One optional token limit of the Model form. Empty means unknown.
fn token_limit(field: &str, label: &str, raw: &str) -> Result<Option<i64>, Response> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Ok(None);
    }
    match raw.parse::<i64>() {
        Ok(n) if n > 0 => Ok(Some(n)),
        _ => Err(field_error(
            field,
            format!(
                "{label} must be a whole number above 0. Leave the field empty if you do not know the value."
            ),
        )),
    }
}

async fn update_model(
    _: Admin,
    State(st): State<AppState>,
    Path(id): Path<i64>,
    Form(f): Form<ModelForm>,
) -> Response {
    let _guard = st.settings_write.lock().await;
    let old = match listed_model(&st, id, f.expect.as_deref()).await {
        Ok(name) => name,
        Err(r) => return r,
    };
    if !st
        .router_table()
        .providers
        .iter()
        .any(|p| p.name == f.provider)
    {
        return field_error(
            "provider",
            "Unknown Provider. Reload the page and choose a Provider from the list.",
        );
    }
    let aliases = csv(&f.aliases);
    let name = Some(f.name.trim())
        .filter(|n| !n.is_empty())
        .unwrap_or(&old);
    if let Err(r) = check_names(&st, Some(id), name, &aliases) {
        return r;
    }
    // A request without a limit field keeps the stored value.
    let stored = st.catalog().models.iter().find(|m| m.id == id).cloned();
    let stored = stored.as_ref();
    let context_tokens = match &f.context_tokens {
        Some(raw) => match token_limit("context_tokens", "The context length", raw) {
            Ok(v) => v,
            Err(r) => return r,
        },
        None => stored.and_then(|m| m.context_tokens),
    };
    let max_output_tokens = match &f.max_output_tokens {
        Some(raw) => match token_limit("max_output_tokens", "The output limit", raw) {
            Ok(v) => v,
            Err(r) => return r,
        },
        None => stored.and_then(|m| m.max_output_tokens),
    };
    if name != old {
        if name.contains(',') {
            return field_error("name", COMMA_NAME);
        }
        if st.catalog().models.iter().any(|m| m.name == name) {
            return field_error(
                "name",
                format!("A Model named {name} already exists. Choose another name."),
            );
        }
        // A key allowlist follows a rename, and a Route wins over a Model:
        // the new name would give each key access to that Route.
        if st.router_table().routes.iter().any(|r| r.name == name) {
            return field_error(
                "name",
                format!("A Route named {name} exists. Choose another name."),
            );
        }
        // The longest prefix wins, so ask the catalog as it would be.
        let mut next = (*st.catalog()).clone();
        if let Some(m) = next.models.iter_mut().find(|m| m.id == id) {
            m.name = name.to_owned();
            m.aliases = aliases.clone();
        }
        let lost = |sent: &str| next.resolve(sent).is_none_or(|m| m.id != id);
        if let Some(u) = route_uses(&st, id).iter().find(|u| lost(&u.sent)) {
            let RouteUse {
                route,
                sent,
                fallback,
            } = u;
            let message = if *fallback {
                format!(
                    "Route {route} uses the Fallback {sent}. Change that Fallback first, or keep {sent} as an alias."
                )
            } else {
                format!(
                    "Route {route} uses the name {sent}. Change that Deployment first, or keep {sent} as an alias."
                )
            };
            return field_error("name", message);
        }
        // The key allowlists name a Model too. A Route name is that Route,
        // and the rename rewrites the old name itself.
        let keys: Vec<(String, String)> = tryr!(
            sqlx::query_as(
                "SELECT COALESCE(NULLIF(k.label, ''), k.prefix), a.value \
                 FROM virtual_keys k, json_each(k.allowed_models) a \
                 WHERE k.revoked_at IS NULL AND json_valid(k.allowed_models) ORDER BY k.id"
            )
            .fetch_all(&st.db)
            .await
        );
        let table = st.router_table();
        let cat = st.catalog();
        if let Some((key, allowed)) = keys.iter().find(|(_, a)| {
            *a != old
                && !table.routes.iter().any(|r| r.name == *a)
                && cat.resolve(a).is_some_and(|m| m.id == id)
                && lost(a)
        }) {
            return field_error(
                "name",
                format!(
                    "Virtual Key {key} allows the name {allowed}. Change its Models first, or keep {allowed} as an alias."
                ),
            );
        }
        let route_name = st.router_table().routes.iter().any(|r| r.name == old);
        tryr!(db::rename_model(&st.db, id, &old, name, route_name).await);
    }
    tryr!(
        db::update_model(
            &st.db,
            id,
            &f.provider,
            &aliases,
            context_tokens,
            max_output_tokens
        )
        .await
    );
    tryr!(st.reload_catalog().await);
    saved(
        &format!("/admin/models/{id}"),
        &format!("Model {name} saved."),
    )
}

/// A model name in a Route that resolves to a Model.
struct RouteUse {
    route: String,
    sent: String,
    fallback: bool,
}

/// The Deployments and Fallbacks that resolve to this Model, as the runtime
/// resolves them: a Fallback that names a Route is that Route.
fn route_uses(st: &AppState, id: i64) -> Vec<RouteUse> {
    let cat = st.catalog();
    let table = st.router_table();
    let is_it = |name: &str| cat.resolve(name).is_some_and(|m| m.id == id);
    let mut uses = Vec::new();
    for r in &table.routes {
        let add = |sent: &String, fallback| RouteUse {
            route: r.name.clone(),
            sent: sent.clone(),
            fallback,
        };
        uses.extend(
            r.deployments
                .iter()
                .filter(|d| is_it(&d.model))
                .map(|d| add(&d.model, false)),
        );
        uses.extend(
            r.fallbacks
                .iter()
                .filter(|f| !table.routes.iter().any(|r| r.name == **f) && is_it(f))
                .map(|f| add(f, true)),
        );
    }
    uses
}

async fn delete_model(
    _: Admin,
    State(st): State<AppState>,
    Path(id): Path<i64>,
    Form(f): Form<ExpectForm>,
) -> Response {
    let _guard = st.settings_write.lock().await;
    let name = match listed_model(&st, id, f.expect.as_deref()).await {
        Ok(name) => name,
        Err(r) => return r,
    };
    if let Some(u) = route_uses(&st, id).first() {
        let route = &u.route;
        return bad(if u.fallback {
            format!(
                "Route {route} uses this Model as a Fallback. Remove the Fallback or delete the Route first."
            )
        } else {
            format!(
                "Route {route} uses this Model. Remove that Deployment or delete the Route first."
            )
        });
    }
    if let Some(why) = tryr!(db::model_use(&st.db, id).await) {
        return bad(format!("Model {name} {why}"));
    }
    tryr!(db::delete_model(&st.db, id).await);
    tryr!(st.reload_catalog().await);
    saved("/admin/models", &format!("Model {name} deleted."))
}

async fn set_cost(
    _: Admin,
    State(st): State<AppState>,
    Path(id): Path<i64>,
    Form(f): Form<CostForm>,
) -> Response {
    let _guard = st.settings_write.lock().await;
    if let Err(r) = listed_model(&st, id, f.expect.as_deref()).await {
        return r;
    }
    let rates = match f.rates.card(CardUse::Cost) {
        Ok(Some(r)) => r,
        Ok(None) => {
            return bad(
                "Enter the rates. A Cost Card needs at least the Input and Output rates, in $ per million tokens.",
            );
        }
        Err(r) => return r,
    };
    tryr!(db::add_cost_card(&st.db, id, &rates).await);
    tryr!(st.reload_catalog().await);
    saved(
        &format!("/admin/models/{id}#cost"),
        &format!(
            "Cost Card saved as a new Card Version.{}",
            zero_note(&rates.base)
        ),
    )
}

#[derive(Deserialize)]
struct PriceForm {
    expect: Option<String>,
    /// "default", "markup" or "rates". For Team overrides, "default" removes it.
    mode: String,
    #[serde(default)]
    team_id: String,
    team_name: Option<String>,
    #[serde(default)]
    markup_percent: String,
    #[serde(flatten)]
    rates: RatesForm,
}

impl PriceForm {
    fn spec(&self) -> Result<Option<PriceSpec>, Response> {
        match self.mode.as_str() {
            "default" => Ok(None),
            "markup" => {
                let t = self.markup_percent.trim();
                if t.is_empty() {
                    return Err(field_error(
                        "markup_percent",
                        "Enter the Markup in percent, for example 25. Or choose another option.",
                    ));
                }
                Ok(Some(PriceSpec::MarkupBp(percent("markup_percent", t)?)))
            }
            "rates" => match self.rates.card(CardUse::Price)? {
                Some(r) => Ok(Some(PriceSpec::Rates(r))),
                None => Err(bad(
                    "Enter the Price rates: at least Input and Output, in $ per million tokens. Or choose another option.",
                )),
            },
            _ => Err(bad("Choose how to set the Price.")),
        }
    }
}

/// A note for the success message when explicit Price rates are not more
/// than the Cost Card rates, over every billable class.
fn margin_note(st: &AppState, id: i64, spec: Option<&PriceSpec>) -> String {
    let Some(PriceSpec::Rates(p)) = spec else {
        return String::new();
    };
    let cat = st.catalog();
    let Some((_, c)) = cat
        .models
        .iter()
        .find(|m| m.id == id)
        .and_then(|m| m.cost.as_ref())
    else {
        return String::new();
    };
    let values = |r: &Rates| {
        [
            r.input,
            r.output,
            r.cache_read,
            r.cache_write_5m,
            r.cache_write_1h,
            r.image_input,
            r.image_output,
            r.service_units,
        ]
    };
    let billable: Vec<_> = RATE_LABELS
        .into_iter()
        .zip(values(&p.base))
        .zip(values(&c.base))
        .map(|((label, price), cost)| (label, price, cost))
        .filter(|&(_, price, cost)| price != 0 || cost != 0)
        .collect();
    let lower: Vec<_> = billable
        .iter()
        .filter(|(_, price, cost)| price < cost)
        .map(|(label, ..)| *label)
        .collect();
    if !lower.is_empty() {
        format!(
            " The Price is lower than the Cost for {}.",
            lower.join(" and ")
        )
    } else if !billable.is_empty() && billable.iter().all(|(_, price, cost)| price == cost) {
        " The Price is the same as the Cost, so there is no margin.".into()
    } else {
        String::new()
    }
}

async fn set_price(
    _: Admin,
    State(st): State<AppState>,
    Path(id): Path<i64>,
    Form(f): Form<PriceForm>,
) -> Response {
    let _guard = st.settings_write.lock().await;
    if let Err(r) = listed_model(&st, id, f.expect.as_deref()).await {
        return r;
    }
    let spec = match f.spec() {
        Ok(s) => s,
        Err(r) => return r,
    };
    match &spec {
        Some(s) => tryr!(db::add_price_card(&st.db, id, None, s).await),
        None => tryr!(db::add_null_price_card(&st.db, id, None).await),
    };
    tryr!(st.reload_catalog().await);
    saved(
        &format!("/admin/models/{id}#price"),
        &format!(
            "Price Card saved as a new Card Version.{}",
            margin_note(&st, id, spec.as_ref())
        ),
    )
}

async fn set_team_price(
    _: Admin,
    State(st): State<AppState>,
    Path(id): Path<i64>,
    headers: HeaderMap,
    Form(f): Form<PriceForm>,
) -> Response {
    let _guard = st.settings_write.lock().await;
    if let Err(r) = listed_model(&st, id, f.expect.as_deref()).await {
        return r;
    }
    let team = match chosen_id(
        &st,
        "team_name",
        "teams",
        f.team_name.as_deref().unwrap_or(&f.team_id),
        false,
        f.team_name.is_some(),
    )
    .await
    {
        Ok(Some(id)) => id,
        Ok(None) => unreachable!(),
        Err(r) => return r,
    };
    let spec = match f.spec() {
        Ok(s) => s,
        Err(r) => return r,
    };
    let message = match &spec {
        Some(s) => {
            tryr!(db::add_price_card(&st.db, id, Some(team), s).await);
            "Team override saved."
        }
        None => {
            tryr!(db::add_null_price_card(&st.db, id, Some(team)).await);
            "Team override removed. The Team pays the Model Price."
        }
    };
    tryr!(st.reload_catalog().await);
    let row = match &spec {
        Some(_) => format!("override-{team}"),
        None => "team-prices".into(),
    };
    saved(
        &back_to(&headers, &format!("/admin/models/{id}"), &row),
        &format!("{message}{}", margin_note(&st, id, spec.as_ref())),
    )
}

#[derive(Deserialize)]
struct SettingsForm {
    #[serde(default)]
    default_markup_percent: String,
}

/// The one editor of the Default Markup (on the Models page).
async fn set_settings(
    _: Admin,
    State(st): State<AppState>,
    Form(f): Form<SettingsForm>,
) -> Response {
    let _guard = st.settings_write.lock().await;
    let value = f.default_markup_percent.trim();
    let field = "default_markup_percent";
    if value.is_empty() {
        return field_error(
            field,
            "Enter the Default Markup in percent, for example 20.",
        );
    }
    let bp = match percent(field, value) {
        Ok(b) => b,
        Err(r) => return r,
    };
    let mut cfg = tryr!(crate::settings::load(&st.db, &st.secret_key).await).0;
    cfg.server.default_markup_percent = match value.parse() {
        Ok(v) => v,
        Err(_) => {
            return field_error(
                field,
                "Enter the Default Markup as a number, for example 20.",
            );
        }
    };
    if let Err(e) = cfg.validate() {
        return field_error(field, e);
    }
    tryr!(db::set_default_markup_bp(&st.db, bp).await);
    tryr!(st.reload_catalog().await);
    saved("/admin/models#markup", "Default Markup saved.")
}

// ----------------------------------------------------------------- ledger

#[derive(Deserialize, Default)]
struct LedgerQ {
    cursor: Option<String>,
    rule: Option<String>,
    status: Option<String>,
    error_class: Option<String>,
    provider_key: Option<String>,
    has_retries: Option<String>,
    entry: Option<i64>,
    filter: Option<String>,
    user: Option<String>,
    provider: Option<String>,
    model: Option<String>,
    from: Option<String>,
    to: Option<String>,
    before: Option<String>,
    after: Option<i64>,
    limit: Option<i64>,
}

/// Ledger Entries per page.
const LEDGER_PAGE: i64 = 100;

fn some_text(v: &Option<String>) -> Option<&str> {
    v.as_deref().map(str::trim).filter(|v| !v.is_empty())
}

impl LedgerQ {
    /// The Ledger address with these filters, another tab and a page.
    fn link(&self, filter: &str, before: Option<i64>) -> String {
        let mut url = reqwest::Url::parse("http://x/admin/ledger").expect("static URL");
        {
            let mut q = url.query_pairs_mut();
            if filter != "all" {
                q.append_pair("filter", filter);
            }
            for (k, v) in [
                ("user", &self.user),
                ("rule", &self.rule),
                ("status", &self.status),
                ("error_class", &self.error_class),
                ("provider_key", &self.provider_key),
                ("has_retries", &self.has_retries),
                ("provider", &self.provider),
                ("model", &self.model),
                ("from", &self.from),
                ("to", &self.to),
            ] {
                if let Some(v) = some_text(v) {
                    q.append_pair(k, v);
                }
            }
            if let Some(limit) = self.limit {
                q.append_pair("limit", &limit.clamp(1, 200).to_string());
            }
            if let Some(b) = before {
                q.append_pair("before", &b.to_string());
            }
        }
        match url.query() {
            Some(q) if !q.is_empty() => format!("/admin/ledger?{q}"),
            _ => "/admin/ledger".into(),
        }
    }
}

/// A `YYYY-MM-DD` day as Unix milliseconds at 00:00 UTC.
fn day_ms(s: &str) -> Option<i64> {
    let d = chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d").ok()?;
    Some(d.and_hms_opt(0, 0, 0)?.and_utc().timestamp_millis())
}

async fn ledger_query(
    st: &AppState,
    q: &LedgerQ,
    simple: bool,
) -> Result<(db::LedgerQuery, &'static str, Option<String>), Response> {
    let (filter, name) = match some_text(&q.filter) {
        None | Some("all") => (LedgerFilter::All, "all"),
        Some("errors") => (LedgerFilter::Errors, "errors"),
        Some("unpriced") if !simple => (LedgerFilter::Unpriced, "unpriced"),
        Some("estimated") if !simple => (LedgerFilter::Estimated, "estimated"),
        // Simple Mode has no money filters; an unknown filter shows all.
        Some(_) => return Err(Redirect::to(&q.link("all", None)).into_response()),
    };
    let mut error = None;
    let mut date = |v: &Option<String>, next_day: bool| {
        let v = some_text(v)?;
        match day_ms(v) {
            Some(ms) => Some(if next_day { ms + 86_400_000 } else { ms }),
            None => {
                error =
                    Some("Use the date format YYYY-MM-DD. The Ledger ignores this date.".into());
                None
            }
        }
    };
    let (from_ms, to_ms) = (date(&q.from, false), date(&q.to, true));
    let user_id = match chosen_id(
        st,
        "user",
        "users",
        some_text(&q.user).unwrap_or_default(),
        true,
        false,
    )
    .await
    {
        Ok(id) => id,
        Err(_) => {
            error = Some("No User matches this name. Enter an exact User name.".into());
            Some(-1)
        }
    };
    let status = some_text(&q.status).map(str::parse::<i64>);
    let provider_key = some_text(&q.provider_key).map(str::parse::<i64>);
    let has_retries = some_text(&q.has_retries).map(str::parse::<bool>);
    let invalid = if matches!(status, Some(Err(_))) {
        Some("The Status filter must be a number, for example 429. Change it and try again.")
    } else if provider_key
        .as_ref()
        .is_some_and(|k| !matches!(k, Ok(n) if *n > 0))
    {
        Some("The Provider Key filter must be a Key number, 1 or higher. Change it and try again.")
    } else if matches!(has_retries, Some(Err(_))) {
        Some("The Retries filter must be true or false. Choose a value from the list.")
    } else {
        None
    };
    let mut user_id = user_id;
    if let Some(message) = invalid {
        error = Some(message.into());
        // Show no entries: a dropped value would show more than was asked for.
        user_id = Some(-1);
    }
    let limit = q.limit.unwrap_or(LEDGER_PAGE).clamp(1, 200);
    let query = db::LedgerQuery {
        rule: some_text(&q.rule).map(str::to_owned),
        status: status.and_then(Result::ok),
        error_class: some_text(&q.error_class).map(str::to_owned),
        provider_key: provider_key
            .and_then(Result::ok)
            .filter(|i| *i > 0)
            .map(|i| i - 1),
        has_retries: has_retries.and_then(Result::ok),
        filter,
        user_id,
        provider: some_text(&q.provider).map(str::to_owned),
        model: some_text(&q.model).map(str::to_owned),
        from_ms,
        to_ms,
        before_id: some_text(&q.before).and_then(|b| b.parse().ok()),
        after_id: q.after,
        limit: limit + 1,
    };
    Ok((query, name, error))
}

async fn ledger(
    _: Admin,
    State(st): State<AppState>,
    OriginalUri(uri): OriginalUri,
    Query(q): Query<LedgerQ>,
) -> Response {
    let base = Base::new(&st);
    let (query, name, error) = match ledger_query(&st, &q, base.simple).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let filter = query.filter;
    let user_id = query.user_id;
    let limit = query.limit - 1;
    let live_cursor = st.ledger_live.cursor();
    let mut rows = tryr!(db::ledger_window(&st.db, &query).await);
    let more = rows.len() as i64 > limit;
    rows.truncate(limit as usize);
    if q.after.is_some() {
        rows.reverse();
    }
    let next = if q.after.is_some() || more {
        rows.last().map(|r| {
            crate::pagination::link(
                &uri.to_string(),
                &[("after", None), ("before", Some(r.id.to_string()))],
            )
        })
    } else {
        None
    };
    let prev = if q.after.is_some() && more || q.after.is_none() && query.before_id.is_some() {
        rows.first().map(|r| {
            crate::pagination::link(
                &uri.to_string(),
                &[("before", None), ("after", Some(r.id.to_string()))],
            )
        })
    } else {
        None
    };
    let pager = Pager {
        label: "Ledger pages".into(),
        next,
        prev,
        shown: rows.len(),
        ..Default::default()
    };
    let detail = match q.entry {
        Some(id) => tryr!(db::ledger_entry(&st.db, id).await),
        None => None,
    };
    let labels = tryr!(settings::key_labels(&st, &rows).await);
    let key_label = |provider: &str, index: i64| labels.get(&(provider.to_owned(), index)).cloned();
    let unpriced = if filter == LedgerFilter::Unpriced {
        tryr!(db::unpriced_models(&st.db).await)
    } else {
        vec![]
    };
    // The flag is from the time of the request: ask the current catalog.
    let catalog = st.catalog();
    let (unpriced_models, ready_models) = unpriced
        .into_iter()
        .partition(|m| catalog.quote(Some(m), None, &Default::default()).unpriced);
    let uri = uri.to_string();
    let here = |changes: &[(&str, Option<String>)]| crate::pagination::link(&uri, changes);
    let older_or_newer = q.after.is_some() || some_text(&q.before).is_some();
    let first_page =
        older_or_newer.then(|| here(&[("before", None), ("after", None), ("entry", None)]));
    let today = chrono::Utc::now().date_naive();
    let ranges = [("Today", 0), ("7 days", 6), ("30 days", 29)]
        .into_iter()
        .map(|(label, days)| {
            let from = today - chrono::Days::new(days);
            let href = here(&[
                ("before", None),
                ("after", None),
                ("entry", None),
                ("from", Some(from.to_string())),
                ("to", Some(today.to_string())),
            ]);
            (label, href)
        })
        .collect();
    let custom_limit = q.limit.map(|_| limit);
    let page_size = custom_limit.map(|l| l.to_string());
    let without_filters = |tab: &str| {
        crate::pagination::link(
            "/admin/ledger",
            &[
                ("filter", (tab != "all").then(|| tab.to_owned())),
                ("limit", page_size.clone()),
            ],
        )
    };
    let export_href = crate::pagination::link(&q.link(name, None), &[("limit", None)]).replacen(
        "/admin/ledger",
        "/admin/ledger.csv",
        1,
    );
    let view = |r: &db::LedgerRow| {
        let mut v = LedgerView::build(r, &key_label);
        v.link_from(&uri);
        v
    };
    let filters = LedgerFilterView {
        rule: q.rule.clone().unwrap_or_default(),
        status: q.status.clone().unwrap_or_default(),
        error_class: q.error_class.clone().unwrap_or_default(),
        provider_key: q.provider_key.clone().unwrap_or_default(),
        has_retries: q.has_retries.clone().unwrap_or_default(),
        provider_choices: tryr!(db::small_choices(&st.db, "providers").await),
        user_choices: tryr!(db::small_choices(&st.db, "users").await),
        user: q.user.clone().unwrap_or_default(),
        provider: query.provider.clone().unwrap_or_default(),
        model: query.model.clone().unwrap_or_default(),
        from: some_text(&q.from).unwrap_or_default().to_owned(),
        to: some_text(&q.to).unwrap_or_default().to_owned(),
        active: user_id.is_some()
            || query.rule.is_some()
            || query.status.is_some()
            || query.error_class.is_some()
            || query.provider_key.is_some()
            || query.has_retries.is_some()
            || query.provider.is_some()
            || query.model.is_some()
            || some_text(&q.from).is_some()
            || some_text(&q.to).is_some(),
        limit: custom_limit,
    };
    render(LedgerPage {
        live_cursor,
        detail_id: q.entry,
        attempts: if let Some(id) = q.entry {
            tryr!(crate::observability::attempts(&st.db, id).await)
        } else {
            vec![]
        },
        // Captured bodies can hold prompts and personal data: Owners and
        // Admins only. A Viewer never causes a decryption.
        bodies: if let Some(id) = q.entry.filter(|_| ctx().role != "viewer") {
            tryr!(crate::observability::bodies(&st.db, &st.secret_key, id).await)
        } else {
            None
        },
        pager,
        rows: rows.iter().map(view).collect(),
        detail: detail.as_ref().map(view),
        close_href: here(&[("entry", None)]),
        first_page,
        ranges,
        export_href,
        all_href: without_filters("all"),
        clear_href: without_filters(name),
        ready_models,
        filter: name,
        filters,
        tab_all: q.link("all", None),
        tab_unpriced: q.link("unpriced", None),
        tab_estimated: q.link("estimated", None),
        tab_errors: q.link("errors", None),
        error,
        page_size: limit,
        unpriced_models,
        base,
    })
}

/// The most rows that one CSV export holds.
const CSV_ROWS: usize = 10_000;

/// A CSV field. Clients choose some texts, so a spreadsheet must not read one
/// as a formula.
fn csv_text(s: &str) -> String {
    let s = if s.starts_with(['=', '+', '-', '@', '\t', '\r']) {
        format!("'{s}")
    } else {
        s.to_owned()
    };
    if s.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", s.replace('"', "\"\""))
    } else {
        s
    }
}

/// Exact US dollars for a spreadsheet: six decimals, no symbol.
fn csv_usd(micros: i64) -> String {
    let sign = if micros < 0 { "-" } else { "" };
    let m = micros.unsigned_abs();
    format!("{sign}{}.{:06}", m / 1_000_000, m % 1_000_000)
}

fn csv_flags(r: &db::LedgerRow, simple: bool) -> String {
    let mut flags = Vec::new();
    if !r.hook_summary.is_empty() {
        flags.push(r.hook_summary.clone());
    }
    if !r.guardrail_rules.is_empty() {
        flags.push(format!("guardrail: {}", r.guardrail_rules));
    }
    for (set, flag) in [
        (r.semantic_cache_hit, "semantic_cache_hit"),
        (r.cache_hit && !r.semantic_cache_hit, "cache hit"),
        (r.semantic_cache_embed, "semantic_cache_embed"),
        (r.captured, "captured"),
        (r.streamed, "stream"),
        (r.unpriced && !simple, "unpriced"),
        (r.estimated && !simple, "estimated"),
        (r.client_aborted, "client aborted"),
    ] {
        if set {
            flags.push(flag.into());
        }
    }
    flags.join("; ")
}

/// The filtered Ledger as CSV, newest first. It ignores the page.
async fn ledger_csv(_: Admin, State(st): State<AppState>, Query(q): Query<LedgerQ>) -> Response {
    let simple = st.settings().mode == "simple";
    let (mut query, _, error) = match ledger_query(&st, &q, simple).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    if let Some(error) = error {
        // An ignored value would export more than the Operator asked for.
        return page_error(StatusCode::BAD_REQUEST, &error);
    }
    (query.before_id, query.after_id, query.limit) = (None, None, 200);
    let money = if simple {
        ""
    } else {
        "Price (USD),Cost (USD),"
    };
    let mut out = format!(
        "Entry,Time (UTC),User,Virtual Key,Model,Provider,Status,Flags,Tokens in,Tokens out,{money}Latency (ms)\r\n"
    );
    let mut count = 0;
    while count < CSV_ROWS {
        query.limit = 200.min((CSV_ROWS - count) as i64);
        let rows = tryr!(db::ledger_window(&st.db, &query).await);
        for r in &rows {
            let time = chrono::DateTime::from_timestamp_millis(r.ts_ms)
                .map(|t| t.format("%Y-%m-%d %H:%M:%S").to_string())
                .unwrap_or_default();
            let model = r.model.as_deref().or(r.requested_model.as_deref());
            let money = if simple {
                String::new()
            } else {
                format!("{},{},", csv_usd(r.price_micros), csv_usd(r.cost_micros))
            };
            out.push_str(&format!(
                "{},{time},{},{},{},{},{},{},{},{},{money}{}\r\n",
                r.id,
                csv_text(&r.user),
                csv_text(&r.key_label),
                csv_text(model.unwrap_or_default()),
                csv_text(&r.provider),
                r.status,
                csv_text(&csv_flags(r, simple)),
                r.input,
                r.output,
                r.latency_ms,
            ));
        }
        count += rows.len();
        match rows.last() {
            Some(last) if rows.len() as i64 == query.limit => query.before_id = Some(last.id),
            _ => break,
        }
    }
    (
        [
            (header::CONTENT_TYPE, "text/csv; charset=utf-8"),
            (
                header::CONTENT_DISPOSITION,
                "attachment; filename=\"ledger.csv\"",
            ),
        ],
        out,
    )
        .into_response()
}

async fn reprice(_: Admin, State(st): State<AppState>) -> Response {
    if st.settings().mode == "simple" {
        return Redirect::to("/admin/ledger").into_response();
    }
    let n = tryr!(db::reprice_unpriced(&st.db, &st.catalog()).await);
    let message = match n {
        0 => "No entries were priced. The Models below still have no Cost Card.".to_owned(),
        1 => "Priced 1 entry.".to_owned(),
        n => format!("Priced {n} entries."),
    };
    saved("/admin/ledger?filter=unpriced", &message)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn safe_next_accepts_only_local_dashboard_addresses() {
        for good in [
            "/admin",
            "/admin/ledger?provider=a&status=200",
            "/admin?range=7d",
        ] {
            assert_eq!(safe_next(good), Some(good));
        }
        for bad in [
            "",
            "admin",
            "https://evil.example/admin",
            "//evil.example/admin",
            "/admin//evil.example",
            "/admin\\evil.example",
            "/\\evil.example",
            "/administrator",
            "/elsewhere",
            "/admin/x\r\ny",
            "/admin/login",
            "/admin/logout",
        ] {
            assert_eq!(safe_next(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn back_to_keeps_the_list_parameters_of_the_same_page() {
        let headers = |referer: &str| {
            let mut h = HeaderMap::new();
            h.insert(header::HOST, "host:1".parse().unwrap());
            h.insert(header::REFERER, referer.parse().unwrap());
            h
        };
        let h = headers("http://host:1/admin/users?q=a+b&page=2&evil=1&team=3#old");
        assert_eq!(
            back_to(&h, "/admin/users", "user-7"),
            "/admin/users?q=a+b&page=2&team=3#user-7"
        );
        assert_eq!(
            back_to(&h, "/admin/users", ""),
            "/admin/users?q=a+b&page=2&team=3"
        );
        let kept = "pool_page=2&pool_provider=p&deployments_page=3&deployments_route=r&revoked_after=4&revoked_before=5&added=a&created=c";
        let h = headers(&format!("http://host:1/admin/keys?{kept}&evil=1"));
        assert_eq!(
            back_to(&h, "/admin/keys", ""),
            format!("/admin/keys?{kept}")
        );
        let h = headers("http://host:1/admin/users?q=a+b&page=2&evil=1&team=3#old");
        // Another page or another origin gives no query.
        assert_eq!(back_to(&h, "/admin/keys", "k"), "/admin/keys#k");
        let h = headers("http://other/admin/users?page=2");
        assert_eq!(back_to(&h, "/admin/users", ""), "/admin/users");
        assert_eq!(
            back_to(&HeaderMap::new(), "/admin/users", ""),
            "/admin/users"
        );
    }
}
