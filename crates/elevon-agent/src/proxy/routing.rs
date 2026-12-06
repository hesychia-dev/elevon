pub mod drain;
mod helpers;

use std::{collections::HashMap, net::SocketAddr, sync::Arc};

use anyhow::{Context, Result, bail};
use arc_swap::ArcSwap;
use async_trait::async_trait;
use elevon_contracts::deploy::{
    AppRoutingConfigPayload, AppRoutingPayload, config::StaticRoutingConfig,
};
use elevon_fs::agent::{AgentPath, get_static_app_file};
use pingora::{
    lb::{Backend, LoadBalancer, health_check::TcpHealthCheck, selection::RoundRobin},
    proxy::{ProxyHttp, Session},
    upstreams::peer::HttpPeer,
};

use crate::{
    api::db::models::DeploymentStatus,
    env::ElevonEnv,
    proxy::{
        routing::helpers::{error_response, extract_domain_and_path, file_response, uri_rewrite},
        tls::DynamicCert,
        types::{BackendRuntime, DeployAppData},
    },
};

pub struct AgentRouting {
    pub domain: String,
    pub port: u16,
}

#[derive(Debug, Clone)]
struct AppEntry {
    app_id: String,
    deployment_id: String,
    status: DeploymentStatus,
    routing: Option<AppRoutingPayload>,
}

impl From<&DeployAppData> for AppEntry {
    fn from(value: &DeployAppData) -> Self {
        Self {
            app_id: value.app_id.clone(),
            deployment_id: value.deployment_id.clone(),
            status: value.status.clone(),
            routing: value.routing.clone(),
        }
    }
}

pub struct ProxyRegistry {
    agent: AgentRouting,
    apps: ArcSwap<HashMap<String, Arc<AppEntry>>>,
    runtime: ArcSwap<HashMap<String, Arc<BackendRuntime>>>,
    domain_registry: DomainRegistry,
    pub dynamic_cert: Arc<DynamicCert>,
}

impl ProxyRegistry {
    pub fn new(env: &ElevonEnv) -> Self {
        let agent_routing = AgentRouting {
            domain: env.agent_domain.clone(),
            port: env.agent_port,
        };

        let dynamic_cert = DynamicCert::new();
        dynamic_cert.setup_agent_certs(&env.agent_domain).unwrap();

        Self {
            agent: agent_routing,
            apps: ArcSwap::from_pointee(HashMap::new()),
            runtime: ArcSwap::from_pointee(HashMap::new()),
            domain_registry: DomainRegistry::new(),
            dynamic_cert: Arc::new(dynamic_cert),
        }
    }

    // TODO: Preserve the in-flight counter when upserting an existing deployment.
    // A case where proxy gets restarted and an app gets deployed, a single deployment
    // might be upsrted twice, once by the initial loading and the second time the general deployment.
    // So the only important thing is this case is to prevent accepting any deployments
    // until the proxy is ready to accept them.
    pub fn upsert(&self, app: DeployAppData) -> Result<()> {
        let routing = self.check_deployment(&app)?;

        let app_entry = Arc::new(AppEntry::from(&app));

        self.apps.rcu(|current| {
            let mut next = current.as_ref().clone();
            next.insert(app.deployment_id.clone(), app_entry.clone());
            Arc::new(next)
        });

        if let Some(container_id) = app.container_id.as_ref() {
            self.runtime.rcu(|current| {
                let mut next = current.as_ref().clone();
                next.insert(
                    app.deployment_id.clone(),
                    Arc::new(BackendRuntime {
                        container_id: container_id.to_owned(),
                        ..Default::default()
                    }),
                );
                next
            });
        }

        if let Some(routing) = routing {
            self.dynamic_cert
                .add_cert(&app.app_id, &app.deployment_id, routing.domain.clone())
                .unwrap_or_else(|err| {
                    tracing::error!(
                        domain = %routing.domain,
                        status = ?app.status,
                        error = %err,
                        "failed to save/update certificates"
                    )
                });
            self.domain_registry
                .rebuild_on_insert(app_entry, routing.to_owned())?;
        }

        Ok(())
    }

