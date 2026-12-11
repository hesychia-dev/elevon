use std::{sync::Arc, time::Duration};

use futures_util::{StreamExt, stream};
use pingora::{server::ShutdownWatch, services::background::BackgroundService};

use crate::proxy::routing::{ProxyRegistry, RouteTarget};

pub struct HealthCheck(pub Arc<ProxyRegistry>);

#[async_trait::async_trait]
impl BackgroundService for HealthCheck {
    async fn start(&self, mut shutdown: ShutdownWatch) {
        let mut tick = tokio::time::interval(Duration::from_secs(1));
        loop {
            tokio::select! {
                _ = shutdown.changed() => break,
                    _ = tick.tick() => {
                        let targets: Vec<_> = self.0.domain_registry.0.load_full()
                            .values()
                            .flat_map(|t| t.0.iter().map(|r| r.target.clone()))
                            .collect();

                        stream::iter(targets).for_each_concurrent(32, |target| async move {
                            if let RouteTarget::Server(server) = target.as_ref() {
                                server.0.backends().run_health_check(true).await;
                            }
                        }).await;
                    }
            }
        }
    }
}
