//! OpenProject RS Server
//!
//! Production-ready HTTP server for OpenProject Rust implementation.
//!
//! ## Sign-in (optional)
//!
//! With `OP_SIGNIN_OIDC_ISSUER` unset the server serves exactly as before. With it set,
//! people sign in at Zitadel (`/auth/login`, `/auth/callback`, `/auth/logout`) and the
//! rendered pages (board, work packages, projects) require a session; `/health*`,
//! `/metrics*` and the `/api/v3` JSON API are not covered by the page sign-in. The
//! variables, and the sign-in map that turns provider role keys into an OpenProject role,
//! are documented in [`signin_config`] and [`signin_map`].

use std::net::SocketAddr;
use std::sync::Arc;

use axum::{
    middleware,
    routing::{get, post},
    Router,
};
use tower::ServiceBuilder;
use tower_http::{
    compression::CompressionLayer,
    cors::{Any, CorsLayer},
    trace::TraceLayer,
};
use tracing::info;
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt};

use op_core::config::AppConfig;
use op_db::{Database, DatabaseConfig};

mod api_token;
mod board;
mod brand;
mod desk_pages;
mod health;
mod i18n;
mod layout;
mod metrics;
mod nav;
mod provision;
mod signin;
mod signin_config;
mod signin_gate;
mod signin_map;
#[cfg(test)]
mod signin_tests;
mod viewfilter;
#[cfg(test)]
mod work_items_tests;
mod write_guard;

