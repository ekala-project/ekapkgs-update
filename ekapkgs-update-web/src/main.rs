//! Web dashboard for the ekapkgs-update SQLite database, with an optional
//! review portal (`/review`) for merging ekapkgs-update's PRs.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use clap::Parser;
use tower_http::cors::{Any, CorsLayer};
use tower_http::trace::TraceLayer;
use tracing::info;

mod assets;
mod error;
mod params;
mod queries;
mod review;
mod routes;
mod state;

use review::oauth::OAuthApp;
use review::{Portal, PortalConfig};
use state::AppState;

/// `--merge-method` values (GitHub's).
const MERGE_METHODS: [&str; 3] = ["merge", "squash", "rebase"];

#[derive(Parser, Debug)]
#[command(name = "ekapkgs-update-web")]
#[command(about = "Web portal for monitoring ekapkgs-update package updates", long_about = None)]
struct Args {
    /// Path to SQLite database (the same default as the `ekapkgs-update` CLI)
    #[arg(short, long, default_value = ekapkgs_update::paths::DEFAULT_DATABASE_PATH)]
    database: String,

    /// Port to listen on
    #[arg(short, long, default_value = "3000")]
    port: u16,

    /// Host to bind to
    #[arg(long, default_value = "127.0.0.1")]
    host: String,

    /// Enable CORS for public access
    #[arg(long)]
    cors: bool,

    /// Config file for `[github_app]` (default: `$EKAPKGS_CONFIG_FILE`, else
    /// `~/.config/ekapkgs-update/config.toml` when present). The
    /// `EKAPKGS_GITHUB_APP_*` variables override it.
    #[arg(long)]
    config_file: Option<String>,

    /// The site's public URL (`https://updates.example.org`; default:
    /// `$EKAPKGS_WEB_PUBLIC_URL`). Enables the review portal together with
    /// a GitHub App client ID, private key and client secret; the app's
    /// callback URL must be `<url>/auth/callback`.
    #[arg(long)]
    public_url: Option<String>,

    /// How the review portal's queue merges PRs: merge, squash or rebase.
    #[arg(long, default_value = "merge")]
    merge_method: String,

    /// Hours a queued PR may wait for its checks before it is failed and
    /// returned to the review list.
    #[arg(long, default_value_t = 12)]
    merge_wait_hours: u32,
}

/// The review portal's settings, when everything it needs is configured.
fn portal_config(args: &Args) -> Result<Option<PortalConfig>> {
    let config = ekapkgs_update::config::ConfigFile::load(args.config_file.as_deref())?;
    let app = &config.github_app;
    let client_id = ekapkgs_update::github::auth::client_id(app);
    let client_secret = ekapkgs_update::github::auth::client_secret(app)?;
    // Not clap's `env`: that feature, unified into the CLI crate, makes its
    // (much larger) command overflow debug test threads' stacks.
    let from_env = std::env::var("EKAPKGS_WEB_PUBLIC_URL")
        .ok()
        .filter(|v| !v.trim().is_empty());
    let Some(public_url) = args
        .public_url
        .as_deref()
        .or(from_env.as_deref())
        .map(str::trim)
    else {
        info!("Review portal disabled: no --public-url");
        return Ok(None);
    };
    let (Some(client_id), Some(client_secret)) = (client_id, client_secret) else {
        info!(
            "Review portal disabled: it needs the GitHub App's client ID and client secret \
             (github_app.client_id / client_secret_file)"
        );
        return Ok(None);
    };
    let url = reqwest::Url::parse(public_url)
        .with_context(|| format!("--public-url {public_url} is not a URL"))?;
    if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
        bail!("--public-url must be an http(s) URL, not {public_url}");
    }
    if !MERGE_METHODS.contains(&args.merge_method.as_str()) {
        bail!(
            "--merge-method must be one of {}, not {}",
            MERGE_METHODS.join(", "),
            args.merge_method
        );
    }
    // Installation tokens (merging, reading PRs) need the app's key.
    ekapkgs_update::github::auth::configure(app)?;
    if ekapkgs_update::github::auth::app().is_none() {
        info!("Review portal disabled: the GitHub App's private key is not configured");
        return Ok(None);
    }
    let public_url = public_url.trim_end_matches('/').to_owned();
    Ok(Some(PortalConfig {
        oauth: OAuthApp {
            client_id,
            client_secret,
            redirect_uri: format!("{public_url}/auth/callback"),
        },
        public_url,
        merge_method: args.merge_method.clone(),
        merge_wait: chrono::Duration::hours(i64::from(args.merge_wait_hours.max(1))),
    }))
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "ekapkgs_update_web=info,tower_http=info".into()),
        )
        .init();

    let args = Args::parse();

    let db_path = shellexpand::tilde(&args.database).to_string();
    if PathBuf::from(&db_path).exists() {
        info!("Using database at {db_path}");
    } else {
        info!("Database not found at {db_path}; creating an empty one");
    }

    // `Database::new` creates the file if needed and applies migrations, so
    // the dashboard can start before the CLI has ever run.
    let db = ekapkgs_update::database::Database::new(&db_path)
        .await
        .context("Failed to connect to database")?;

    let state = match portal_config(&args)? {
        Some(config) => {
            info!(
                "Review portal enabled at {}/review (merging with {})",
                config.public_url, config.merge_method
            );
            let portal = Arc::new(Portal::new(config));
            tokio::spawn(review::queue::run(portal.clone(), db.clone()));
            AppState::with_portal(db, portal)
        },
        None => AppState::new(db),
    };

    let mut app = routes::router(state).layer(TraceLayer::new_for_http());

    if args.cors {
        info!("CORS enabled for public access");
        app = app.layer(
            CorsLayer::new()
                .allow_origin(Any)
                .allow_methods(Any)
                .allow_headers(Any),
        );
    }

    let addr: SocketAddr = format!("{}:{}", args.host, args.port)
        .parse()
        .context("Invalid host or port")?;
    info!("Listening on http://{addr}");

    let listener = tokio::net::TcpListener::bind(&addr)
        .await
        .context("Failed to bind to address")?;
    axum::serve(listener, app).await.context("Server error")?;

    Ok(())
}
