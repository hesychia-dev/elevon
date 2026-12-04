use std::str::FromStr;

use anyhow::Result;
use bollard::plugin::RestartPolicyNameEnum;
use elevon_contracts::deploy::{
    AppPayload, AppRoutingConfigPayload, AppRoutingConfigTrait, AppRoutingPayload,
    AppRuntimeOptions,
    config::{AppHealthCheckConfig, StaticRoutingConfig},
};
use serde::{Deserialize, Serialize};
use strum_macros::{Display, EnumString};
use tabled::Tabled;

use crate::api::db::models::{App, TabledView, app::AppRoleDb};

#[derive(Debug, toasty::Model)]
pub struct Deployment {
    #[key]
    #[auto]
    pub id: uuid::Uuid,

    #[index]
    pub app_id: uuid::Uuid,

    #[index]
    pub image_ref: String,

    #[index]
    pub container_id: Option<String>,

    pub routing: Option<DeploymentRouting>,

    #[default(DeploymentStatus::Pending)]
    pub status: DeploymentStatus,

    #[belongs_to(key = app_id, references = id)]
    pub app: toasty::Deferred<App>,

    #[has_one]
    pub options: toasty::Deferred<Option<DeploymentOption>>,

    #[auto]
    pub created_at: jiff::Timestamp,

    #[auto]
    pub updated_at: jiff::Timestamp,
}

impl Deployment {
    pub async fn create_deployment(
        db: &mut toasty::Transaction<'_>,
        app: &App,
        payload: &AppPayload,
    ) -> Result<Self> {
        let routing = payload.routing.as_ref().map(DeploymentRouting::from);

        let deployment = Deployment::create()
            .app_id(app.id)
            .image_ref(payload.image_ref.clone())
            .routing(routing)
            .exec(db)
            .await?;

        let runtime_options = DeploymentRuntimeOptions::from(&payload.runtime_options);

        DeploymentOption::create()
            .deployment_id(deployment.id)
            .runtime(runtime_options)
            .role(AppRoleDb::from(&payload.role))
            .healthcheck(DeploymentHealthCheck::from(&payload.healthcheck))
            .exec(db)
            .await?;

        Ok(deployment)
    }

    pub async fn get_latest_deployment(
        db: &mut toasty::Db,
        app_id: &uuid::Uuid,
    ) -> Result<Option<Deployment>> {
        let deployment = Deployment::_get_by_app_id(db, app_id, DeploymentStatus::Active).await?;
        Ok(deployment)
    }

    pub async fn get_previous_deployment(
        db: &mut toasty::Db,
        app_id: &uuid::Uuid,
    ) -> Result<Option<Deployment>> {
        let deployment = Deployment::_get_by_app_id(db, app_id, DeploymentStatus::Drained).await?;
        Ok(deployment)
    }

    pub async fn list_by_app_id(
        db: &mut toasty::Db,
        app_id: &uuid::Uuid,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<Self>> {
        Ok(Deployment::filter_by_app_id(app_id)
            .latest_by(Deployment::fields().updated_at())
            .limit(limit)
            .offset(offset)
            .exec(db)
            .await?)
    }

    // It would be better this to be also checking the containers status just to make sure its running or not
    async fn _get_by_app_id(
        db: &mut toasty::Db,
        app_id: &uuid::Uuid,
        status: DeploymentStatus,
    ) -> Result<Option<Self>> {
        let deployment = Deployment::filter(
            Deployment::fields()
                .app_id()
                .eq(app_id)
                .and(Deployment::fields().status().eq(status)),
        )
        .include(Deployment::fields().app())
        .include(Deployment::fields().options())
        .latest_by(Deployment::fields().updated_at())
        .first()
        .exec(db)
        .await?;

        Ok(deployment)
    }
}

#[derive(
    Debug, Clone, Default, Serialize, Deserialize, toasty::Embed, PartialEq, Eq, Display, EnumString,
)]
#[strum(serialize_all = "lowercase")]
pub enum DeploymentStatus {
    #[default]
    Pending,
    Active,
    Drained,
    Failed,
    Pruned,
}

#[derive(Debug, Clone, toasty::Embed)]
pub struct DeploymentRouting {
    pub domain: String,
    pub path_prefix: Option<String>,
    pub config: DeploymentRoutingConfig,
}

// TODO FIX: Some of DeploymentRouting froms are using internal ports
// instead of external and other way around