use health::{AppState, HealthChecker, HealthConfig};
use metrics::Metrics;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // Initialize structured logging
    init_tracing();

    // Load configuration
    dotenvy::dotenv().ok();
    let config = AppConfig::from_env().unwrap_or_else(|e| {
        tracing::warn!("Failed to load config from env: {}, using defaults", e);
        AppConfig::default()
    });

    info!(
        version = env!("CARGO_PKG_VERSION"),
        host = %config.server.host,
        port = config.server.port,
        "Starting OpenProject RS"
    );

    // Company identity: a [brand] TOML table from OP_BRAND_FILE or OP_BRAND_TOML;
    // neither keeps the default identity. A brand that cannot be used stops the start.
    let brand =
        brand::Brand::from_env(|k| std::env::var(k).ok()).map_err(|e| anyhow::anyhow!("{e}"))?;
    info!(brand = %brand.name, custom = brand != brand::Brand::default(), "Brand");
    brand::install(brand);

    // The desk the read-only pages read: OP_DESK_SEED names a seed file, else
    // the demo seed. A seed that cannot be loaded stops the start.
    let desk = desk_pages::load_desk(|k| std::env::var(k).ok()).map_err(|e| anyhow::anyhow!(e))?;
    info!(
        seed = std::env::var(desk_pages::SEED_VAR)
            .as_deref()
            .unwrap_or("demo"),
        "Desk"
    );
    let desk = desk_pages::shared(desk);

    // Klickweg connectivity affirmation — the runtime counterpart to the
    // `scripts/nav-crawl.sh` BFS, proven at boot via the sanctioned Core brick
    // `nav_is_fully_connected` (lance-graph #670/#673), in TWO layers: the
    // screen↔screen graph, and the stronger MENU-rooted reachability — every
    // screen must be reachable by clicking from the top nav (the render-side
    // twin of Odoo's menuitem roots, ruff #66). A menu-orphan screen fails the
    // second even if it passes the first. A disconnected graph is a
    // level-editor bug, not a fatal one — the board still serves, so we WARN
    // rather than abort, but it is never silent.
    let nav_connected = nav::klickweg_is_connected();
    let menu_connected = nav::menu_klickweg_is_connected();
    if nav_connected && menu_connected {
        let root_screen = nav::SCREEN_UNIVERSE
            .get(nav::NAV_ROOT as usize)
            .copied()
            .unwrap_or("?");
        debug_assert_eq!(nav::screen_id(root_screen), Some(nav::NAV_ROOT));
        // Every top-nav tab must resolve to a served screen — the menu-root
        // entry-point wiring (each tab is a `Menu → screen` edge).
        let menu_tabs = nav::menu()
            .iter()
            .filter(|(_, href)| nav::menu_target_concept(href).is_some())
            .count();
        debug_assert_eq!(
            menu_tabs,
            nav::menu().len(),
            "a menu tab resolves to no served screen"
        );
        info!(
            screens = nav::SCREEN_UNIVERSE.len(),
            root = root_screen,
            menu_tabs,
            menu_reachable = true,
            "Klickweg fully connected (screen graph + menu-rooted reachability, Core brick)"
        );
    } else {
        tracing::warn!(
            screens = nav::SCREEN_UNIVERSE.len(),
            nav_connected,
            menu_connected,
            "Klickweg NOT fully connected — an orphan screen (menu-unreachable), \
             dangling click, or unserved root exists in the nav graph"
        );
    }

    // View-stack self-check — the *stack* half of the topology kit (the
    // klickweg above is the *jump* half). Interns every route arm's real
    // skin into the ViewRegistry (dedup + constructor amortization), then
    // runs the once-pass nesting construction-order check and the
    // forward/backward bijective round trip. Also proves the rolling-
    // bucket God-object overflow path equivalent to the direct mint on
    // today's bases, so the >256-field path is verified before it is
    // ever needed.
    // Layout regions (Layer 0 of the UI-as-ClassView model): the page's
    // region set (header / left-menu / content / footer …) is a masked
    // ClassView whose regions intern under a page node — the same stack the
    // route skins use. Affirmed here so a mis-composed page chrome is loud.
    let mut regions = layout::region_registry(&layout::default_region_mask());
    let regions_ok = regions.verify_stack_order() && regions.verify_bijective();
    if regions_ok {
        info!(
            region_nodes = regions.len(),
            "Layout regions interned (page = masked ClassView of regions, stack + bijection hold)"
        );
    } else {
        tracing::warn!("Layout region tree self-check FAILED");
    }

    let mut views = board::view_registry();
    let stack_ordered = views.verify_stack_order();
    let stack_bijective = views.verify_bijective();
    let buckets_ok = board::bases_bucket_roundtrip();
    if stack_ordered && stack_bijective && buckets_ok {
        info!(
            view_nodes = views.len(),
            "View stack interned: construction order + bijective round trip + bucket/direct equivalence hold"
        );
    } else {
        tracing::warn!(
            view_nodes = views.len(),
            stack_ordered,
            stack_bijective,
            buckets_ok,
            "View-stack self-check FAILED — nesting order, bijection, or bucket equivalence violated"
        );
    }

    // Connect to database
    let db_config = DatabaseConfig::with_url(&config.database.url);
    let db = match Database::connect(&db_config).await {
        Ok(db) => {
            info!("Connected to database");

            // Apply schema migrations on boot. A fresh PaaS Postgres (Railway
            // etc.) starts empty, and every op-db query targets tables that
            // must already exist — so migrate-on-boot is what makes the
            // deploy self-hydrating. A migration failure is fatal: serving
            // against a half-migrated schema is worse than refusing to start.
            match db.run_migrations().await {
                Ok(()) => info!("Schema migrations applied"),
                Err(e) => {
                    tracing::error!("Migration failed: {e}");
                    return Err(e.into());
                }
            }

            // Reality-check seed: load the mock kanban board only when asked
            // (`HYDRATE=1`). Never seeds a real DB by default.
            if env_flag("HYDRATE") {
                match db.seed_kanban().await {
                    Ok(()) => info!("Kanban reality-check seed loaded (HYDRATE=1)"),
                    Err(e) => tracing::error!("Seed failed (continuing unseeded): {e}"),
                }
            }

            Some(db)
        }
        Err(e) => {
            tracing::warn!(
                "Failed to connect to database: {}. Running without database.",
                e
            );
            None
        }
    };

    // Initialize components
    let metrics = Arc::new(Metrics::new());
    let mut health_checker = HealthChecker::new(HealthConfig::default());
    if let Some(ref db) = db {
        health_checker = health_checker.with_pool(db.pool().clone());
    }

    let app_state = Arc::new(AppState {
        health: Arc::new(health_checker),
        config: config.clone(),
        db: db.map(|d| d.pool().clone()),
        desk,
    });

    // Sign-in is on only when OP_SIGNIN_OIDC_ISSUER is set; a half-configured sign-in
    // stops the start instead of serving open pages.
    let signin = signin_config::Settings::from_env(|k| std::env::var(k).ok())
        .map_err(|e| anyhow::anyhow!("{e}"))?
        .map(|s| s.into_gate(Box::new(web_login::ReqwestHttp::new())))
        .transpose()
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    info!(signin = signin.is_some(), "Sign-in");

    // Build router
    let app = build_router_with(app_state.clone(), metrics.clone(), signin);

    // Start server — honor $PORT for PaaS deploys (Railway / Heroku / Cloud Run /
    // Fly route their public edge to $PORT; the app must bind 0.0.0.0:$PORT or the
    // proxy can't reach it). Falls back to the configured host:port for local /
    // non-PaaS deploys. See lance-graph CONSUMER_SCAN_TODO §B1 (canonical pattern
    // landed in medcare-server first).
    let addr = resolve_bind_addr(std::env::var("PORT").ok(), config.server_addr())?;
    info!("Listening on {}", addr);

    let listener = tokio::net::TcpListener::bind(addr).await?;
    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await?;

    info!("Server shutdown complete");
    Ok(())
}

