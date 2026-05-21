mod scanner;

use axum::{
    extract::{Query, State},
    http::{header, StatusCode},
    response::{Html, IntoResponse, Response},
    routing::{get, post},
    Router,
};
use clap::Parser;
use scanner::ScanResult;
use serde::{Deserialize, Serialize};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;

#[derive(Parser, Debug)]
#[command(
    name = "foldalyze",
    version,
    about = "Fast folder visualizer — scans a directory and opens a treemap in your browser"
)]
struct Args {
    /// Path to scan (default: current directory)
    #[arg(default_value = ".")]
    path: PathBuf,

    /// Port for the local server
    #[arg(short, long, default_value_t = 3000)]
    port: u16,

    /// Don't open the browser automatically
    #[arg(long)]
    no_open: bool,
}

// Embed the frontend HTML into the binary so the tool is a single file.
const INDEX_HTML: &str = include_str!("index.html");

#[derive(Clone)]
struct AppState {
    scan: Arc<ScanResult>,
    // The scanned root, resolved to an absolute canonical path. Used to sandbox
    // the /api/open endpoint so we only ever open paths inside this tree.
    root: Arc<PathBuf>,
}

#[derive(Deserialize)]
struct OpenQuery {
    path: String,
    /// When true, reveal the parent folder in the file manager with this item selected
    /// instead of opening the path itself. Useful for files (which would otherwise launch
    /// whatever app is registered for that extension).
    #[serde(default)]
    reveal: bool,
}

#[derive(Deserialize)]
struct LevelQuery {
    path: String,
}

/// Initial payload: the root level (root node + its direct children) plus scan stats.
/// Deliberately *not* the whole tree — the UI drills in lazily via `/api/level`.
#[derive(Serialize)]
struct ScanResponse<'a> {
    root: scanner::ShallowNode<'a>,
    children: Vec<scanner::ShallowNode<'a>>,
    total_files: u64,
    total_dirs: u64,
    total_bytes: u64,
    scan_duration_ms: u128,
}

/// One directory's level: its own shallow node plus its direct children.
#[derive(Serialize)]
struct LevelResponse<'a> {
    node: scanner::ShallowNode<'a>,
    children: Vec<scanner::ShallowNode<'a>>,
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args = Args::parse();

    // Resolve to absolute path so the UI shows something meaningful.
    let root = std::fs::canonicalize(&args.path).map_err(|e| {
        format!(
            "Cannot access path '{}': {}",
            args.path.display(),
            e
        )
    })?;

    if !root.is_dir() {
        return Err(format!("'{}' is not a directory", root.display()).into());
    }

    println!("📂 Scanning {} …", root.display());
    let scan = scanner::scan(&root)?;
    println!(
        "✅ Scanned {} files / {} folders, {:.2} MB total, in {} ms",
        scan.total_files,
        scan.total_dirs,
        scan.total_bytes as f64 / 1_048_576.0,
        scan.scan_duration_ms
    );

    let state = AppState {
        scan: Arc::new(scan),
        root: Arc::new(root.clone()),
    };

    let app = Router::new()
        .route("/", get(serve_index))
        .route("/api/scan", get(serve_scan))
        .route("/api/level", get(serve_level))
        .route("/api/open", post(serve_open))
        .with_state(state);

    let addr = SocketAddr::from(([127, 0, 0, 1], args.port));
    let listener = tokio::net::TcpListener::bind(addr).await.map_err(|e| {
        format!("Could not bind to port {}: {}. Try --port with a different value.", args.port, e)
    })?;

    let url = format!("http://localhost:{}", args.port);
    println!("\n🌐 results ready to view at localhost:{}", args.port);
    println!("   (Ctrl+C to quit)\n");

    if !args.no_open {
        // Best-effort; we ignore errors (e.g., no display / headless env).
        let _ = webbrowser::open(&url);
    }

    axum::serve(listener, app).await?;
    Ok(())
}

async fn serve_index() -> Html<&'static str> {
    Html(INDEX_HTML)
}

