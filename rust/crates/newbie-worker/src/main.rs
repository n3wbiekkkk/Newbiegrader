use clap::Parser;
use newbie_db::{DatabaseClient, DatabaseRole, SupabaseClient};
use newbie_problems::{ProblemCatalog, ProblemStore};
use newbie_worker::{serve_workers, validate_runtime, WorkerConfig};
use std::sync::Arc;

#[derive(Parser)]
#[command(
    name = "newbie-worker",
    about = "Run dedicated database-backed judge workers without an HTTP listener"
)]
struct Cli {
    /// Validate isolation/database read-only, then exit without claiming jobs
    #[arg(long)]
    check: bool,
}

#[tokio::main]
async fn main() {
    let cli = Cli::parse();
    if std::env::var("GRADER_ROLE").unwrap_or_default().is_empty() {
        unsafe {
            std::env::set_var("GRADER_ROLE", "worker");
        }
    }
    let cfg = WorkerConfig::from_env();
    if cfg.role != "worker" {
        eprintln!("newbie-worker requires GRADER_ROLE=worker");
        std::process::exit(1);
    }

    let db: Option<Arc<dyn DatabaseClient>> = match SupabaseClient::from_env(DatabaseRole::Worker) {
        Ok(Some(c)) => Some(Arc::new(c)),
        Ok(None) => None,
        Err(e) => {
            eprintln!("database init failed: {}", e);
            std::process::exit(1);
        }
    };

    if cli.check {
        match validate_runtime(&cfg, db.as_deref()).await {
            Ok(()) => {
                println!("Worker preflight passed; no jobs claimed");
                return;
            }
            Err(e) => {
                eprintln!("Worker preflight failed: {}", e);
                std::process::exit(1);
            }
        }
    }

    let Some(db_client) = db else {
        eprintln!("SUPABASE_URL and SUPABASE_KEY are required for worker mode");
        std::process::exit(1);
    };
    let store = Arc::new(ProblemStore::new());
    let catalog = Arc::new(ProblemCatalog::new(store, Some(Arc::clone(&db_client))));
    catalog.preload().await;

    if let Err(e) = serve_workers(&cfg, db_client, catalog).await {
        eprintln!("Worker failed: {}", e);
        std::process::exit(1);
    }
}