/// A boolean env var is "on" for `1` / `true` / `yes` (case-insensitive,
/// trimmed); anything else — including unset — is off. Used for the
/// `HYDRATE` reality-check seed gate.
fn env_flag(name: &str) -> bool {
    matches!(
        std::env::var(name)
            .ok()
            .as_deref()
            .map(str::trim)
            .map(str::to_ascii_lowercase)
            .as_deref(),
        Some("1" | "true" | "yes")
    )
}

/// Resolve the bind address from the `$PORT` env var (when set) or the
/// configured fallback. PaaS proxies (Railway / Heroku / Cloud Run / Fly) route
/// the public edge to `$PORT` and require `0.0.0.0` so the proxy can reach the
/// container; non-PaaS deploys keep the configured host:port. Whitespace-only
/// `$PORT` values are treated as unset.
///
/// Pure helper — extracted so the parse logic is testable without touching
/// process env (the crate forbids unsafe; `std::env::set_var` is unsafe in
/// recent Rust). Tests cover the four input shapes (set/empty/whitespace/
/// malformed) directly.
///
/// See lance-graph `CONSUMER_SCAN_TODO.md` §B1.
fn resolve_bind_addr(env_port: Option<String>, fallback: SocketAddr) -> anyhow::Result<SocketAddr> {
    match env_port.as_deref().map(str::trim) {
        Some(p) if !p.is_empty() => format!("0.0.0.0:{p}")
            .parse()
            .map_err(|e| anyhow::anyhow!("invalid PORT env var `{p}`: {e}")),
        _ => Ok(fallback),
    }
}

/// Initialize tracing/logging
/// The request span for `TraceLayer`, recording the path but never the query.
///
/// tower-http's default span records the full URI. With sign-in on, that puts
/// the OIDC `code` and `state` of every `/auth/callback?code=…&state=…` into
/// the logs (the default filter enables `tower_http=debug`). web-login
/// promises that codes never reach the logs, so the span must not either.
fn request_span<B>(req: &axum::http::Request<B>) -> tracing::Span {
    tracing::debug_span!(
        "request",
        method = %req.method(),
        path = %logged_path(req.uri()),
        version = ?req.version(),
    )
}

/// The part of a request URI that may be logged: the path, without the query.
fn logged_path(uri: &axum::http::Uri) -> &str {
    uri.path()
}

fn init_tracing() {
    tracing_subscriber::registry()
        .with(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "info,op_server=debug,op_api=debug,tower_http=debug".into()),
        )
        .with(
            tracing_subscriber::fmt::layer()
                .with_target(true)
                .with_thread_ids(true)
                .with_file(true)
                .with_line_number(true),
        )
        .init();
}

#[cfg(test)]
fn build_router(state: Arc<AppState>, metrics: Arc<Metrics>) -> Router {
    build_router_with(state, metrics, None)
}

