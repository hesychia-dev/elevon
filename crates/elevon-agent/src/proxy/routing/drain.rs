use std::{sync::Arc, time::Duration};

use anyhow::Result;
use async_trait::async_trait;
use pingora::{server::ShutdownWatch, services::background::BackgroundService};

use crate::{proxy::routing::ProxyRegistry, socket::UnixClient};

pub struct DrainJanitorService {
    proxy_registry: Arc<ProxyRegistry>,
    unix_client: UnixClient,
}

impl DrainJanitorService {
    pub fn new(proxy_registry: Arc<ProxyRegistry>) -> Result<Self> {
        let unix_client = UnixClient::new()?;
        Ok(Self {
            proxy_registry,
            unix_client,
        })
    }
}

#[async_trait]
impl BackgroundService for DrainJanitorService {
    async fn start(&self, mut shutdown: ShutdownWatch) {
        let mut tick = tokio::time::interval(Duration::from_secs(2));
        loop {
            tokio::select! {
                _ = shutdown.changed() => break,
                    _ = tick.tick() => {
                        let grace_period = Duration::from_secs(30);
                        // TODO: Figure out a way of draining static apps (removing from memory)
                        for deployment_id in self.proxy_registry.ready_to_terminate_apps(grace_period) {
                            // A scenario where this container is a worker, that is working on a task
                            // that takes 60s to finish, `stop_container` will forcefully kill the container,
                            // since Docker first sends SIGTERM, wait for ~10 seconds and then if the container,
                            // doesn't exit automatically Docker sends SIGKILL and forcefully kills the container.
                            // Meaning the worker might not have finished the task it was working on.
                            //
                            // A solution to this would be having a configurable timeout option in `apps.runtime` settings.

                            let response = self.unix_client
                                .client
                                .post(self.unix_client.resolve_url(&format!("/deploy/local/drain/{deployment_id}")))
                                .send()
                                .await;

                            let result = match response {
                                Ok(response) => response.error_for_status(),
                                Err(err) => Err(err),
                            };

                            match result {
                                Ok(_) => {
                                    self.proxy_registry.remove_drained_app(&deployment_id);
                                     tracing::info!(%deployment_id, "deployment was drained successfully!");
                                }
                                Err(err) => {
                                    tracing::error!(%deployment_id, %err, "drain failed; will retry")
                                }
                            }
                        }
                    }
            }
        }
    }
}
