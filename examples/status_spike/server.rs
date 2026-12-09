//! The router `davy serve --unstable-status` builds, in this process, on
//! a port of its own: the store writer, the log writer, ingest, the web
//! UI and the status layer in front. The status cache's two connections
//! count every step SQLite runs on them, so a read on the request path
//! shows in the count.

use anyhow::Result;
use davy::{
    http::{
        App, Keys, Traces,
        body::{self, Budget},
        client::{self, TrustedProxies},
        router, status_layer,
    },
    logs::store::{LogWriter, no_overrides},
    status::cache::{self, StatusCache},
    store,
    traces::store::{TraceQueue, floor::Floor},
};
use rusqlite::Connection;
use std::{
    net::SocketAddr,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering::Relaxed},
    },
};
use tokio::task::JoinHandle;

/// `data`'s store, counting each SQLite VM step on it in `steps`.
pub fn counted(data: &Path, steps: &Arc<AtomicU64>) -> Result<Connection> {
    let mut c = store::open(data)?;
    let n = Arc::clone(steps);
    c.progress_handler(
        1,
        Some(move || {
            n.fetch_add(1, Relaxed);
            false
        }),
    )?;
    Ok(c)
}

pub struct Server {
    pub addr: SocketAddr,
    pub cache: Arc<StatusCache>,
    pub writer: store::Writer,
    /// SQLite steps on the cache's connections.
    pub steps: Arc<AtomicU64>,
    /// Kept so its queue stays open; the thread ends with the process.
    _logs: LogWriter,
    /// The cache's task: a fingerprint read each second, every view each
    /// minute.
    pub keep: JoinHandle<()>,
    serve: JoinHandle<std::io::Result<()>>,
}

/// Starts the server on `data` on a free loopback port, its pages
/// built before it answers.
pub async fn start(data: &Path) -> Result<Server> {
    let public = url::Url::parse(&format!("http://{}/", super::seed::MAIN))?;
    let writer = store::Writer::start(store::open(data)?, 1024);
    let logs = LogWriter::start(davy::logs::dir(data), 30, no_overrides())?;
    let steps = Arc::new(AtomicU64::new(0));
    let cache = StatusCache::new(
        counted(data, &steps)?,
        counted(data, &steps)?,
        public.clone(),
        Box::new(davy::time::now_ms),
    );
    cache.minute().await?;
    let budget = Budget::new(body::MEMORY);
    let ui = davy::ui::serve(
        data,
        writer.ui.clone(),
        budget.clone(),
        &public,
        davy::retention::Defaults::default(),
        davy::usage::Shared::default(),
        None,
        Some(Arc::clone(&cache)),
    )?;
    let app = App {
        keys: Arc::new(Keys::new(store::open(data)?)),
        sender: writer.sender.clone(),
        logs: logs.queue.clone(),
        sourcemaps: Arc::new(davy::sourcemaps::Store::open(data)),
        budget,
        usage: davy::usage::Counter::default(),
        traces: Traces::new(TraceQueue::bounded(1, 1 << 20, Floor::default()).0),
    };
    let routes = status_layer(router(app, ui), Some(Arc::clone(&cache)));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let service = client::service(routes, TrustedProxies::default());
    let serve = tokio::spawn(async move { axum::serve(listener, service).await });
    let keep = tokio::spawn(cache::run(Arc::clone(&cache)));
    Ok(Server {
        addr,
        cache,
        writer,
        steps,
        _logs: logs,
        keep,
        serve,
    })
}

impl Server {
    /// Stops serving and the cache's task.
    pub fn stop(&self) {
        self.serve.abort();
        self.keep.abort();
    }
}