async fn serve_open(
    State(state): State<AppState>,
    Query(q): Query<OpenQuery>,
) -> Response {
    let requested = PathBuf::from(&q.path);
    // Canonicalize so symlinks, "..", and relative forms are all resolved before we
    // compare against the scanned root. This is the sandbox check — we refuse to
    // open anything outside the tree the user originally scanned.
    let canonical = match std::fs::canonicalize(&requested) {
        Ok(p) => p,
        Err(e) => {
            return (
                StatusCode::BAD_REQUEST,
                format!("cannot resolve path: {e}"),
            )
                .into_response();
        }
    };
    if !canonical.starts_with(state.root.as_path()) {
        return (
            StatusCode::FORBIDDEN,
            "path is outside the scanned root",
        )
            .into_response();
    }

    let result = if q.reveal {
        reveal_in_file_manager(&canonical)
    } else {
        open_in_file_manager(&canonical)
    };

    match result {
        Ok(()) => (StatusCode::NO_CONTENT).into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("failed to open: {e}"),
        )
            .into_response(),
    }
}

#[cfg(target_os = "macos")]
fn open_in_file_manager(path: &Path) -> std::io::Result<()> {
    std::process::Command::new("open").arg(path).status().and_then(status_ok)
}

#[cfg(target_os = "macos")]
fn reveal_in_file_manager(path: &Path) -> std::io::Result<()> {
    // -R reveals the item in Finder (parent folder, item highlighted).
    std::process::Command::new("open").args(["-R"]).arg(path).status().and_then(status_ok)
}

#[cfg(target_os = "windows")]
fn open_in_file_manager(path: &Path) -> std::io::Result<()> {
    std::process::Command::new("explorer").arg(path).status().and_then(status_ok)
}

#[cfg(target_os = "windows")]
fn reveal_in_file_manager(path: &Path) -> std::io::Result<()> {
    // /select,<path> opens Explorer with the item highlighted.
    let arg = format!("/select,{}", path.display());
    std::process::Command::new("explorer").arg(arg).status().and_then(status_ok)
}

#[cfg(all(unix, not(target_os = "macos")))]
fn open_in_file_manager(path: &Path) -> std::io::Result<()> {
    std::process::Command::new("xdg-open").arg(path).status().and_then(status_ok)
}

#[cfg(all(unix, not(target_os = "macos")))]
fn reveal_in_file_manager(path: &Path) -> std::io::Result<()> {
    // xdg-open has no reveal mode; fall back to opening the parent directory.
    let parent = path.parent().unwrap_or(path);
    std::process::Command::new("xdg-open").arg(parent).status().and_then(status_ok)
}

fn status_ok(status: std::process::ExitStatus) -> std::io::Result<()> {
    if status.success() {
        Ok(())
    } else {
        Err(std::io::Error::new(
            std::io::ErrorKind::Other,
            format!("file manager exited with status {status}"),
        ))
    }
}

async fn serve_scan(State(state): State<AppState>) -> Response {
    // Only the root level — the UI draws one level at a time and fetches deeper levels
    // lazily, so there's no reason to ship (or make the browser parse) the whole tree.
    let scan = &*state.scan;
    let resp = ScanResponse {
        root: scan.root.shallow(),
        children: scan.root.children.iter().map(|c| c.shallow()).collect(),
        total_files: scan.total_files,
        total_dirs: scan.total_dirs,
        total_bytes: scan.total_bytes,
        scan_duration_ms: scan.scan_duration_ms,
    };
    json_response(&resp)
}

async fn serve_level(State(state): State<AppState>, Query(q): Query<LevelQuery>) -> Response {
    let target = PathBuf::from(&q.path);
    match scanner::find_node(&state.scan.root, &target) {
        Some(node) => {
            let resp = LevelResponse {
                node: node.shallow(),
                children: node.children.iter().map(|c| c.shallow()).collect(),
            };
            json_response(&resp)
        }
        None => (StatusCode::NOT_FOUND, "path not found in scan").into_response(),
    }
}

fn json_response<T: Serialize>(value: &T) -> Response {
    match serde_json::to_vec(value) {
        Ok(body) => ([(header::CONTENT_TYPE, "application/json")], body).into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("serialization error: {e}"),
        )
            .into_response(),
    }
}