    pub fn drain(&self, deployment_id: String) -> Result<()> {
        let mut domain: Option<String> = None;

        self.apps.rcu(|current| {
            let Some(existing) = current.get(&deployment_id) else {
                // Key disappeared between outer check and RCU closure
                return current.clone();
            };

            if existing.status == DeploymentStatus::Draining {
                return current.clone();
            }

            if let Some(routing) = existing.routing.as_ref() {
                domain = Some(routing.domain.clone());
            }

            let mut next = current.as_ref().clone();
            next.insert(
                deployment_id.to_owned(),
                Arc::new(AppEntry {
                    status: DeploymentStatus::Draining,
                    ..existing.as_ref().clone()
                }),
            );
            Arc::new(next)
        });

        if let Some(domain) = domain {
            self.domain_registry
                .rebuild_on_drain(domain, &deployment_id)?;
        }

        self.runtime.rcu(|current| {
            let mut next = current.as_ref().clone();

            if let Some(runtime) = next.get_mut(&deployment_id) {
                Arc::make_mut(runtime).mark_as_draining();
            }

            next
        });

        Ok(())
    }

    pub fn ready_to_terminate_apps(&self, grace_period: std::time::Duration) -> Vec<String> {
        let guard = self.runtime.load();
        guard
            .iter()
            .filter_map(|(deployment_id, runtime)| {
                let Some(drained_started_at) = runtime.drain_started_at else {
                    return None;
                };

                let past_grace = drained_started_at.elapsed() >= grace_period;

                if runtime.get_inflight_count() == 0 || past_grace {
                    return Some(deployment_id.to_owned());
                }

                None
            })
            .collect()
    }

    pub fn remove_drained_app(&self, deployment_id: &str) {
        self.runtime.rcu(|current| {
            if !current.contains_key(deployment_id) {
                return Arc::clone(current);
            }
            let mut next = current.as_ref().clone();
            next.remove(deployment_id);
            Arc::new(next)
        });

        self.apps.rcu(|current| {
            let mut next = current.as_ref().clone();
            next.retain(|_k, app_entry| app_entry.deployment_id != deployment_id);
            next
        });
    }

    fn get_runtime(&self, deployment_id: &str) -> Option<Arc<BackendRuntime>> {
        self.runtime.load().get(deployment_id).cloned()
    }

    fn agent_http_peer(&self) -> Box<HttpPeer> {
        let addr = SocketAddr::from(([127, 0, 0, 1], self.agent.port));
        Box::new(HttpPeer::new(addr, false, String::new()))
    }

    fn check_deployment<'a>(
        &self,
        app: &'a DeployAppData,
    ) -> Result<Option<&'a AppRoutingPayload>> {
        let Some(routing) = app.routing.as_ref() else {
            return Ok(None);
        };

        if routing.domain == self.agent.domain {
            bail!(
                "Refusing application route on reserved agent domain '{}'",
                routing.domain
            );
        }

        if app.status != DeploymentStatus::Active {
            tracing::debug!(
                domain = %routing.domain,
                status = ?app.status,
                "skipping inactive application route"
            );
            bail!("Refusing inactive application route");
        }

        Ok(Some(routing))
    }
}

trait RouteBuilder: Sized {
    type BuildProps;

    fn build(props: Self::BuildProps) -> Result<Self>;
}

struct ServerRoute(LoadBalancer<RoundRobin>);

impl std::fmt::Debug for ServerRoute {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ServerRoute").finish()
    }
}

impl RouteBuilder for ServerRoute {
    type BuildProps = Vec<SocketAddr>;

    fn build(props: Self::BuildProps) -> Result<Self> {
        let mut lb = LoadBalancer::<RoundRobin>::try_from_iter(props)
            .context("application routes must have valid addresses")?;

        lb.set_health_check(TcpHealthCheck::new());
        lb.parallel_health_check = true;

        Ok(Self(lb))
    }
}

impl ServerRoute {
    fn handle_request(&self) -> pingora::Result<(Backend, u16)> {
        let backend = self
            .0
            .select(b"", 256)
            .ok_or_else(|| error_response("no healthy upstream", 502))?;

        let backend_port = backend
            .addr
            .as_inet()
            .map(|inet| inet.port())
            .ok_or_else(|| error_response("could not get backend port", 502))?;

        Ok((backend, backend_port))
    }

    fn resolve_headers(
        &self,
        session: &mut Session,
        path_prefix: Option<String>,
    ) -> pingora::Result<()> {
        let uri = session.req_header().uri.clone();
        let request_headers = session.req_header_mut();

        let new_uri = uri_rewrite(uri, path_prefix).map_err(|e| {
            pingora::Error::because(pingora::ErrorType::InternalError, "invalid uri", e)
        })?;

        request_headers.set_uri(new_uri);

        Ok(())
    }
}

#[derive(Debug)]
struct StaticRoute(StaticRoutingConfig);

