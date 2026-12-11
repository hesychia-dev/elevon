mod routing;
mod socket;
mod state;
mod tls;
pub mod types;

use elevon_http::{check_port, runtime::run_async};
use pingora::{
    listeners::tls::TlsSettings,
    proxy::http_proxy_service,
    server::{
        RunArgs, Server,
        configuration::{Opt, ServerConf},
    },
    services::background::background_service,
};

use crate::{
    env::ElevonEnv,
    proxy::{
        routing::{DrainJanitor, HealthCheck, ProxyService},
        socket::SocketService,
        state::ProxyState,
        tls::SharedTlsCert,
    },
};

pub fn run_proxy(env: &ElevonEnv, upgrade: bool) -> anyhow::Result<()> {
    // In development, run HTTP on port 6188.
    // If ports are defined in the config file, they are used.
    // Otherwise, runs HTTP on 80 and HTTPS on 443.
    let (http_port, https_port): (String, Option<String>) = if cfg!(debug_assertions) {
        ("6188".to_string(), None)
    } else {
        let (http_port, https_port) = (env.proxy_http_port, env.proxy_https_port);
        let checked_http = check_port(http_port);

        let Some(http_port) = checked_http else {
            tracing::error!("HTTP port is already taken: {}", http_port);
            std::process::exit(1);
        };

        if let Some(https) = https_port {
            let checked_https = check_port(https);
            if checked_https.is_none() {
                tracing::error!("HTTPS port is already taken: {}", http_port);
                std::process::exit(1);
            };
        }

        (http_port.to_string(), https_port.map(|p| p.to_string()))
    };

    let proxy_state = ProxyState::new(env);
    let drain_janitor = DrainJanitor::new(proxy_state.registry.clone())?;
    let health_check = HealthCheck(proxy_state.registry.clone());

    let config = ServerConf {
        grace_period_seconds: Some(30),
        graceful_shutdown_timeout_seconds: Some(5),
        upgrade_sock: "/tmp/elevon_agent_upgrade.sock".to_string(),
        ..Default::default()
    };

    let server_options = Some(Opt {
        upgrade,
        ..Default::default()
    });

    let mut server = Server::new_with_opt_and_conf(server_options, config);
    server.bootstrap();

    let mut lb = http_proxy_service(
        &server.configuration,
        ProxyService(proxy_state.registry.clone()),
    );

    lb.add_tcp(&format!("0.0.0.0:{}", http_port));
    if let Some(https_port) = &https_port {
        let tls_settings = TlsSettings::with_callbacks(Box::new(SharedTlsCert(
            proxy_state.registry.dynamic_cert.clone(),
        )))
        .expect("failed to initialize TLS settings");

        lb.add_tls_with_settings(&format!("0.0.0.0:{}", https_port), None, tls_settings);
    }

    let control = background_service("socket control", SocketService(proxy_state.clone()));
    let lb_health_check = background_service("lb health check", health_check);
    let drain_janitor = background_service("drain janitor", drain_janitor);

    let cloned_state = proxy_state.clone();
    std::thread::spawn(move || {
        run_async(async move {
            if let Err(err) = cloned_state.load_deployments().await {
                tracing::error!(%err, "initial deployments load failed");
                std::process::exit(1);
            }
        })
    });

    tracing::info!(port = %http_port, "HTTP proxy listening on");
    if let Some(https_port) = https_port {
        tracing::info!(port = %https_port, "HTTPS proxy listening on");
    } else {
        tracing::debug!("proxy is not being bound to HTTPS");
    }

    server.add_service(lb);
    server.add_service(control);
    server.add_service(lb_health_check);
    server.add_service(drain_janitor);
    server.run(RunArgs::default());

    Ok(())
}
