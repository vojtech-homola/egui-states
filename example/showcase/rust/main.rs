/// Prints the server's diagnostics. An application would usually install a
/// logger crate such as `env_logger` instead.
struct PrintLogger;

impl log::Log for PrintLogger {
    fn enabled(&self, _metadata: &log::Metadata) -> bool {
        true
    }

    fn log(&self, record: &log::Record) {
        println!("{}: {}", record.level(), record.args());
    }

    fn flush(&self) {}
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    log::set_logger(&PrintLogger)?;
    log::set_max_level(log::LevelFilter::Debug);
    let mut args = std::env::args().skip(1);
    let mut port = 8091;
    let mut web = None;
    let mut docs = None;
    let mut tls = false;
    // Viewers watch the operator's session without changing anything.
    let mut max_passive = 4;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--port" => {
                port = args
                    .next()
                    .ok_or("--port requires a number")?
                    .parse::<u16>()?
            }
            "--web" => web = Some(args.next().ok_or("--web requires a directory")?),
            "--docs" => docs = Some(args.next().ok_or("--docs requires a directory")?),
            "--tls" => tls = true,
            "--max-passive" => {
                max_passive = args
                    .next()
                    .ok_or("--max-passive requires a number")?
                    .parse::<usize>()?
            }
            _ => {
                return Err(
                    "Usage: showcase-server [--port PORT] [--web DIR] [--docs DIR] [--tls] [--max-passive N]"
                        .into(),
                );
            }
        }
    }
    let mut options = egui_states::server::ServerOptions::new();
    options.web_path = web.map(std::path::PathBuf::from);
    // A certificate generated for this run; clients pin it by its fingerprint.
    options.tls = tls;
    options.max_passive_clients = max_passive;
    let demo = showcase_server::setup_server_with_options(options)?;
    if let Some(fingerprint) = demo.server.tls_fingerprint() {
        println!("TLS certificate fingerprint (SHA-256): {fingerprint}");
    }
    if demo.server.web_path().is_some() {
        demo.server.start_web()?;
    }
    if let Some(path) = docs {
        demo.server
            .start_web_at("/docs/", Some(std::path::Path::new(&path)))?;
    }
    demo.server
        .start(port, Some(std::net::Ipv4Addr::LOCALHOST), None)?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    runtime.block_on(async {
        // Register synchronously so Ctrl+C is handled as soon as readiness is printed.
        #[cfg(unix)]
        let mut interrupt =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())?;
        #[cfg(windows)]
        let mut interrupt = tokio::signal::windows::ctrl_c()?;

        println!("Showcase server listening on {port}");
        interrupt.recv().await;
        Ok::<_, std::io::Error>(())
    })?;
    demo.server.stop();
    Ok(())
}