/// Build the application router, with the optional page sign-in. `None`: the router is what
/// it was before the sign-in existed.
fn build_router_with(
    state: Arc<AppState>,
    metrics: Arc<Metrics>,
    signin: Option<signin_gate::Gate>,
) -> Router {
    let signin = match (signin, &state.db) {
        (Some(gate), Some(pool)) => Some(gate.with_provisioning(pool.clone())),
        (gate, _) => gate,
    };
    // The rendered pages — the only routes the page sign-in covers.
    let page_routes = Router::new()
        // The OGAR render-bake kanban board — a server-rendered HTML view
        // instead of a bare 404 / JSON landing page at the domain root.
        .route("/", get(board::board_page))
        // Rendered detail pages (render-bake `HtmlDetailView`) for the
        // board's own cards/links — distinct from the JSON `/api/v3/...`
        // surface owned by op-api below.
        .route("/work_packages/new", get(board::work_package_new_form))
        .route(
            "/work_packages",
            get(board::work_package_list).post(board::work_package_create),
        )
        .route("/work_packages/:id", get(board::work_package_detail))
        .route("/wp", get(board::wp_short_url_root))
        .route("/wp/", get(board::wp_short_url_root))
        .route("/wp/*rest", get(board::wp_short_url))
        .route(
            "/work_packages/:id/activity",
            get(board::wp_tabs::work_package_activity),
        )
        .route(
            "/work_packages/:id/relations",
            get(board::wp_tabs::work_package_relations),
        )
        .route(
            "/work_packages/:id/delete",
            get(board::work_package_delete_form).post(board::work_package_delete),
        )
        .route(
            "/work_packages/:id/copy",
            get(board::work_package_copy_form),
        )
        .route(
            "/work_packages/:id/edit",
            get(board::work_package_edit_form).post(board::work_package_update),
        )
        .route(
            "/work_packages/:id/time_entries/dialog",
            get(board::time_log::time_entry_form),
        )
        .route("/work_packages/:id/watch", post(board::work_package_watch))
        .route(
            "/work_packages/:id/unwatch",
            post(board::work_package_unwatch),
        )
        .route("/projects", get(board::project_index))
        .route("/projects/:id", get(board::project_detail))
        .route(
            "/projects/:id/work_packages",
            get(board::project_work_package_list),
        )
        .route("/statuses", get(board::desk_views::statuses_list))
        .route("/statuses/:id", get(board::desk_views::statuses_detail))
        .route("/types", get(board::desk_views::types_list))
        .route("/types/:id", get(board::desk_views::types_detail))
        .route("/priorities", get(board::desk_views::priorities_list))
        .route("/priorities/:id", get(board::desk_views::priorities_detail))
        .route("/users", get(board::desk_views::users_list))
        .route("/users/:id", get(board::desk_views::users_detail))
        .route("/journals", get(board::desk_views::journals_list))
        .route("/journals/:id", get(board::desk_views::journals_detail))
        .route("/relations", get(board::desk_views::relations_list))
        .route("/relations/:id", get(board::desk_views::relations_detail))
        .route(
            "/time_entries",
            get(board::desk_views::time_entries_list).post(board::time_log::time_entry_create),
        )
        .route(
            "/time_entries/:id",
            get(board::desk_views::time_entries_detail),
        )
        .route(
            "/projects/:id/edit",
            get(board::project_edit_form).post(board::project_update),
        )
        .with_state(state.clone());
    let page_routes = match &signin {
        Some(gate) => gate.protect(page_routes),
        None => page_routes,
    };

    // Health check routes (no auth required)
    let health_routes = Router::new()
        .route("/health", get(health::default_health_check))
        .route("/health_checks/default", get(health::default_health_check))
        .route("/health/live", get(health::liveness))
        .route("/health/ready", get(health::readiness))
        .route("/health/full", get(health::health))
        .with_state(state.clone());

    // Metrics routes
    let metrics_routes = Router::new()
        .route("/metrics", get(metrics::prometheus_metrics))
        .route("/metrics.json", get(metrics::json_metrics))
        .with_state(metrics.clone());

    // The full OpenProject `/api/v3` surface (op-api): work_packages, projects,
    // users, statuses, versions, configuration, … — real handlers that query
    // the DB pool via repositories. op-api is the SINGLE owner of the
    // `/api/v3` namespace (5+3 council, R2: a second router nesting the same
    // prefix panics at startup the day the route sets overlap). op-api
    // carries its own `AppState`, so bridge op-server's pool into it here.
    //
    // base_url: prefer the deploy's PUBLIC address (`PUBLIC_URL`, or Railway's
    // injected `RAILWAY_PUBLIC_DOMAIN`) — the bind host is `0.0.0.0` on PaaS
    // and must never leak into HAL links (council R1/R2).
    let base_url = std::env::var("PUBLIC_URL")
        .ok()
        .or_else(|| {
            std::env::var("RAILWAY_PUBLIC_DOMAIN")
                .ok()
                .map(|d| format!("https://{d}"))
        })
        .unwrap_or_else(|| {
            format!(
                "http://{}:{}",
                state.config.server.host, state.config.server.port
            )
        });
    let openproject_api = op_api::routes::router().with_state(op_api::extractors::AppState {
        config: Arc::new(op_api::extractors::AppConfig {
            api_version: "3".to_string(),
            base_url,
            // SECURE BY DEFAULT (5+3 council, S2-P0): authentication is
            // required unless the operator EXPLICITLY opens the instance with
            // `OP_ALLOW_ANONYMOUS=1` (the reality-check/demo posture: anonymous
            // READS through this API, and anonymous edits on the pages). The API
            // never accepts an anonymous MUTATION, whatever this flag says: every
            // work-package write goes through `op_services::work_packages::mutation`. The old hardcoded `false`
            // meant every deploy shipped an anonymous write surface and only a
            // code change + rebuild could close it. Future single source:
            // derive this from op-core's `AuthConfig` when real auth lands.
            require_authentication: !env_flag("OP_ALLOW_ANONYMOUS"),
        }),
        db: state.db.clone(),
        api_tokens: signin.as_ref().and_then(|gate| gate.api_tokens()),
    });

    // Main router
    let mut router = Router::new()
        .merge(page_routes)
        .merge(health_routes)
        .merge(metrics_routes)
        .merge(openproject_api);
    if let Some(gate) = &signin {
        router = router.merge(gate.routes());
    }
    router
        .layer(
            ServiceBuilder::new()
                .layer(TraceLayer::new_for_http().make_span_with(request_span))
                .layer(CompressionLayer::new())
                .layer(
                    CorsLayer::new()
                        .allow_origin(Any)
                        .allow_methods(Any)
                        .allow_headers(Any),
                ),
        )
        .layer(middleware::from_fn_with_state(
            metrics,
            metrics::metrics_middleware,
        ))
        // Outermost: every handler and the sign-in bar render in the request's locale
        // (`OP_LOCALE_ACCEPT_LANGUAGE=1`; otherwise the process locale, German by default).
        .layer(middleware::from_fn(i18n::locale_middleware))
}

