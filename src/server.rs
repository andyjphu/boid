use crate::{
    api::Client,
    runtime::{Create, Hub, MessageTimings},
    terminal::TerminalHub,
};
use anyhow::{Context, Result, bail};
use axum::{
    Json, Router,
    body::Body,
    extract::{DefaultBodyLimit, Path, Query, Request, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    middleware::{self, Next},
    response::{
        Html, IntoResponse, Redirect, Response, Sse,
        sse::{Event, KeepAlive},
    },
    routing::{delete, get, post},
};
use futures_util::{StreamExt, stream};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    convert::Infallible,
    io::Write,
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::PathBuf,
    sync::Arc,
    time::Instant,
};
use tokio::sync::{Notify, broadcast};
use uuid::Uuid;

#[path = "credential_routes.rs"]
mod credential_routes;
#[path = "image_routes.rs"]
mod image_routes;

#[derive(Clone)]
struct App {
    hub: Hub,
    wiki_root: Option<Arc<PathBuf>>,
    wiki_source: Option<Arc<PathBuf>>,
    token: Arc<String>,
    shutdown: Arc<Notify>,
    auth: Option<Arc<crate::chatgpt::Auth>>,
    api_key_available: bool,
    browser_auth: Arc<crate::browser_auth::BrowserAuth>,
}
type ApiResult<T> = std::result::Result<T, (StatusCode, Json<Value>)>;
fn invalid(error: impl std::fmt::Display) -> (StatusCode, Json<Value>) {
    (
        StatusCode::BAD_REQUEST,
        Json(json!({"error":error.to_string()})),
    )
}