impl RouteBuilder for StaticRoute {
    type BuildProps = StaticRoutingConfig;

    fn build(props: Self::BuildProps) -> Result<Self> {
        Ok(Self(props))
    }
}

impl StaticRoute {
    async fn handle_request(
        &self,
        route_props: &RouteProps,
        session: &mut Session,
    ) -> pingora::Result<()> {
        let path = session.req_header().uri.path();
        let remainded_path = path
            .strip_prefix(route_props.path_prefix.as_deref().unwrap_or_default())
            .unwrap_or_default();

        let static_dir = AgentPath::AppStaticDir(
            route_props.app_id.clone(),
            route_props.deployment_id.clone(),
        );

        let file_path = get_static_app_file(
            &static_dir,
            remainded_path,
            &self.0.directory,
            &self.0.index,
        )
        .ok_or_else(|| error_response("could not find file", 404))?;

        file_response(session, file_path).await
    }
}

trait RouteTargetBuild: Sized {
    fn build_target(self) -> Result<RouteTarget>;
}

impl RouteTargetBuild for AppRoutingConfigPayload {
    fn build_target(self) -> Result<RouteTarget> {
        match self {
            AppRoutingConfigPayload::Server(port) => {
                let new_addr = SocketAddr::from(([127, 0, 0, 1], port));
                let target = ServerRoute::build(vec![new_addr])?;
                Ok(RouteTarget::Server(target))
            }
            AppRoutingConfigPayload::Static(config) => {
                let target = StaticRoute::build(config)?;
                Ok(RouteTarget::Static(target))
            }
        }
    }
}

#[derive(Debug)]
enum RouteTarget {
    Server(ServerRoute),
    Static(StaticRoute),
}

#[derive(Debug, Clone)]
struct RouteProps {
    app_id: String,
    deployment_id: String,
    path_prefix: Option<String>,
}

#[derive(Debug, Clone)]
struct PathRoute {
    props: RouteProps,
    target: Arc<RouteTarget>,
}

#[derive(Clone, Default)]
struct DomainRouteTable(Vec<PathRoute>);

impl DomainRouteTable {
    fn match_path(&self, request_path: &str) -> Option<&PathRoute> {
        self.0.iter().find(|route| {
            let path_prefix = route.props.path_prefix.as_deref().unwrap_or_default();

            if let Some(remainder_path) = request_path.strip_prefix(path_prefix) {
                return remainder_path.starts_with("/")
                    || remainder_path.starts_with("?")
                    || remainder_path.is_empty();
            }

            false
        })
    }

    fn rebuild_on_insert(&self, entry: Arc<AppEntry>, routing: &AppRoutingPayload) -> Result<Self> {
        let mut table = self.clone();

        let route_target = routing.config.clone().build_target()?;

        let path_route = PathRoute {
            props: RouteProps {
                app_id: entry.app_id.clone(),
                deployment_id: entry.deployment_id.clone(),
                path_prefix: routing.path_prefix.clone(),
            },
            target: Arc::new(route_target),
        };

        if let Some(exists) = table.0.iter_mut().find(|r| r.props.app_id == entry.app_id) {
            *exists = path_route;
        } else {
            table.0.push(path_route);
        }

        table.sort();

        Ok(table)
    }

    fn rebuild_on_drain(&self, deployment_id: &str) -> Result<Self> {
        let mut table = self.clone();
        table.0.retain(|r| r.props.deployment_id != deployment_id);
        Ok(table)
    }

    fn sort(&mut self) {
        self.0.sort_by(|a, b| {
            let b_len = b.props.path_prefix.as_deref().unwrap_or_default().len();
            let a_len = a.props.path_prefix.as_deref().unwrap_or_default().len();
            b_len.cmp(&a_len)
        });
    }
}

struct DomainRegistry(ArcSwap<HashMap<String, Arc<DomainRouteTable>>>);

impl DomainRegistry {
    fn new() -> Self {
        Self(ArcSwap::from_pointee(HashMap::new()))
    }

    fn rebuild_on_insert(
        &self,
        app_entry: Arc<AppEntry>,
        routing: AppRoutingPayload,
    ) -> Result<()> {
        let domain = routing.domain.clone();
        let current = self.0.load();
        let table = current.get(&domain).cloned().unwrap_or_default();
        let rebuilt = Arc::new(table.rebuild_on_insert(app_entry, &routing)?);

        self.0.rcu(|current| {
            let mut next = (**current).clone();
            next.insert(domain.clone(), rebuilt.clone());
            next
        });

        Ok(())
    }