/// Graceful shutdown signal handler
async fn shutdown_signal() {
    let ctrl_c = async {
        tokio::signal::ctrl_c()
            .await
            .expect("Failed to install Ctrl+C handler");
    };

    #[cfg(unix)]
    let terminate = async {
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("Failed to install signal handler")
            .recv()
            .await;
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {
            info!("Received Ctrl+C, initiating graceful shutdown");
        }
        _ = terminate => {
            info!("Received SIGTERM, initiating graceful shutdown");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use tower::ServiceExt;

    fn test_app() -> Router {
        let metrics = Arc::new(Metrics::new());
        let health_checker = Arc::new(HealthChecker::new(HealthConfig::default()));
        let config = AppConfig::default();

        let state = Arc::new(AppState {
            health: health_checker,
            config,
            db: None,
            desk: crate::desk_pages::shared(
                crate::desk_pages::load_desk(|_| None).expect("demo desk"),
            ),
        });

        build_router(state, metrics)
    }

    async fn get(uri: &str) -> (StatusCode, String) {
        let response = test_app()
            .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, String::from_utf8_lossy(&body).into_owned())
    }

    fn before(body: &str, a: &str, b: &str) -> bool {
        match (body.find(a), body.find(b)) {
            (Some(x), Some(y)) => x < y,
            _ => false,
        }
    }

    /// The desk-backed pages answer with no database (`db: None`): their rows
    /// come from the desk, in OpenProject's default-scope order (position,
    /// not id).
    #[tokio::test]
    async fn desk_pages_serve_from_the_desk_without_a_database() {
        let (status, body) = get("/statuses").await;
        assert_eq!(status, StatusCode::OK);
        // "On hold" (id 6, position 3) between "In progress" (2) and "Resolved" (4).
        assert!(before(&body, "In progress", "On hold"), "{body}");
        assert!(before(&body, "On hold", "Resolved"), "{body}");
        assert!(body.contains("href=\"/statuses/6\""), "{body}");

        let (status, body) = get("/types").await;
        assert_eq!(status, StatusCode::OK);
        // "Epic" (id 5) has position 1, so it comes before "Task" (id 1).
        assert!(before(&body, "Epic", "Task"), "{body}");

        let (status, body) = get("/statuses/6").await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains("On hold"), "{body}");
    }

    /// Every page marks its own side-menu entry, a detail page its list's.
    #[tokio::test]
    async fn desk_pages_mark_their_side_menu_entry() {
        let (status, body) = get("/statuses/6").await;
        assert_eq!(status, StatusCode::OK);
        assert!(
            body.contains("<a href=\"/statuses\" aria-current=\"page\">"),
            "{body}"
        );
        assert_eq!(body.matches("aria-current=\"page\">").count(), 1, "{body}");
        let (_, body) = get("/time_entries").await;
        assert!(
            body.contains("<a href=\"/time_entries\" aria-current=\"page\">"),
            "{body}"
        );
    }

    /// Users follow Principal's default scope: the deleted user (frank, id 7,
    /// status 5) is neither listed nor reachable, the locked one (erin) is.
    /// Status is shown by its label, not its integer.
    #[tokio::test]
    async fn users_follow_the_principal_default_scope() {
        let (status, body) = get("/users").await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains("href=\"/users/6\""), "erin is listed: {body}");
        assert!(
            !body.contains("href=\"/users/7\""),
            "frank is deleted: {body}"
        );
        assert_eq!(get("/users/7").await.0, StatusCode::NOT_FOUND);

        let (status, body) = get("/users/6").await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains("erin"), "{body}");
        assert!(body.contains("locked"), "status label: {body}");
    }

    /// Journals, relations and time entries link their foreign ids to the
    /// pages of the records they name.
    #[tokio::test]
    async fn association_pages_link_the_records_they_name() {
        let (status, body) = get("/relations/1").await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains("href=\"/work_packages/2\""), "from: {body}");
        assert!(body.contains("href=\"/work_packages/3\""), "to: {body}");
        assert!(body.contains("follows"), "{body}");

        let (status, body) = get("/time_entries/1").await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains("3.5"), "hours: {body}");
        assert!(body.contains("2026-07-01"), "spent_on: {body}");
        assert!(body.contains("href=\"/work_packages/2\""), "entity: {body}");
        assert!(body.contains("href=\"/projects/1\""), "project: {body}");
        assert!(body.contains("href=\"/users/4\""), "user: {body}");

        let (status, body) = get("/journals/2").await;
        assert_eq!(status, StatusCode::OK);
        assert!(
            body.contains("href=\"/work_packages/2\""),
            "journable: {body}"
        );
        assert!(body.contains("href=\"/users/3\""), "user: {body}");

        for uri in ["/journals", "/relations", "/time_entries"] {
            assert_eq!(get(uri).await.0, StatusCode::OK, "{uri}");
        }
    }

    /// Priorities are the `IssuePriority` rows of `enumerations`: an
    /// enumeration of another type is not a priority, list or detail.
    #[tokio::test]
    async fn priorities_are_the_issue_priority_subset() {
        let (status, body) = get("/priorities").await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains("href=\"/priorities/1\""), "{body}");
        assert!(
            !body.contains("href=\"/priorities/5\""),
            "a TimeEntryActivity row: {body}"
        );

        assert_eq!(get("/priorities/1").await.0, StatusCode::OK);
        // id 5 exists in enumerations, but as a TimeEntryActivity.
        assert_eq!(get("/priorities/5").await.0, StatusCode::NOT_FOUND);
        let (status, body) = get("/statuses/999").await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert!(body.contains("not found"), "a 404 page has a body: {body}");
        // An id the desk's integer lane cannot hold cannot name a row: 404, not 500.
        for uri in [
            "/statuses/-1",
            "/types/4294967296",
            "/priorities/9223372036854775807",
        ] {
            let (status, body) = get(uri).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{uri}");
            assert!(body.contains("not found"), "{uri}: {body}");
        }
    }

    /// OpenProject's short URL (`config/routes.rb:72-77`) is a 301 to the full path.
    #[tokio::test]
    async fn the_wp_short_url_redirects_permanently() {
        for (uri, to) in [
            ("/wp/12", "/work_packages/12"),
            ("/wp/12.json", "/work_packages/12.json"),
            ("/wp/12/activity", "/work_packages/12/activity"),
            ("/wp", "/work_packages"),
            ("/wp/", "/work_packages"),
        ] {
            let response = test_app()
                .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::MOVED_PERMANENTLY, "{uri}");
            assert_eq!(
                response
                    .headers()
                    .get("location")
                    .and_then(|v| v.to_str().ok()),
                Some(to),
                "{uri}"
            );
        }
    }

    /// Both routes of "Log time" are mounted: the form where OpenProject has its dialog
    /// (`modules/costs/config/routes.rb:70-73`) and the post at `/time_entries`
    /// (`:37`). With no database they answer the not-connected page, which a missing route
    /// (404 / 405) would not.
    #[tokio::test]
    async fn the_log_time_routes_are_mounted() {
        let (status, body) = get("/work_packages/101/time_entries/dialog").await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains("Database not connected"), "{body}");
        let response = test_app()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/time_entries")
                    .header("content-type", "application/x-www-form-urlencoded")
                    .body(Body::from("time_entry%5Bentity_id%5D=101"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        assert!(String::from_utf8_lossy(&body).contains("Database not connected"));
        // The list that shares the path still answers its GET.
        assert_eq!(get("/time_entries").await.0, StatusCode::OK);
    }

    #[tokio::test]
    async fn test_health_endpoint() {
        let app = test_app();

        let response = app
            .oneshot(
                Request::builder()
                    .uri("/health")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn readiness_fails_without_a_database_while_liveness_stays_up() {
        // Railway's healthcheckPath is /health/ready: a deploy whose DATABASE_URL is
        // missing or wrong must not go live, while /health (the container's liveness
        // probe) keeps answering.
        let ready = test_app()
            .oneshot(
                Request::builder()
                    .uri("/health/ready")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ready.status(), StatusCode::SERVICE_UNAVAILABLE);
        let live = test_app()
            .oneshot(
                Request::builder()
                    .uri("/health")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(live.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn test_api_root() {
        let app = test_app();

        let response = app
            .oneshot(
                Request::builder()
                    .uri("/api/v3")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn test_metrics_endpoint() {
        let app = test_app();

        let response = app
            .oneshot(
                Request::builder()
                    .uri("/metrics")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
    }

    // ── PaaS deploy: $PORT bind (CONSUMER_SCAN_TODO §B1) ────────────────

    fn fallback_addr() -> SocketAddr {
        // Stand-in for `config.server_addr()` in the no-env-override branch;
        // mirrors the default in `AppConfig::default()` (port 8080).
        "127.0.0.1:8080".parse().unwrap()
    }

    #[test]
    fn resolve_bind_addr_uses_port_env_when_set() {
        // The PaaS case: proxy routes to $PORT → bind 0.0.0.0:$PORT so it
        // can be reached. Host fixed to all-interfaces, port from the env.
        let addr = resolve_bind_addr(Some("3000".into()), fallback_addr()).unwrap();
        assert_eq!(addr, "0.0.0.0:3000".parse().unwrap());
    }

    #[test]
    fn resolve_bind_addr_falls_back_when_port_env_is_unset() {
        // Local / non-PaaS: $PORT unset, use the configured host:port.
        let addr = resolve_bind_addr(None, fallback_addr()).unwrap();
        assert_eq!(addr, fallback_addr());
    }

    #[test]
    fn resolve_bind_addr_treats_empty_or_whitespace_port_as_unset() {
        // Whitespace-only values (a common docker-compose / env-file
        // mistake) should not be parsed as a port; fall back instead of
        // failing the boot.
        for empty in ["", " ", "\t", " \n "] {
            let addr = resolve_bind_addr(Some(empty.into()), fallback_addr()).unwrap();
            assert_eq!(addr, fallback_addr(), "input {empty:?} should fall back");
        }
    }

    #[test]
    fn resolve_bind_addr_rejects_malformed_port_with_diagnostic() {
        // A misconfigured $PORT must surface as a boot error naming the bad
        // value, not silently fall back (which would hide the bug).
        for bad in ["abc", "70000", "-1", "8080:extra"] {
            let err = resolve_bind_addr(Some(bad.into()), fallback_addr()).unwrap_err();
            let msg = err.to_string();
            assert!(
                msg.contains("invalid PORT") && msg.contains(bad),
                "input {bad:?} should yield a diagnostic naming the value; got {msg}"
            );
        }
    }
}

#[cfg(test)]
mod request_span_tests {
    use super::logged_path;

    #[test]
    fn the_logged_path_drops_the_oidc_callback_query() {
        let uri: axum::http::Uri = "/auth/callback?code=SECRET-CODE&state=SECRET-STATE"
            .parse()
            .expect("valid uri");
        let logged = logged_path(&uri);
        assert_eq!(logged, "/auth/callback");
        assert!(!logged.contains("SECRET"), "{logged}");
    }
}
