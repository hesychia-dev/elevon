use std::sync::Arc;

use anyhow::Result;

use crate::{
    env::ElevonEnv,
    proxy::{routing::ProxyRegistry, types::DeployAppData},
    socket::{Socket, SocketType, UnixClient},
};

pub struct ProxyState {
    pub registry: Arc<ProxyRegistry>,
    pub proxy_socket: Arc<Socket>,
}

impl ProxyState {
    pub fn new(env: &ElevonEnv) -> Arc<Self> {
        Arc::new(ProxyState {
            registry: Arc::new(ProxyRegistry::new(env)),
            proxy_socket: Arc::new(Socket::new(SocketType::Proxy, true).unwrap()),
        })
    }

    pub async fn load_deployments(&self) -> Result<()> {
        let unix_client = UnixClient::new()?;

        for _ in 0..20 {
            let response = unix_client
                .client
                .get(unix_client.resolve_url("/deploy/local/deployments/load"))
                .send()
                .await;

            match response {
                Ok(res) => {
                    let apps: Vec<DeployAppData> = res.json().await?;

                    if apps.is_empty() {
                        return Ok(());
                    }

                    tracing::info!("Found {} running apps, upserting them...", apps.len());

                    for app in apps {
                        self.registry.upsert(app)?;
                    }

                    return Ok(());
                }
                Err(err) => {
                    tracing::warn!(%err, "proxy containers request error, retrying");
                }
            }

            tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        }

        anyhow::bail!("failed to load initial containers from API");
    }
}
