use clap::Parser;
use fliks_engine::gateway::{self, RouteTable, Upstream};
use std::net::SocketAddr;
use tracing_subscriber::{Layer, layer::SubscriberExt, util::SubscriberInitExt};

// glibc keeps the peaks of a many-threaded server resident; musl malloc is slow under contention.
#[cfg(target_os = "linux")]
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

#[derive(Parser)]
#[command(version)]
struct Cli {
    #[arg(long, default_value = "127.0.0.1:0")]
    listen: SocketAddr,
    /// Run the command after `--` as the host, restarting it when it exits.
    #[arg(long, requires = "cmd")]
    supervise: bool,
    /// Host to forward non-engine routes to (http://host[:port]); serves them on --public-listen.
    #[arg(long, value_parser = Upstream::parse)]
    upstream: Option<Upstream>,
    /// Remote engine for route-table engine rows (http://host[:port]); no local transcoding.
    #[arg(long, value_parser = Upstream::parse, requires = "upstream")]
    engine_upstream: Option<Upstream>,
    /// Public listener of the gateway (default 0.0.0.0:4848).
    #[arg(long, requires = "upstream")]
    public_listen: Option<SocketAddr>,
    /// JSON route table replacing the default (docs/spec/gateway.md).
    #[arg(long, requires = "upstream")]
    gateway_routes: Option<std::path::PathBuf>,
    /// Run as a remote worker of this host (http://host[:port]); FLIKS_WORKER_TOKEN holds its token.
    /// No library access: sources are read over HTTP and outputs uploaded.
    #[arg(long)]
    worker_url: Option<String>,
    /// Serve playback sessions for a front on this address (FLIKS_NODE_LISTEN); requires a worker
    /// URL, whose host hands out the token the front dials this node with.
    #[arg(long)]
    node_listen: Option<String>,
    #[arg(last = true)]
    cmd: Vec<String>,
}

fn load_table(cli: &Cli) -> RouteTable {
    match &cli.gateway_routes {
        Some(f) => std::fs::read_to_string(f)
            .map_err(|e| e.to_string())
            .and_then(|j| RouteTable::from_json(&j)),
        None => Ok(RouteTable::fliks()),
    }
    .unwrap_or_else(|e| panic!("gateway routes: {e}"))
}

