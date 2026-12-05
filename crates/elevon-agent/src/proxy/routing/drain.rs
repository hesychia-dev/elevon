use std::{sync::Arc, time::Duration};

use async_trait::async_trait;
use pingora::{server::ShutdownWatch, services::background::BackgroundService};

use crate::proxy::routing::ProxyRegistry;

pub struct DrainJanitorService(pub Arc<ProxyRegistry>);

#[async_trait]
impl BackgroundService for DrainJanitorService {
    async fn start(&self, mut shutdown: ShutdownWatch) {
        let mut tick = tokio::time::interval(Duration::from_secs(2));
        loop {
            tokio::select! {
                _ = shutdown.changed() => break,
                    _ = tick.tick() => {
                        let grace_period = Duration::from_secs(30);
                        for (deployment_id, runtime) in self.0.ready_to_terminate_apps(grace_period) {
                            // A scenario where this container is a worker, that is working on a task
                            // that takes 60s to finish, `stop_container` will forcefully kill the container,
                            // since Docker first sends SIGTERM, wait for ~10 seconds and then if the container,
                            // doesn't exit automatically Docker sends SIGKILL and forcefully kills the container.
                            // Meaning the worker might not have finished the task it was working on.
                            //
                            // A solution to this would be having a configurable timeout option in `apps.runtime` settings.

                            if let Err(err) = self.0.docker.stop_container(&runtime.container_id, None).await {
                                tracing::warn!(container_d = %runtime.container_id, %err, "failed to stop container");
                                // TODO: If it fails just delete from the db
                                continue;
                            }

                            if let Err(err) =  self.0.docker
                                .remove_container(&runtime.container_id, None)
                                .await {
                                    tracing::warn!(container_d = %runtime.container_id, %err, "failed to remove container");
                                    continue
                                }

                            // TODO: Send a request to api so a successful drain removes container_id from the deployment
                            self.0.remove_drained_app(&deployment_id);
                            tracing::info!(%deployment_id, "drained deployment terminated");
                        }
                    }
            }
        }
    }
}