pub fn token_file() -> Result<PathBuf> {
    let path = match std::env::var_os("BOID_STATE_DIR") {
        Some(path) => PathBuf::from(path),
        None => {
            PathBuf::from(std::env::var_os("HOME").context("HOME or BOID_STATE_DIR is required.")?)
                .join(".local/share/boid")
        }
    };
    Ok(path.join("token"))
}
pub fn read_token() -> Result<String> {
    let token = match std::env::var("BOID_TOKEN") {
        Ok(token) => token,
        Err(_) => std::fs::read_to_string(token_file()?)
            .context("Start `boid serve` first, or set BOID_TOKEN for its server.")?,
    };
    let token = token.trim().to_owned();
    if token.len() < 24
        || token.len() > 128
        || !token
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    {
        bail!("BOID_TOKEN must contain 24 to 128 letters, digits, hyphens or underscores.");
    }
    Ok(token)
}
fn ensure_token() -> Result<String> {
    if std::env::var_os("BOID_TOKEN").is_some() || token_file()?.exists() {
        return read_token();
    }
    let path = token_file()?;
    let dir = path.parent().unwrap();
    std::fs::create_dir_all(dir)?;
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    let token = Uuid::new_v4().simple().to_string();
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?;
    file.write_all(token.as_bytes())?;
    Ok(token)
}
pub async fn serve() -> Result<()> {
    let site = crate::site_config::SiteConfig::load()?;
    serve_configured(Client::new()?, Some(site)).await
}
#[cfg(test)]
pub(crate) async fn serve_client(client: Client) -> Result<()> {
    serve_configured(client, None).await
}
async fn serve_configured(
    client: Client,
    site: Option<crate::site_config::SiteConfig>,
) -> Result<()> {
    let address = std::env::var("BOID_LISTEN").unwrap_or_else(|_| "127.0.0.1:7734".into());
    let listener = tokio::net::TcpListener::bind(&address).await.context("Cannot bind Boid server. The default port permits one server; connect to the running server instead of starting another.")?;
    let token = ensure_token()?;
    let state_dir = token_file()?
        .parent()
        .context("State directory has no parent.")?
        .to_path_buf();
    let auth = client.auth.clone();
    let api_key_available = client.key_available();
    let hub = match &site {
        Some(config) => Hub::open_with_kb_prompt(
            client,
            state_dir.clone(),
            config.prompt_path.clone(),
            config.prompt.clone(),
            config.kb.clone(),
        )?,
        None => Hub::open(client, state_dir.clone())?,
    };
    let (mut wiki_builder, wiki_root) = match &site {
        Some(config) => {
            let (builder, root) = crate::wiki::Builder::start(config, &state_dir)?;
            (Some(builder), Some(Arc::new(root)))
        }
        None => (None, None),
    };
    let browser_auth = crate::browser_auth::BrowserAuth::open(state_dir.clone(), token.clone())?;
    let terminals = TerminalHub::open(std::env::current_dir()?, state_dir, hub.clone())?;
    let shutdown = Arc::new(Notify::new());
    let app = App {
        wiki_root,
        wiki_source: site.as_ref().map(|s| Arc::new(s.kb.clone())),
        hub: hub.clone(),
        token: Arc::new(token.clone()),
        shutdown: shutdown.clone(),
        auth,
        api_key_available,
        browser_auth: browser_auth.clone(),
    };
    let protected = Router::new()
        .route("/wiki", get(|| async { Redirect::temporary("/wiki/") }))
        .route("/wiki/", get(wiki_index))
        .route(
            "/wiki/api/document",
            get(wiki_document).put(wiki_save_document),
        )
        .route("/wiki/{*path}", get(wiki_file))
        .merge(credential_routes::routes())
        .merge(image_routes::routes())
        .route("/api/login", post(login))
        .route("/api/server", get(server_info))
        .route("/api/shutdown", post(shutdown_server))
        .route("/api/config", get(config))
        .route("/api/screens", get(screens).post(add_screen))
        .route(
            "/api/screens/{id}",
            delete(remove_screen).patch(rename_screen),
        )
        .route("/api/screens/move", post(move_pane))
        .route("/api/screens/reorder", post(reorder_screens))
        .route("/api/accounts", get(accounts))
        .route("/api/accounts/sign-in", post(account_sign_in))
        .route("/api/accounts/select", post(account_select))
        .route("/api/accounts/api-key", post(account_api_key))
        .route("/api/accounts/{id}/models", get(account_models))
        .route("/api/accounts/{id}/logout", post(account_logout))
        .route("/api/accounts/{id}/resume", post(account_resume))
        .route("/api/diagnostics", get(diagnostics))
        .route("/api/sessions", get(sessions).post(create))
        .route("/api/sessions/archived", get(archived_sessions))
        .route("/api/sessions/{id}/reopen", post(reopen_session))
        .route(
            "/api/sessions/{id}",
            get(session).patch(rename_session).delete(close_session),
        )
        .route("/api/sessions/{id}/messages", post(message))
        .route(
            "/api/sessions/{id}/questions/{question}/answer",
            post(answer_question),
        )
        .route("/api/sessions/{id}/history", get(history))
        .route("/api/sessions/{id}/skills", get(skill_catalog))
        .route("/api/sessions/{id}/context-peers", get(context_peers))
        .route("/api/sessions/{id}/models", get(session_models))
        .route("/api/sessions/{id}/model", post(session_model))
        .route("/api/sessions/{id}/fast", post(session_fast))
        .route(
            "/api/sessions/{id}/role-context",
            get(role_context).patch(patch_role_context),
        )
        .route("/api/sessions/{id}/stop", post(stop))
        .route("/api/sessions/{id}/interrupt", post(interrupt))
        .route("/api/events", get(events))
        .with_state(app.clone())
        .merge(terminals.router())
        .layer(DefaultBodyLimit::max(1024 * 1024))
        .layer(middleware::from_fn_with_state(app.clone(), authorize));
    let oauth = Router::new()
        .route("/auth/start", get(auth_start))
        .route("/auth/callback", get(auth_callback))
        .with_state(app);
    let router = Router::new()
        .route("/", get(index))
        .route("/{*path}", get(asset))
        .merge(protected)
        .merge(oauth)
        .merge(browser_auth.router())
        .layer(middleware::from_fn(headers));
    let display_address = if address.starts_with("0.0.0.0:") {
        address.replacen("0.0.0.0", "127.0.0.1", 1)
    } else {
        address.clone()
    };
    println!(
        "Boid server listening on {address}\nOpen http://{display_address}/#token={token}\nKeep this process running; closing the browser only disconnects its view."
    );
    let result = tokio::select! {
        // Terminal keystrokes and echoes are tiny frames; never hold them back for Nagle batching.
        result = axum::serve(
            axum::serve::ListenerExt::tap_io(listener, |tcp| {
                let _ = tcp.set_nodelay(true);
            }),
            router,
        ) => result,
        signal = tokio::signal::ctrl_c() => signal,
        _ = terminate() => Ok(()),
        _ = shutdown.notified() => Ok(()),
    };
    if let Some(builder) = &mut wiki_builder {
        builder.stop().await;
    }
    hub.shutdown().await;
    let terminal_result = terminals.shutdown().await;
    result?;
    terminal_result?;
    Ok(())
}
async fn wiki_index(State(app): State<App>) -> Response {
    match &app.wiki_root {
        Some(root) => crate::wiki::serve(root, "").await,
        None => StatusCode::NOT_FOUND.into_response(),
    }
}
async fn wiki_file(State(app): State<App>, Path(path): Path<String>) -> Response {
    match &app.wiki_root {
        Some(root) => crate::wiki::serve(root, &path).await,
        None => StatusCode::NOT_FOUND.into_response(),
    }
}
#[derive(Deserialize)]
struct WikiQuery {
    slug: String,
}
async fn wiki_document(State(app): State<App>, Query(query): Query<WikiQuery>) -> Response {
    match (&app.wiki_root, &app.wiki_source) {
        (Some(root), Some(source)) => {
            crate::wiki::document(root.clone(), source.clone(), query.slug, None).await
        }
        _ => StatusCode::NOT_FOUND.into_response(),
    }
}
async fn wiki_save_document(
    State(app): State<App>,
    Query(query): Query<WikiQuery>,
    Json(edit): Json<crate::wiki::Edit>,
) -> Response {
    match (&app.wiki_root, &app.wiki_source) {
        (Some(root), Some(source)) => {
            crate::wiki::document(root.clone(), source.clone(), query.slug, Some(edit)).await
        }
        _ => StatusCode::NOT_FOUND.into_response(),
    }
}
async fn server_info() -> Json<Value> {
    Json(json!({"application":"boid", "protocol":1,
        "version":env!("CARGO_PKG_VERSION"), "pid":std::process::id()}))
}
async fn shutdown_server(State(app): State<App>) -> impl IntoResponse {
    tokio::spawn(async move {
        // Allow the acknowledgement to leave before closing the HTTP listener.
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        app.shutdown.notify_one();
    });
    (StatusCode::ACCEPTED, Json(json!({"status":"stopping"})))
}
async fn terminate() {
    if let Ok(mut signal) =
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
    {
        signal.recv().await;
    } else {
        std::future::pending::<()>().await;
    }
}
async fn authorize(State(app): State<App>, mut request: Request, next: Next) -> Response {
    let headers = request.headers();
    if let Some(origin) = headers.get(header::ORIGIN).and_then(|h| h.to_str().ok()) {
        let host = headers
            .get(header::HOST)
            .and_then(|h| h.to_str().ok())
            .unwrap_or("");
        if origin != format!("http://{host}") && origin != format!("https://{host}") {
            return (
                StatusCode::FORBIDDEN,
                Json(json!({"error":"Cross-origin requests are not allowed."})),
            )
                .into_response();
        }
    }
    let bearer = headers
        .get(header::AUTHORIZATION)
        .and_then(|h| h.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "));
    let cookie = headers
        .get(header::COOKIE)
        .and_then(|h| h.to_str().ok())
        .and_then(|v| {
            v.split(';')
                .find_map(|part| part.trim().strip_prefix("boid_token="))
        });
    let token_authorized = [bearer, cookie]
        .into_iter()
        .flatten()
        .any(|value| value == app.token.as_str());
    if !token_authorized && !app.browser_auth.authorized(headers) {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({"error":"Sign in to Boid."})),
        )
            .into_response();
    }
    if !token_authorized {
        let lease = app.browser_auth.lease(headers);
        request.extensions_mut().insert(lease);
    }
    next.run(request).await
}
async fn headers(request: Request, next: Next) -> Response {
    let mut response = next.run(request).await;
    let headers = response.headers_mut();
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert("referrer-policy", HeaderValue::from_static("no-referrer"));
    headers.insert(
        "x-content-type-options",
        HeaderValue::from_static("nosniff"),
    );
    headers.insert("content-security-policy", HeaderValue::from_static("default-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline'; connect-src 'self'; img-src 'self' data: blob:; object-src 'none'; frame-ancestors 'none'; base-uri 'none'"));
    response
}
async fn login(State(app): State<App>, request_headers: HeaderMap) -> Response {
    // A passkey session cannot be upgraded into the unrevocable shared token.
    let bearer = request_headers
        .get(header::AUTHORIZATION)
        .and_then(|h| h.to_str().ok())
        .and_then(|h| h.strip_prefix("Bearer "));
    if bearer != Some(app.token.as_str())
        && crate::browser_auth::cookie(&request_headers, "boid_token") != Some(app.token.as_str())
    {
        return StatusCode::FORBIDDEN.into_response();
    }
    let mut headers = HeaderMap::new();
    headers.insert(
        header::SET_COOKIE,
        HeaderValue::from_str(&format!(
            "boid_token={}; HttpOnly; SameSite=Strict; Path=/",
            app.token
        ))
        .unwrap(),
    );
    (headers, Json(json!({"ok":true}))).into_response()
}
async fn diagnostics(State(app): State<App>) -> Json<Value> {
    Json(app.hub.diagnostics())
}
async fn screens(State(app): State<App>) -> Json<Value> {
    Json(app.hub.screens())
}
async fn add_screen(State(app): State<App>) -> ApiResult<Json<Value>> {
    tokio::task::spawn_blocking(move || app.hub.add_screen())
        .await
        .map_err(invalid)?
        .map(Json)
        .map_err(invalid)
}
async fn remove_screen(State(app): State<App>, Path(id): Path<u32>) -> ApiResult<Json<Value>> {
    tokio::task::spawn_blocking(move || app.hub.remove_empty_screen(id))
        .await
        .map_err(invalid)?
        .map(Json)
        .map_err(invalid)
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RenameScreen {
    name: String,
}
async fn rename_screen(
    State(app): State<App>,
    Path(id): Path<u32>,
    Json(input): Json<RenameScreen>,
) -> ApiResult<Json<Value>> {
    tokio::task::spawn_blocking(move || app.hub.rename_screen(id, &input.name))
        .await
        .map_err(invalid)?
        .map(Json)
        .map_err(invalid)
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MovePane {
    pane: String,
    screen: u32,
}
async fn move_pane(State(app): State<App>, Json(input): Json<MovePane>) -> ApiResult<Json<Value>> {
    tokio::task::spawn_blocking(move || app.hub.move_pane(&input.pane, input.screen))
        .await
        .map_err(invalid)?
        .map(Json)
        .map_err(invalid)
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReorderScreens {
    order: Vec<u32>,
    revision: u64,
}
async fn reorder_screens(
    State(app): State<App>,
    Json(input): Json<ReorderScreens>,
) -> ApiResult<Json<Value>> {
    tokio::task::spawn_blocking(move || app.hub.reorder_screens(input.order, input.revision))
        .await
        .map_err(invalid)?
        .map(Json)
        .map_err(|error| {
            if error.is::<crate::runtime::ScreenRevisionConflict>() {
                (
                    StatusCode::CONFLICT,
                    Json(json!({"error":error.to_string(),"code":"screens_changed"})),
                )
            } else {
                invalid(error)
            }
        })
}
async fn config(State(app): State<App>) -> Json<Value> {
    Json(app.hub.config())
}
async fn sessions(State(app): State<App>, Query(query): Query<EventsQuery>) -> Json<Value> {
    Json(if query.history.as_deref() == Some("recent") {
        json!(app.hub.history_list(false))
    } else {
        json!(app.hub.views())
    })
}
async fn context_peers(State(app): State<App>, Path(id): Path<String>) -> ApiResult<Json<Value>> {
    app.hub.context_peers(&id).map(Json).map_err(invalid)
}
async fn archived_sessions(
    State(app): State<App>,
    Query(query): Query<EventsQuery>,
) -> Json<Value> {
    Json(if query.history.as_deref() == Some("recent") {
        json!(app.hub.history_list(true))
    } else {
        json!(app.hub.archived_views())
    })
}
async fn reopen_session(
    State(app): State<App>,
    Path(id): Path<String>,
    Query(query): Query<EventsQuery>,
) -> ApiResult<Json<Value>> {
    app.hub
        .reopen(&id)
        .and_then(|view| {
            if query.history.as_deref() == Some("recent") {
                app.hub.history(&id, None, None, None)
            } else {
                Ok(json!(view))
            }
        })
        .map(Json)
        .map_err(invalid)
}
async fn session(State(app): State<App>, Path(id): Path<String>) -> ApiResult<Json<Value>> {
    app.hub
        .view(&id)
        .map(|view| Json(json!(view)))
        .ok_or_else(|| {
            (
                StatusCode::NOT_FOUND,
                Json(json!({"error":"Unknown session."})),
            )
        })
}
#[derive(Default, Deserialize)]
struct HistoryQuery {
    before: Option<usize>,
    after: Option<usize>,
    around: Option<String>,
    entry: Option<String>,
}
async fn history(
    State(app): State<App>,
    Path(id): Path<String>,
    Query(query): Query<HistoryQuery>,
) -> ApiResult<Json<Value>> {
    if let Some(entry) = query.entry {
        return app
            .hub
            .history_entry(&id, &entry)
            .map(Json)
            .map_err(invalid);
    }
    app.hub
        .history(&id, query.before, query.after, query.around.as_deref())
        .map(Json)
        .map_err(invalid)
}
#[derive(Default, Deserialize)]
struct EventsQuery {
    group_id: Option<String>,
    history: Option<String>,
    screen: Option<u32>,
}
async fn skill_catalog(State(app): State<App>, Path(id): Path<String>) -> ApiResult<Json<Value>> {
    tokio::task::spawn_blocking(move || app.hub.skill_catalog(&id))
        .await
        .map_err(invalid)?
        .map(Json)
        .map_err(invalid)
}
async fn create(
    State(app): State<App>,
    Query(query): Query<EventsQuery>,
    Json(input): Json<Create>,
) -> ApiResult<Json<Value>> {
    tokio::task::spawn_blocking(move || {
        app.hub
            .create_in_selected_group(input, query.screen, query.group_id.as_deref())
    })
    .await
    .map_err(invalid)?
    .map(|view| Json(json!(view)))
    .map_err(invalid)
}
async fn close_session(State(app): State<App>, Path(id): Path<String>) -> ApiResult<Json<Value>> {
    let persisted = app.hub.close(&id).await.map_err(invalid)?;
    Ok(Json(json!({"status":"closed", "persisted":persisted})))
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Rename {
    name: String,
}
async fn rename_session(
    State(app): State<App>,
    Path(id): Path<String>,
    Json(input): Json<Rename>,
) -> ApiResult<Json<Value>> {
    tokio::task::spawn_blocking(move || app.hub.rename(&id, input.name))
        .await
        .map_err(invalid)?
        .map(|view| Json(json!(view)))
        .map_err(invalid)
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    #[serde(default)]
    text: String,
    #[serde(default)]
    images: Vec<String>,
}
async fn message(
    State(app): State<App>,
    Path(id): Path<String>,
    Json(input): Json<Input>,
) -> Response {
    // Axum authentication/body extraction has already completed. This measures
    // handler entry to response construction, not socket flush or client receipt.
    let started = Instant::now();
    if input.images.is_empty() && input.text.trim() == "/eject-context" {
        return match tokio::task::spawn_blocking(move || app.hub.eject_context(&id)).await {
            Ok(Ok(exported)) => Json(exported).into_response(),
            Ok(Err(error)) => invalid(error).into_response(),
            Err(error) => invalid(error).into_response(),
        };
    }
    let (result, timings) = if input.images.is_empty() {
        app.hub.message_timed(&id, input.text)
    } else {
        match tokio::task::spawn_blocking(move || {
            app.hub.message_images_timed(&id, input.text, input.images)
        })
        .await
        {
            Ok(result) => result,
            Err(error) => return invalid(error).into_response(),
        }
    };
    message_response(result, timings, started)
}
fn message_response(result: Result<String>, timings: MessageTimings, started: Instant) -> Response {
    let mut response = match result {
        Ok(message_id) => (
            StatusCode::ACCEPTED,
            Json(json!({"message_id":message_id,"status":"queued"})),
        )
            .into_response(),
        Err(error) => invalid(error).into_response(),
    };
    let handler = started.elapsed();
    let mut metrics = format!(
        "boid_admit;dur={:.3}, boid_handler;dur={:.3}",
        timings.admission.as_secs_f64() * 1000.0,
        handler.as_secs_f64() * 1000.0,
    );
    if let Some(lock_wait) = timings.lock_wait {
        metrics.push_str(&format!(
            ", boid_lock;dur={:.3}",
            lock_wait.as_secs_f64() * 1000.0
        ));
    }
    if let Some(mutation) = timings.mutation {
        metrics.push_str(&format!(
            ", boid_mutate;dur={:.3}",
            mutation.as_secs_f64() * 1000.0
        ));
    }
    response.headers_mut().insert(
        "server-timing",
        HeaderValue::from_str(&metrics)
            .expect("numeric Server-Timing durations are valid header values"),
    );
    response
}
async fn stop(State(app): State<App>, Path(id): Path<String>) -> ApiResult<impl IntoResponse> {
    app.hub.stop(&id).map_err(invalid)?;
    Ok((
        StatusCode::ACCEPTED,
        Json(json!({"status":"stop_requested"})),
    ))
}
async fn answer_question(
    State(app): State<App>,
    Path((id, question)): Path<(String, String)>,
    Json(input): Json<Input>,
) -> ApiResult<impl IntoResponse> {
    let message_id = app
        .hub
        .answer_question(&id, &question, input.text)
        .map_err(invalid)?;
    Ok((
        StatusCode::ACCEPTED,
        Json(json!({"message_id":message_id,"status":"queued"})),
    ))
}
async fn interrupt(State(app): State<App>, Path(id): Path<String>) -> ApiResult<impl IntoResponse> {
    app.hub.interrupt(&id).map_err(invalid)?;
    Ok((
        StatusCode::ACCEPTED,
        Json(json!({"status":"interrupt_requested"})),
    ))
}
async fn events(
    State(app): State<App>,
    lease: Option<axum::Extension<crate::browser_auth::BrowserLease>>,
    Query(query): Query<EventsQuery>,
) -> Sse<impl futures_util::Stream<Item = std::result::Result<Event, Infallible>>> {
    let recent = query.history.as_deref() == Some("recent");
    let screen = query.screen;
    let (snapshot, receiver) = app.hub.subscribe_screen(recent, screen);
    let stream = stream::unfold(
        (Some(snapshot), receiver, app.hub, recent, screen),
        |(mut initial, mut receiver, hub, recent, screen)| async move {
            let value = loop {
                let value = match initial.take() {
                    Some(value) => value,
                    None => match receiver.recv().await {
                        Ok(value) => {
                            if recent {
                                Hub::recent_event(value)
                            } else {
                                value
                            }
                        }
                        Err(broadcast::error::RecvError::Lagged(_)) => {
                            let (snapshot, new_receiver) = hub.subscribe_screen(recent, screen);
                            receiver = new_receiver;
                            snapshot
                        }
                        Err(broadcast::error::RecvError::Closed) => return None,
                    },
                };
                if hub.screen_event(&value, screen) {
                    break value;
                }
            };
            let event = Event::default()
                .id(value["seq"].to_string())
                .data(value.to_string());
            Some((Ok(event), (None, receiver, hub, recent, screen)))
        },
    );
    Sse::new(stream.take_until(crate::browser_auth::revoked(lease)))
        .keep_alive(KeepAlive::default())
}
async fn index() -> Response {
    ui_asset(
        "index.html",
        "text/html; charset=utf-8",
        include_bytes!("web/index.html"),
    )
}
async fn asset(Path(path): Path<String>) -> Response {
    match path.as_str() {
        "app.js" => ui_asset(
            "app.js",
            "text/javascript; charset=utf-8",
            include_bytes!("web/app.js"),
        ),
        "style.css" => ui_asset(
            "style.css",
            "text/css; charset=utf-8",
            include_bytes!("web/style.css"),
        ),
        "vendor/xterm.js" => bytes("text/javascript", include_bytes!("web/vendor/xterm.js")),
        "vendor/xterm.css" => bytes("text/css", include_bytes!("web/vendor/xterm.css")),
        "vendor/addon-fit.js" => {
            bytes("text/javascript", include_bytes!("web/vendor/addon-fit.js"))
        }
        "vendor/addon-webgl.js" => {
            bytes("text/javascript", include_bytes!("web/vendor/addon-webgl.js"))
        }
        "vendor/markdown-it.min.js" => bytes(
            "text/javascript",
            include_bytes!("web/vendor/markdown-it.min.js"),
        ),
        _ => StatusCode::NOT_FOUND.into_response(),
    }
}
fn bytes(content_type: &'static str, content: &'static [u8]) -> Response {
    ([(header::CONTENT_TYPE, content_type)], Body::from(content)).into_response()
}

fn ui_asset(_name: &'static str, content_type: &'static str, _embedded: &'static [u8]) -> Response {
    #[cfg(debug_assertions)]
    {
        let path =
            std::path::Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/src/web")).join(_name);
        match std::fs::read(path) {
            Ok(content) => {
                ([(header::CONTENT_TYPE, content_type)], Body::from(content)).into_response()
            }
            Err(error) => (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Cannot read development UI asset {_name}: {error}"),
            )
                .into_response(),
        }
    }
    #[cfg(not(debug_assertions))]
    {
        bytes(content_type, _embedded)
    }
}

fn auth(app: &App) -> ApiResult<&Arc<crate::chatgpt::Auth>> {
    app.auth
        .as_ref()
        .ok_or_else(|| invalid("ChatGPT authentication is unavailable in this server."))
}
async fn accounts(State(app): State<App>) -> ApiResult<Json<Value>> {
    Ok(Json(
        auth(&app)?.status(app.api_key_available).map_err(invalid)?,
    ))
}
#[derive(Deserialize)]
struct SignIn {
    origin: String,
    account: Option<String>,
    #[serde(default)]
    consent: bool,
}
async fn account_sign_in(
    State(app): State<App>,
    Json(input): Json<SignIn>,
) -> ApiResult<Json<Value>> {
    Ok(Json(
        json!({"start_url":auth(&app)?.begin(&input.origin,input.account.as_deref(),input.consent).map_err(invalid)?}),
    ))
}
#[derive(Deserialize)]
struct AccountSelection {
    session_id: Option<String>,
    billing_route: String,
    account: Option<String>,
    credential_id: Option<String>,
    #[serde(default)]
    model: String,
}
async fn account_select(
    State(app): State<App>,
    Json(input): Json<AccountSelection>,
) -> ApiResult<Json<Value>> {
    let auth = auth(&app)?;
    let selected = auth.profile().map_err(invalid)?;
    let credential = input
        .credential_id
        .as_deref()
        .or(input.account.as_deref())
        .or_else(|| selected["credential_id"].as_str())
        .ok_or_else(|| invalid("Choose a saved credential in the lock view."))?;
    if auth.credential_type(credential).map_err(invalid)? != input.billing_route {
        return Err(invalid(
            "Choose a saved credential matching this billing route.",
        ));
    }
    let profile = if let Some(id) = &input.session_id {
        let current = app.hub.profile(id).map_err(invalid)?;
        if !input.model.is_empty() && current["model"] != input.model {
            return Err(invalid(
                "Choose the model separately; credential assignment preserves each agent's model.",
            ));
        }
        let group = current["pane_group_id"]
            .as_str()
            .ok_or_else(|| invalid("Agent has no pane group."))?;
        let revision = app.hub.pane_groups()["revision"].as_u64().unwrap();
        app.hub
            .assign_group_credential(group, Some(credential), revision)
            .map_err(invalid)?;
        app.hub.profile(id).map_err(invalid)?
    } else {
        auth.select_credential_default(credential)
            .await
            .map_err(invalid)?;
        app.hub.config()
    };
    app.hub
        .broadcast_credentials(auth.credentials().map_err(invalid)?);
    Ok(Json(
        json!({"session_id":input.session_id,"profile":profile,
        "context_window":crate::api::context_window(profile["model"].as_str().unwrap_or("")),"welcome":false}),
    ))
}

async fn available_models(app: &App, profile: &Value) -> anyhow::Result<Vec<Value>> {
    if profile["billing_route"] == "chatgpt" {
        let account = profile["chatgpt_account"]
            .as_str()
            .context("Use /login to connect a ChatGPT account.")?;
        app.auth
            .as_ref()
            .context("ChatGPT authentication is unavailable.")?
            .models(account)
            .await
    } else {
        let default = app.hub.api_profile();
        let mut models = vec![json!({"slug":default["model"],"display_name":default["model"]})];
        if profile["model"] != default["model"] {
            models.push(json!({"slug":profile["model"],"display_name":profile["model"]}));
        }
        Ok(models)
    }
}
async fn role_context(State(app): State<App>, Path(id): Path<String>) -> ApiResult<Json<Value>> {
    app.hub.role_context(&id).map(Json).map_err(invalid)
}
async fn patch_role_context(
    State(app): State<App>,
    Path(id): Path<String>,
    Json(edit): Json<crate::runtime::RoleContextPatch>,
) -> ApiResult<Json<Value>> {
    app.hub
        .patch_role_context(&id, edit)
        .map(Json)
        .map_err(invalid)
}
async fn session_models(State(app): State<App>, Path(id): Path<String>) -> ApiResult<Json<Value>> {
    let profile = app.hub.profile(&id).map_err(invalid)?;
    Ok(Json(
        json!({"models":available_models(&app, &profile).await.map_err(invalid)?}),
    ))
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FastSelection {
    enabled: bool,
}
async fn session_fast(
    State(app): State<App>,
    Path(id): Path<String>,
    Json(input): Json<FastSelection>,
) -> ApiResult<Json<Value>> {
    let current = app.hub.profile(&id).map_err(invalid)?;
    if input.enabled
        && current["billing_route"] == "chatgpt"
        && current["service_tier"] != "priority"
    {
        let account = current["chatgpt_account"]
            .as_str()
            .ok_or_else(|| invalid("Choose a ChatGPT account."))?;
        let model = current["model"]
            .as_str()
            .ok_or_else(|| invalid("Choose an agent model."))?;
        app.auth
            .as_ref()
            .ok_or_else(|| invalid("ChatGPT authentication is unavailable."))?
            .require_fast(account, model)
            .await
            .map_err(invalid)?;
    }
    let profile = app
        .hub
        .set_fast(&id, input.enabled, &current)
        .map_err(invalid)?;
    Ok(Json(json!({"profile":profile})))
}
#[derive(Deserialize)]
struct ModelSelection {
    model: String,
}
async fn session_model(
    State(app): State<App>,
    Path(id): Path<String>,
    Json(input): Json<ModelSelection>,
) -> ApiResult<Json<Value>> {
    let current = app.hub.profile(&id).map_err(invalid)?;
    let models = available_models(&app, &current).await.map_err(invalid)?;
    if !models.iter().any(|m| m["slug"] == input.model) {
        return Err(invalid("Choose an available model."));
    }
    let mut profile = current.clone();
    profile["model"] = json!(input.model);
    app.hub
        .select_profile(&id, &current, profile)
        .map_err(invalid)?;
    let profile = app.hub.profile(&id).map_err(invalid)?;
    Ok(Json(
        json!({"profile":profile,"context_window":crate::api::context_window(&input.model)}),
    ))
}
#[derive(Deserialize)]
struct ApiKeyLogin {
    key: String,
}
async fn account_api_key(
    State(app): State<App>,
    Json(input): Json<ApiKeyLogin>,
) -> ApiResult<Json<Value>> {
    auth(&app)?
        .save_api_key(&input.key)
        .await
        .map_err(invalid)?;
    app.hub
        .broadcast_credentials(auth(&app)?.credentials().map_err(invalid)?);
    Ok(Json(json!({"ok":true})))
}
async fn account_models(State(app): State<App>, Path(id): Path<String>) -> ApiResult<Json<Value>> {
    Ok(Json(
        json!({"models":auth(&app)?.models(&id).await.map_err(invalid)?}),
    ))
}
async fn account_resume(State(app): State<App>, Path(id): Path<String>) -> ApiResult<Json<Value>> {
    auth(&app)?.pause(&id, false).await.map_err(invalid)?;
    app.hub
        .broadcast_credentials(auth(&app)?.credentials().map_err(invalid)?);
    Ok(Json(json!({"ok":true})))
}
async fn account_logout(State(app): State<App>, Path(id): Path<String>) -> ApiResult<Json<Value>> {
    auth(&app)?.delete_credential(&id).await.map_err(invalid)?;
    app.hub.credential_deleted(&id).map_err(invalid)?;
    app.hub
        .broadcast_credentials(auth(&app)?.credentials().map_err(invalid)?);
    Ok(Json(
        json!({"revocation_confirmed":false,"message":"Credential removed locally. Current requests may finish; affected panes are unassigned."}),
    ))
}
async fn auth_start(
    State(app): State<App>,
    Query(query): Query<std::collections::BTreeMap<String, String>>,
) -> ApiResult<Redirect> {
    let url = auth(&app)?
        .authorization(query.get("ticket").map(String::as_str).unwrap_or(""))
        .map_err(invalid)?;
    Ok(Redirect::to(&url))
}
async fn auth_callback(
    State(app): State<App>,
    Query(query): Query<std::collections::BTreeMap<String, String>>,
) -> impl IntoResponse {
    let result = match auth(&app) {
        Ok(auth) => auth.complete(&query).await,
        Err(_) => Err(anyhow::anyhow!("Authentication unavailable.")),
    };
    if result.is_ok() {
        if let Ok(registry) = auth(&app).and_then(|auth| auth.credentials().map_err(invalid)) {
            app.hub.broadcast_credentials(registry);
        }
    }
    let (status, text) = match result {
        Ok(()) => (
            StatusCode::OK,
            "ChatGPT account connected. Close this tab and choose a model and billing route with /login in Boid.".to_owned(),
        ),
        Err(error) => (
            StatusCode::BAD_REQUEST,
            format!("ChatGPT sign-in did not complete: {error}. Close this tab and retry with /login in Boid."),
        ),
    };
    let text = text
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;");
    (
        status,
        Html(format!(
            "<!doctype html><meta charset=\"utf-8\"><title>Boid account</title><p>{text}</p>"
        )),
    )
}

#[cfg(test)]
mod message_timing_tests {
    use super::*;
    use std::time::Duration;

    // Synthetic values check the wire contract, not observed user latency.
    #[tokio::test]
    async fn timing_headers_preserve_success_and_error_response_bodies() {
        let response = message_response(
            Ok("measured-message".into()),
            MessageTimings {
                lock_wait: Some(Duration::from_micros(1250)),
                mutation: Some(Duration::from_micros(2500)),
                admission: Duration::from_micros(4000),
            },
            Instant::now(),
        );
        assert_eq!(response.status(), StatusCode::ACCEPTED);
        let timing = response.headers()["server-timing"].to_str().unwrap();
        for metric in [
            "boid_lock;dur=1.250",
            "boid_mutate;dur=2.500",
            "boid_admit;dur=4.000",
            "boid_handler;dur=",
        ] {
            assert!(timing.contains(metric));
        }
        assert!(!timing.contains("measured-message"));
        let body = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&body).unwrap(),
            json!({
                "message_id":"measured-message", "status":"queued"
            })
        );

        let response = message_response(
            Err(anyhow::anyhow!("Message must not be empty.")),
            MessageTimings::default(),
            Instant::now(),
        );
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let timing = response.headers()["server-timing"].to_str().unwrap();
        assert!(timing.contains("boid_admit;") && timing.contains("boid_handler;"));
        assert!(!timing.contains("boid_lock;") && !timing.contains("boid_mutate;"));
        let body = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&body).unwrap(),
            json!({"error":"Message must not be empty."})
        );
    }
}