    fn rebuild_on_drain(&self, domain: String, deployment_id: &str) -> Result<()> {
        let current = self.0.load();
        let Some(table) = current.get(&domain).cloned() else {
            return Ok(());
        };
        let rebuilt = Arc::new(table.rebuild_on_drain(deployment_id)?);

        self.0.rcu(|current| {
            let mut next = (**current).clone();
            next.insert(domain.clone(), rebuilt.clone());
            next
        });

        Ok(())
    }

    fn find_path_route(&self, domain: &str, request_path: &str) -> Option<PathRoute> {
        let registry = self.0.load();
        let table = registry.get(domain)?;

        let path_route = table.clone().match_path(request_path)?.clone();

        Some(path_route)
    }
}

pub struct ProxyService(pub Arc<ProxyRegistry>);

#[derive(Debug, Default)]
pub struct RequestCtx {
    backend_runtime: Option<Arc<BackendRuntime>>,
}

#[async_trait]
impl ProxyHttp for ProxyService {
    type CTX = RequestCtx;

    fn new_ctx(&self) -> Self::CTX {
        RequestCtx::default()
    }

    async fn upstream_peer(
        &self,
        session: &mut Session,
        _ctx: &mut Self::CTX,
    ) -> pingora::Result<Box<HttpPeer>> {
        let (domain, path) = extract_domain_and_path(session)?;

        if domain == self.0.agent.domain {
            return Ok(self.0.agent_http_peer());
        }

        let path_route = self
            .0
            .domain_registry
            .find_path_route(&domain, &path)
            .ok_or_else(|| error_response("could not find app for this route", 404))?;

        if let RouteTarget::Server(server_route) = path_route.target.as_ref() {
            let (backend, _port) = server_route.handle_request()?;

            server_route.resolve_headers(session, path_route.props.path_prefix)?;

            return Ok(Box::new(HttpPeer::new(backend, false, String::new())));
        }

        Err(error_response(
            "static route should have been handled already",
            502,
        ))
    }

    async fn request_filter(
        &self,
        session: &mut Session,
        ctx: &mut Self::CTX,
    ) -> pingora::Result<bool, Box<pingora::Error>> {
        let (domain, path) = extract_domain_and_path(session)?;

        if domain == self.0.agent.domain {
            return Ok(false);
        }

        let Some(path_route) = self.0.domain_registry.find_path_route(&domain, &path) else {
            session.shutdown().await;
            return Ok(true);
        };

        if let RouteTarget::Static(static_route) = path_route.target.as_ref() {
            static_route
                .handle_request(&path_route.props, session)
                .await?;
            return Ok(true);
        }

        let backend = self
            .0
            .get_runtime(&path_route.props.deployment_id)
            .ok_or_else(|| error_response("server runtime not found", 500))?;

        // TODO: There is an edge case. OS preempting the thread
        // A scenario where OS preempts a thread which already matched a route in memory,
        // that would pause the request. So the inflight count won't be increased.
        // At the same time that app is marked to be drained. Janitor sees the 0 count and drains it instantly.
        // When OS resumes the thread, the request is also resumed but the container is already stopped.
        backend.increase_count();
        ctx.backend_runtime = Some(backend);

        Ok(false)
    }

