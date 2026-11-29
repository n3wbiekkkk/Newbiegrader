use clap::Parser;
use newbie_api::{build_router, spawn_local_worker, state::AppState};
use newbie_db::{DatabaseClient, DatabaseRole, SupabaseClient};
use newbie_problems::{ProblemCatalog, ProblemStore};
use newbie_worker::{validate_runtime, WorkerConfig};
use std::net::SocketAddr;
use std::sync::Arc;
use tokio::net::TcpListener;

#[derive(Parser)]
#[command(name = "newbie-api", about = "Newbiegrader Rust HTTP API server")]
struct Cli {
    #[arg(long, default_value = "127.0.0.1")]
    host: String,
    #[arg(long, default_value_t = 8000)]
    port: u16,
}

#[tokio::main]
async fn main() {
    let cli = Cli::parse();

    let db: Option<Arc<dyn DatabaseClient>> = match SupabaseClient::from_env(DatabaseRole::Api) {
        Ok(Some(c)) => Some(Arc::new(c)),
        Ok(None) => None,
        Err(e) => {
            eprintln!("[web] database init failed: {}", e);
            std::process::exit(1);
        }
    };

    let worker_cfg = WorkerConfig::from_env();
    if let Err(e) = validate_runtime(&worker_cfg, db.as_deref()).await {
        eprintln!("[web] runtime validation failed: {}", e);
        std::process::exit(1);
    }

    let store = Arc::new(ProblemStore::new());
    let catalog = Arc::new(ProblemCatalog::new(store, db.clone()));
    catalog.preload().await;

    let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    let state = match AppState::from_env(db, catalog, Some(tx)) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("[web] config error: {}", e);
            std::process::exit(1);
        }
    };

    if state.role != "api" && state.queue_mode == "local" {
        spawn_local_worker(state.clone(), rx);
    }

    let app = build_router(state);
    let addr: SocketAddr = format!("{}:{}", cli.host, cli.port)
        .parse()
        .expect("valid host:port");
    eprintln!("[web] newbie-api listening on {}", addr);
    let listener = TcpListener::bind(addr).await.expect("bind failed");
    axum::serve(listener, app).await.expect("serve failed");
}
