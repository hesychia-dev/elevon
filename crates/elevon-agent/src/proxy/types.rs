use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Instant,
};

use elevon_contracts::deploy::AppRoutingPayload;
use serde::{Deserialize, Serialize};

use crate::api::db::models::DeploymentStatus;

#[derive(Serialize, Deserialize)]
#[serde(tag = "event", content = "data")]
pub enum AgentEvent {
    UpsertRoute(DeployAppData),
    DrainApp(String),
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DeployAppData {
    pub app_id: String,
    pub deployment_id: String,
    pub status: DeploymentStatus,
    pub container_id: Option<String>,
    pub routing: Option<AppRoutingPayload>,
}

#[derive(Debug, Clone, Default)]
pub struct BackendRuntime {
    pub container_id: Option<String>,
    pub inflight: Arc<AtomicUsize>,
    pub drain_started_at: Arc<Mutex<Option<Instant>>>,
}

impl BackendRuntime {
    pub fn get_inflight_count(&self) -> usize {
        self.inflight.load(std::sync::atomic::Ordering::Relaxed)
    }

    pub fn increase_count(&self) {
        self.inflight.fetch_add(1, Ordering::Relaxed);
    }

    pub fn decrease_count(&self) {
        self.inflight.fetch_sub(1, Ordering::Relaxed);
    }

    pub fn mark_as_draining(&self) {
        if let Ok(mut guard) = self.drain_started_at.lock() {
            if guard.is_none() {
                *guard = Some(Instant::now());
            }
        }
    }

    pub fn drain_started_at(&self) -> Option<Instant> {
        self.drain_started_at
            .lock()
            .map(|guard| *guard)
            .unwrap_or(None)
    }
}
