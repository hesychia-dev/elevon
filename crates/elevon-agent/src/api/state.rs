use std::sync::Arc;

use anyhow::{Context, Result, bail};
use bollard::query_parameters::RemoveContainerOptions;
use elevon_fs::agent::{AgentPath, AppEnvOptions, remove_app_files};
use tokio::sync::RwLock;

use crate::api::db::AgentDb;
use crate::api::db::models::deployment::DeploymentRoutingConfig;
use crate::api::db::models::{Deployment, DeploymentStatus};
use crate::deployment::container::check_container_state;
use crate::env::ElevonEnv;
use crate::proxy::types::DeployAppData;
use crate::socket::{Socket, SocketType};

pub type SharedApiState = Arc<ApiState>;

pub struct ApiState {
    pub db: AgentDb,
    pub docker: bollard::Docker,
    pub env: RwLock<ElevonEnv>,
    pub proxy_socket: Socket,
}

impl ApiState {
    pub async fn new(env: &ElevonEnv) -> Result<Self> {
        let db = AgentDb::new(env.turso_remote_url.as_deref()).await?;
        let docker = bollard::Docker::connect_with_defaults()?;
        let env = RwLock::new(env.clone());

        let proxy_socket = Socket::new(SocketType::Proxy, false)?;

        let state = Self {
            db,
            docker,
            env,
            proxy_socket,
        };

        state.check_running_containers().await?;

        Ok(state)
    }

    async fn check_running_containers(&self) -> Result<()> {
        let mut db = self.db.get();
        let pending =
            Deployment::filter(Deployment::fields().status().eq(DeploymentStatus::Pending))
                .include(Deployment::fields().app())
                .exec(&mut db)
                .await?;

        for mut deployment in pending {
            let app_name = deployment.app.get().name.clone();
            let name = format!("{}-{}", app_name, deployment.id);
            let temporary_name = format!("{name}-tmp");

            for container in [name.as_str(), temporary_name.as_str()] {
                let options = RemoveContainerOptions {
                    force: true,
                    ..Default::default()
                };

                match self.docker.remove_container(container, Some(options)).await {
                    Ok(())
                    | Err(bollard::errors::Error::DockerResponseServerError {
                        status_code: 404,
                        ..
                    }) => {}
                    Err(err) => {
                        return Err(err)
                            .context("Failed to remove interrupted deployment container");
                    }
                }
            }

            let app_id = deployment.app_id.to_string();
            let deployment_id = deployment.id.to_string();
            let dir = AgentPath::AppDeploymentDir(app_id.clone(), deployment_id.clone()).resolve();
            if dir.exists() {
                remove_app_files(AppEnvOptions::app(app_id, deployment_id))
                    .context("Failed to remove interrupted deployment files")?;
            }

            deployment
                .update()
                .status(DeploymentStatus::Failed)
                .exec(&mut db)
                .await?;
        }

        self.get_running_deployments().await?;
        Ok(())
    }

    pub async fn get_running_deployments(&self) -> Result<Vec<DeployAppData>> {
        let mut db = self.db.get();

        let deployments = Deployment::filter(
            Deployment::fields()
                .status()
                .eq(DeploymentStatus::Active)
                // Include interrupted drains that may still need container cleanup
                .or(Deployment::fields()
                    .status()
                    .eq(DeploymentStatus::Drained)
                    .and(Deployment::fields().container_id().is_some()))
                .or(Deployment::fields().status().eq(DeploymentStatus::Draining)),
        )
        .include(Deployment::fields().app())
        .exec(&mut db)
        .await?;

        let mut routes: Vec<DeployAppData> = Vec::new();

        for mut deployment in deployments {
            let deployment_id = deployment.id.to_string();
            let container_id = deployment.container_id.as_ref();
            let is_static_deployment = deployment
                .routing
                .as_ref()
                .is_some_and(|r| matches!(r.config, DeploymentRoutingConfig::StaticRouting(_)));

            let container_status = match (container_id, is_static_deployment) {
                (Some(container_id), false) => {
                    check_container_state(&self.docker, container_id, false).await
                }
                (None, true) => deployment.status.clone(),
                _ => DeploymentStatus::Failed,
            };

            if deployment.status != DeploymentStatus::Active {
                self.drain_interrupted_drains(&mut deployment).await?;
                tracing::info!(%deployment_id, "Finished cleaning up an interrupted drain");
                continue;
            }

            if container_status != DeploymentStatus::Active {
                tracing::warn!(
                    %deployment_id,
                    %container_status,
                    "Found an active deployment with non-running container, skipping..."
                );

                deployment
                    .update()
                    .status(container_status)
                    .exec(&mut db)
                    .await?;

                continue;
            }

            let route_config = DeployAppData {
                app_id: deployment.app_id.to_string(),
                deployment_id: deployment_id,
                status: container_status,
                container_id: deployment.container_id.clone(),
                routing: deployment.routing.as_ref().map(|r| r.for_proxy()),
            };

            routes.push(route_config);
        }

        Ok(routes)
    }

    pub async fn drain_interrupted_drains(&self, deployment: &mut Deployment) -> Result<()> {
        // Successfully drained, return success
        if deployment.status == DeploymentStatus::Drained && deployment.container_id.is_none() {
            return Ok(());
        }

        if let Some(container_id) = deployment.container_id.as_deref() {
            let mut should_skip_removal = false;

            if let Err(err) = self.docker.stop_container(container_id, None).await {
                if !should_ignore_removal_failure(&err) {
                    tracing::warn!(%err, "Failed to drain a container");
                    bail!("Failed to stop the container");
                } else {
                    should_skip_removal = true;
                }
            }

            if !should_skip_removal {
                if let Err(err) = self.docker.remove_container(container_id, None).await {
                    if !should_ignore_removal_failure(&err) {
                        tracing::warn!(%err, "Failed to remove container");
                        bail!("Failed to remove the container");
                    }
                }
            }
        }

        // Currently we are only syncing the status, meaning
        // if it were meant to be pruned, it will be pruned in the next deployment cycle.
        deployment
            .update()
            .container_id(None)
            .status(DeploymentStatus::Drained)
            .exec(&mut self.db.get())
            .await?;

        Ok(())
    }
}

fn should_ignore_removal_failure(err: &bollard::errors::Error) -> bool {
    match err {
        bollard::errors::Error::DockerResponseServerError {
            status_code,
            message: _,
        } => status_code == &404,
        _ => false,
    }
}