#[tokio::main]
async fn main() -> std::process::ExitCode {
    let (tap, log_lines) = fliks_engine::logtap::channel();
    tracing_subscriber::registry()
        .with(
            tracing_subscriber::fmt::layer()
                .with_writer(std::io::stderr)
                .with_ansi(std::io::IsTerminal::is_terminal(&std::io::stderr()))
                .with_filter(
                    tracing_subscriber::EnvFilter::builder()
                        .with_default_directive(tracing::Level::INFO.into())
                        .from_env_lossy(),
                ),
        )
        .with(tap.with_filter(tracing_subscriber::filter::LevelFilter::WARN))
        .init();
    let cli = Cli::parse();
    if cli.engine_upstream.is_some() {
        return run_remote_gateway(cli).await;
    }
    let worker_url = cli
        .worker_url
        .clone()
        .or_else(|| std::env::var("FLIKS_WORKER_URL").ok())
        .filter(|u| !u.is_empty());
    let worker = match worker_url {
        Some(url) => {
            let token = std::env::var("FLIKS_WORKER_TOKEN").unwrap_or_default();
            if token.is_empty() {
                eprintln!("a remote worker requires FLIKS_WORKER_TOKEN");
                return std::process::ExitCode::FAILURE;
            }
            Some((url, token))
        }
        None => None,
    };
    let node_listen = cli
        .node_listen
        .clone()
        .or_else(|| std::env::var("FLIKS_NODE_LISTEN").ok())
        .filter(|a| !a.is_empty());
    let node_listen = match node_listen.map(|a| a.parse::<SocketAddr>().map_err(|e| (a, e))) {
        None => None,
        Some(Ok(_)) if worker.is_none() => {
            eprintln!("--node-listen requires FLIKS_WORKER_URL");
            return std::process::ExitCode::FAILURE;
        }
        Some(Ok(a)) => Some(a),
        Some(Err((a, e))) => {
            eprintln!("--node-listen {a}: {e}");
            return std::process::ExitCode::FAILURE;
        }
    };
    if node_listen.is_some() {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_millis() as i64);
        let env = fliks_engine::update::Env::from_process();
        if fliks_engine::update::first_step(&env, now) == fliks_engine::update::Step::Restart {
            return std::process::ExitCode::from(fliks_engine::update::EXIT_RESTART);
        }
    }
    let worker_remote = worker.is_some();
    let cache = fliks_engine::cache::Cache::from_env();
    let _cache_lock = match cache.lock_exclusive() {
        Ok(l) => l,
        Err(e) => {
            eprintln!("{e}");
            return std::process::ExitCode::FAILURE;
        }
    };
    cache.remove_optimize_samples();
    if worker_remote {
        cache.remove_remote_outputs();
    }
    let token = fliks_engine::token::resolve();
    let listener = tokio::net::TcpListener::bind(cli.listen)
        .await
        .expect("bind");
    let addr = listener.local_addr().unwrap();
    println!("FLIKS_ENGINE_LISTENING {addr}");
    let hw = fliks_engine::hw::Hw::new(fliks_engine::hw::ffmpeg_detector(
        fliks_engine::hw::ffmpeg_path(),
    ));
    hw.start();
    let rt = fliks_engine::runtime::Runtime::new(hw, cache, fliks_engine::hw::ffmpeg_path());
    if let Some((url, token)) = worker {
        rt.set_remote(url, token);
    }
    fliks_engine::logtap::forward(&rt, log_lines);
    if let Some(addr) = node_listen {
        match fliks_engine::node::listen(&rt, addr).await {
            Ok(bound) => println!("FLIKS_ENGINE_NODE_LISTENING {bound}"),
            Err(e) => {
                eprintln!("node listener {addr}: {e}");
                return std::process::ExitCode::FAILURE;
            }
        }
    }
    rt.start();
    let server = axum::serve(listener, fliks_engine::router(token.clone(), rt.clone()));
    let mut host_env = vec![];
    if let Some(up) = &cli.upstream {
        let table = load_table(&cli);
        let public = cli.public_listen.unwrap_or(([0, 0, 0, 0], 4848).into());
        let public = tokio::net::TcpListener::bind(public)
            .await
            .expect("bind public");
        let public_addr = public.local_addr().unwrap();
        println!("FLIKS_ENGINE_PUBLIC_LISTENING {public_addr}");
        host_env.push(("FLIKS_PUBLIC_PORT", public_addr.port().to_string()));
        let app = gateway::router(
            table,
            up.clone(),
            Some(fliks_engine::serve::router(rt.clone())),
        );
        tokio::spawn(async move {
            axum::serve(
                public,
                app.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
        });
        host_env.push(("PORT", up.port().to_string()));
    }
    if cli.supervise {
        tokio::spawn(async move { server.await });
        let code =
            fliks_engine::supervise::run(&cli.cmd, &format!("http://{addr}"), &token, &host_env)
                .await;
        rt.shutdown().await;
        return std::process::ExitCode::from(code);
    }
    tokio::select! {
        r = server.with_graceful_shutdown(fliks_engine::supervise::shutdown_signal()) => r.unwrap(),
        () = rt.update.restart_requested() => {}
    }
    rt.shutdown().await;
    if rt.update.restarting() {
        return std::process::ExitCode::from(fliks_engine::update::EXIT_RESTART);
    }
    std::process::ExitCode::SUCCESS
}

async fn run_remote_gateway(cli: Cli) -> std::process::ExitCode {
    let token = match std::env::var("FLIKS_ENGINE_TOKEN") {
        Ok(t) if !t.is_empty() => t,
        _ => {
            eprintln!("--engine-upstream requires FLIKS_ENGINE_TOKEN to be set in the environment");
            return std::process::ExitCode::FAILURE;
        }
    };
    let host = cli.upstream.as_ref().expect("clap requires upstream");
    let engine = cli.engine_upstream.as_ref().expect("checked above");
    let table = load_table(&cli);
    let public = cli.public_listen.unwrap_or(([0, 0, 0, 0], 4848).into());
    let public = tokio::net::TcpListener::bind(public)
        .await
        .expect("bind public");
    let public_addr = public.local_addr().unwrap();
    println!("FLIKS_ENGINE_PUBLIC_LISTENING {public_addr}");
    let app = gateway::router_remote(table, host.clone(), engine.clone());
    let gateway = axum::serve(
        public,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    );
    let host_env = [
        ("PORT", host.port().to_string()),
        ("FLIKS_PUBLIC_PORT", public_addr.port().to_string()),
    ];
    if cli.supervise {
        tokio::spawn(async move {
            gateway.await.ok();
        });
        let code = fliks_engine::supervise::run(&cli.cmd, engine.url(), &token, &host_env).await;
        return std::process::ExitCode::from(code);
    }
    gateway
        .with_graceful_shutdown(fliks_engine::supervise::shutdown_signal())
        .await
        .expect("gateway");
    std::process::ExitCode::SUCCESS
}
