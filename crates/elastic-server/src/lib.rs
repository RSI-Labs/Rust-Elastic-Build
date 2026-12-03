pub mod api;
pub mod background;
pub mod config;
pub mod dashboard;
pub mod db;
pub mod error;
pub mod events;
pub mod gc;
pub mod metrics;
pub mod monitor;
pub mod service;
pub mod state;
pub mod store;
pub mod worker;

use std::net::SocketAddr;
use std::time::Duration;

pub use config::Config;
pub use error::{ApiError, ApiResult};
pub use state::AppState;

/// A running in-process server.  Dropping the handle stops every background
/// task, which makes it convenient to use from integration tests.
pub struct RunningServer {
    pub addr: SocketAddr,
    pub state: AppState,
    tasks: Vec<tokio::task::JoinHandle<()>>,
}

impl RunningServer {
    pub fn url(&self) -> String {
        format!("http://{}", self.addr)
    }

    pub async fn shutdown(mut self) {
        self.stop();
    }

    fn stop(&mut self) {
        for task in &self.tasks {
            task.abort();
        }
        self.tasks.clear();
    }
}

impl Drop for RunningServer {
    fn drop(&mut self) {
        self.stop();
    }
}

pub async fn start(config: Config) -> anyhow::Result<RunningServer> {
    let http = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()?;
    let state = AppState::initialize(config.clone(), http).await?;
    let listener = tokio::net::TcpListener::bind(config.listen_address()).await?;
    let addr = listener.local_addr()?;
    let app = api::router(state.clone());
    let mut tasks = Vec::new();
    tasks.push(tokio::spawn(async move {
        if let Err(err) = axum::serve(listener, app).await {
            tracing::error!("http server stopped: {err}");
        }
    }));
    if config.start_local_worker {
        tasks.push(worker::spawn_local_worker(
            state.clone(),
            config.worker_poll_ms,
        ));
    }
    tasks.push(worker::spawn_action_reaper(state.clone()));
    tasks.push(background::spawn_offline_monitor(state.clone()));
    tasks.push(background::spawn_gc_loop(state.clone()));
    tasks.push(background::spawn_monitor_loop(state.clone()));
    state.log(
        "server",
        format!("listening on {addr}"),
        serde_json::json!({
            "addr": addr.to_string(),
            "data_dir": config.data_dir,
            "settings": config.settings,
        }),
    );
    Ok(RunningServer { addr, state, tasks })
}