impl From<&AppRoutingPayload> for DeploymentRouting {
    fn from(value: &AppRoutingPayload) -> Self {
        Self {
            domain: value.domain.clone(),
            path_prefix: value.path_prefix.clone(),
            config: value.config.clone().into(),
        }
    }
}

impl From<&DeploymentRouting> for AppRoutingPayload {
    fn from(value: &DeploymentRouting) -> Self {
        Self {
            domain: value.domain.clone(),
            path_prefix: value.path_prefix.clone(),
            config: value.config.clone().for_proxy(),
            tls: None,
        }
    }
}

#[derive(Debug, Clone, toasty::Embed)]
pub struct DeploymentServerRouting {
    pub internal_port: u16,
    /// Having this optional is not ideal so 0 will be its default port
    /// before the contianer actually starts running.
    pub exposed_port: u16,
}

#[derive(Debug, Clone, toasty::Embed)]
pub struct DeploymentStaticRouting {
    pub directory: String,
    pub index: String,
}

impl From<StaticRoutingConfig> for DeploymentStaticRouting {
    fn from(value: StaticRoutingConfig) -> Self {
        Self {
            directory: value.directory.clone(),
            index: value.index,
        }
    }
}

impl From<&DeploymentStaticRouting> for StaticRoutingConfig {
    fn from(value: &DeploymentStaticRouting) -> Self {
        Self {
            directory: value.directory.clone(),
            index: value.index.clone(),
        }
    }
}

#[derive(Debug, Clone, toasty::Embed)]
pub enum DeploymentRoutingConfig {
    ServerRouting(DeploymentServerRouting),
    StaticRouting(DeploymentStaticRouting),
}

impl DeploymentRoutingConfig {
    fn for_proxy(&self) -> AppRoutingConfigPayload {
        match self {
            DeploymentRoutingConfig::ServerRouting(server_routing) => {
                AppRoutingConfigPayload::Server(server_routing.exposed_port)
            }
            DeploymentRoutingConfig::StaticRouting(static_config) => {
                AppRoutingConfigPayload::Static(static_config.into())
            }
        }
    }

    fn for_runtime(&self) -> AppRoutingConfigPayload {
        match self {
            DeploymentRoutingConfig::ServerRouting(server_routing) => {
                AppRoutingConfigPayload::Server(server_routing.internal_port)
            }
            DeploymentRoutingConfig::StaticRouting(static_config) => {
                AppRoutingConfigPayload::Static(static_config.into())
            }
        }
    }
}

impl AppRoutingConfigTrait for DeploymentRoutingConfig {
    type StaticConfig = DeploymentStaticRouting;

    fn port(&self) -> Option<u16> {
        match self {
            Self::ServerRouting(server_routing) => Some(server_routing.exposed_port.clone()),
            Self::StaticRouting(_) => None,
        }
    }

    fn static_config(&self) -> Option<Self::StaticConfig> {
        match self {
            Self::StaticRouting(static_config) => Some(static_config.clone()),
            Self::ServerRouting(_) => None,
        }
    }
}

impl From<AppRoutingConfigPayload> for DeploymentRoutingConfig {
    fn from(value: AppRoutingConfigPayload) -> Self {
        match value {
            AppRoutingConfigPayload::Server(port) => Self::ServerRouting(DeploymentServerRouting {
                internal_port: port,
                exposed_port: 0,
            }),
            AppRoutingConfigPayload::Static(static_config) => {
                Self::StaticRouting(static_config.into())
            }
        }
    }
}

#[derive(Clone, Tabled, Serialize, Deserialize)]
pub struct DeploymentTabled {
    pub id: String,
    pub app: String,
    pub container_id: String,
    pub domain: String,
    pub port: String,
    pub status: String,
    pub updated_at: String,
    pub created_at: String,
}

impl TabledView for Deployment {
    type TabledType = DeploymentTabled;

    fn to_tabled(&self) -> Self::TabledType {
        let app = self.app.get();
        let app_name = format!("{}:{}", app.project, app.name);

        Self::TabledType {
            id: self.id.to_string(),
            app: app_name,
            container_id: self
                .container_id
                .as_deref()
                .map(|s| s[..12.min(s.len())].to_string())
                .unwrap_or_else(Self::default_value),
            domain: self
                .routing
                .clone()
                .map(|r| r.domain)
                .unwrap_or_else(Self::default_value),
            port: self
                .routing
                .as_ref()
                .and_then(|r| r.config.port())
                .map(|p| p.to_string())
                .unwrap_or_else(Self::default_value),
            status: self.status.to_string(),
            updated_at: self.updated_at.to_string(),
            created_at: self.created_at.to_string(),
        }
    }
}