    async fn logging(
        &self,
        _session: &mut Session,
        _e: Option<&pingora::Error>,
        ctx: &mut Self::CTX,
    ) {
        if let Some(backend) = ctx.backend_runtime.take() {
            backend.decrease_count();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn proxy_registry() -> ProxyRegistry {
        let env = ElevonEnv {
            agent_domain: "domain.com".to_string(),
            agent_port: 3333,
            proxy_http_port: 6188,
            proxy_https_port: None,
            turso_remote_url: None,
        };
        ProxyRegistry::new(&env)
    }

    fn populate_test_routes(proxy_registry: &ProxyRegistry) {
        proxy_registry
            .upsert(DeployAppData {
                app_id: "none".to_string(),
                deployment_id: "none".to_string(),
                status: DeploymentStatus::Active,
                container_id: Some("none".to_string()),
                routing: Some(AppRoutingPayload {
                    domain: "test.com".to_string(),
                    path_prefix: None,
                    tls: None,
                    config: AppRoutingConfigPayload::Server(3000),
                }),
            })
            .unwrap();

        proxy_registry
            .upsert(DeployAppData {
                app_id: "test".to_string(),
                deployment_id: "test".to_string(),
                status: DeploymentStatus::Active,
                container_id: Some("test".to_string()),
                routing: Some(AppRoutingPayload {
                    domain: "test.com".to_string(),
                    path_prefix: Some("/test".to_string()),
                    tls: None,
                    config: AppRoutingConfigPayload::Server(3000),
                }),
            })
            .unwrap();

        proxy_registry
            .upsert(DeployAppData {
                app_id: "testing".to_string(),
                deployment_id: "testing".to_string(),
                status: DeploymentStatus::Active,
                container_id: Some("testing".to_string()),
                routing: Some(AppRoutingPayload {
                    domain: "test.com".to_string(),
                    path_prefix: Some("/testing".to_string()),
                    tls: None,
                    config: AppRoutingConfigPayload::Server(3001),
                }),
            })
            .unwrap();

        proxy_registry
            .upsert(DeployAppData {
                app_id: "testing-api".to_string(),
                deployment_id: "testing-api".to_string(),
                status: DeploymentStatus::Active,
                container_id: Some("testing-api".to_string()),
                routing: Some(AppRoutingPayload {
                    domain: "test.com".to_string(),
                    path_prefix: Some("/testing/api".to_string()),
                    tls: None,
                    config: AppRoutingConfigPayload::Server(3001),
                }),
            })
            .unwrap();
    }

    #[test]
    fn test_server_on_path() {
        let proxy_registry = proxy_registry();

        populate_test_routes(&proxy_registry);

        let req_1 = proxy_registry
            .domain_registry
            .find_path_route("test.com", "")
            .unwrap();

        assert_eq!(req_1.props.app_id, "none".to_string());
        assert_eq!(req_1.props.path_prefix, None);

        let req_2 = proxy_registry
            .domain_registry
            .find_path_route("test.com", "/testing/test")
            .unwrap();

        assert_eq!(req_2.props.app_id, "testing".to_string());
        assert_eq!(req_2.props.path_prefix, Some("/testing".to_string()));

        let fallback_route = proxy_registry
            .domain_registry
            .find_path_route("test.com", "/aaaaaaasafffd")
            .unwrap();

        assert_eq!(fallback_route.props.app_id, "none".to_string());
        assert_eq!(fallback_route.props.path_prefix, None);

        let query_params_req = proxy_registry
            .domain_registry
            .find_path_route("test.com", "/test?v=123123")
            .unwrap();

        assert_eq!(query_params_req.props.app_id, "test".to_string());
        assert_eq!(
            query_params_req.props.path_prefix,
            Some("/test".to_string())
        );

        let exact_path_req = proxy_registry
            .domain_registry
            .find_path_route("test.com", "/test")
            .unwrap();

        assert_eq!(exact_path_req.props.app_id, "test".to_string());
        assert_eq!(exact_path_req.props.path_prefix, Some("/test".to_string()));

        let testing_api_req = proxy_registry
            .domain_registry
            .find_path_route("test.com", "/testing/api/users")
            .unwrap();

        assert_eq!(testing_api_req.props.app_id, "testing-api".to_string());
        assert_eq!(
            testing_api_req.props.path_prefix,
            Some("/testing/api".to_string())
        );

        let boundary_case_req = proxy_registry
            .domain_registry
            .find_path_route("test.com", "/testinghsjdfhsjdhfshjfd")
            .unwrap();

        assert_eq!(boundary_case_req.props.app_id, "none".to_string());
    }

    #[test]
    fn test_route_statuses() {
        let proxy_registry = proxy_registry();

        proxy_registry
            .upsert(DeployAppData {
                app_id: "draining".to_string(),
                deployment_id: "draining".to_string(),
                status: DeploymentStatus::Active,
                container_id: None,
                routing: Some(AppRoutingPayload {
                    domain: "test.com".to_string(),
                    path_prefix: Some("/api".to_string()),
                    tls: None,
                    config: AppRoutingConfigPayload::Server(3000),
                }),
            })
            .unwrap();

        // proxy_registry
        //     .upsert(DeployAppData {
        //         app_id: "active".to_string(),
        //         deployment_id: "active".to_string(),
        //         status: DeploymentStatus::Active,
        //         container_id: None,
        //         routing: Some(AppRoutingPayload {
        //             domain: "test.com".to_string(),
        //             path_prefix: Some("/api".to_string()),
        //             tls: None,
        //             config: AppRoutingConfigPayload::Server(3001),
        //         }),
        //     })
        //     .unwrap();

        let req = proxy_registry
            .domain_registry
            .find_path_route("test.com", "/api")
            .unwrap();

        assert_eq!(req.props.app_id, "active".to_string());
    }
}