#[derive(Debug, toasty::Model)]
pub struct DeploymentOption {
    #[key]
    #[auto]
    pub id: uuid::Uuid,

    #[unique]
    pub deployment_id: uuid::Uuid,

    #[default(AppRoleDb::Web)]
    pub role: AppRoleDb,

    pub runtime: DeploymentRuntimeOptions,

    #[default(DeploymentHealthCheck::default())]
    pub healthcheck: DeploymentHealthCheck,

    #[belongs_to(key = deployment_id, references = id)]
    pub deployment: toasty::Deferred<Deployment>,
}

#[derive(Debug, Default, toasty::Embed)]
pub struct DeploymentRuntimeOptions {
    /// Comma separated string
    pub cmd: Option<String>,
    pub restart: Option<String>,
    pub memory_limit: Option<i64>,
    pub cpu_limit: Option<i64>,
    pub network: Option<String>,
}

impl From<&AppRuntimeOptions> for DeploymentRuntimeOptions {
    fn from(value: &AppRuntimeOptions) -> Self {
        Self {
            cmd: value.cmd.clone().map(|c| c.join(",")),
            restart: value.restart.as_ref().map(ToString::to_string),
            memory_limit: value.memory_limit,
            cpu_limit: value.cpu_limit,
            network: value.network.clone(),
        }
    }
}

impl From<&DeploymentRuntimeOptions> for AppRuntimeOptions {
    fn from(value: &DeploymentRuntimeOptions) -> Self {
        Self {
            cmd: value
                .cmd
                .clone()
                .map(|s| s.split(',').map(|item| item.trim().to_string()).collect()),
            restart: value
                .restart
                .clone()
                .map(|r| RestartPolicyNameEnum::from_str(&r).unwrap()),
            memory_limit: value.memory_limit,
            cpu_limit: value.cpu_limit,
            network: value.network.clone(),
        }
    }
}

#[derive(Debug, toasty::Embed)]
pub struct DeploymentHealthCheck {
    pub start_period: u64,
    pub interval: u64,
    pub timeout: u64,
    pub retries: u64,
    pub stabilization: u64,
    pub required_successes: u64,
    pub path: Option<String>,
}

impl Default for DeploymentHealthCheck {
    fn default() -> Self {
        let default_config = AppHealthCheckConfig::default();
        DeploymentHealthCheck::from(&default_config)
    }
}

impl From<&AppHealthCheckConfig> for DeploymentHealthCheck {
    fn from(value: &AppHealthCheckConfig) -> Self {
        Self {
            start_period: value.start_period,
            interval: value.interval,
            timeout: value.timeout,
            retries: value.retries,
            stabilization: value.stabilization,
            required_successes: value.required_successes,
            path: value.path.clone(),
        }
    }
}

impl From<&DeploymentHealthCheck> for AppHealthCheckConfig {
    fn from(value: &DeploymentHealthCheck) -> Self {
        Self {
            start_period: value.start_period,
            interval: value.interval,
            timeout: value.timeout,
            retries: value.retries,
            stabilization: value.stabilization,
            required_successes: value.required_successes,
            path: value.path.clone(),
        }
    }
}

// #[cfg(test)]
// mod tests {
//     use super::*;

// #[test]
// fn routing_keeps_container_and_host_ports_separate() {
//     let payload = AppRoutingPayload {
//         domain: "example.com".to_string(),
//         port: Some(3000),
//         ..Default::default()
//     };

//     let mut routing = DeploymentRouting::from(&payload);
//     assert_eq!(routing.container_port, Some(3000));
//     assert_eq!(routing.port, None);

//     routing.port = Some(3334);

//     assert_eq!(routing.container_payload().port, Some(3000));
//     assert_eq!(AppRoutingPayload::from(&routing).port, Some(3334));
// }

// #[test]
// fn routing_does_not_guess_a_missing_container_port() {
//     let routing = DeploymentRouting {
//         domain: "example.com".to_string(),
//         path_prefix: None,
//         port: Some(3334),
//         container_port: None,
//         static_files: None,
//     };

//     assert_eq!(routing.container_payload().port, None);
//     assert_eq!(AppRoutingPayload::from(&routing).port, Some(3334));
// }
// }
