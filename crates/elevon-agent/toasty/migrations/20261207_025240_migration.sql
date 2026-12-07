CREATE TABLE "auth_keys" (
    "id" BLOB NOT NULL,
    "name" TEXT NOT NULL,
    "key_hash" TEXT NOT NULL,
    "enabled" BOOLEAN NOT NULL,
    "last_used_at" TEXT,
    "expires_at" TEXT NOT NULL,
    "revoked_at" TEXT,
    "created_at" TEXT NOT NULL,
    "updated_at" TEXT NOT NULL,
    PRIMARY KEY ("id")
);
-- #[toasty::breakpoint]
CREATE UNIQUE INDEX "index_auth_keys_by_name" ON "auth_keys" ("name");
-- #[toasty::breakpoint]
CREATE UNIQUE INDEX "index_auth_keys_by_key_hash" ON "auth_keys" ("key_hash");
-- #[toasty::breakpoint]
CREATE TABLE "apps" (
    "id" BLOB NOT NULL,
    "name" VARCHAR(32) NOT NULL,
    "project" TEXT NOT NULL,
    "keep_releases" INTEGER NOT NULL,
    "created_at" TEXT NOT NULL,
    "updated_at" TEXT NOT NULL,
    PRIMARY KEY ("id")
);
-- #[toasty::breakpoint]
CREATE UNIQUE INDEX "index_apps_by_name_and_project" ON "apps" ("name", "project");
-- #[toasty::breakpoint]
CREATE INDEX "index_apps_by_name" ON "apps" ("name");
-- #[toasty::breakpoint]
CREATE INDEX "index_apps_by_project" ON "apps" ("project");
-- #[toasty::breakpoint]
CREATE TABLE "deployments" (
    "id" BLOB NOT NULL,
    "app_id" BLOB NOT NULL,
    "image_ref" TEXT NOT NULL,
    "container_id" TEXT,
    "routing" BOOLEAN,
    "routing_domain" TEXT,
    "routing_path_prefix" TEXT,
    "routing_config" TEXT CHECK ("routing_config" IN ('server_routing', 'static_routing')),
    "routing_config_inner_internal_port" INTEGER,
    "routing_config_inner_exposed_port" INTEGER,
    "routing_config_inner_directory" TEXT,
    "routing_config_inner_index" TEXT,
    "status" TEXT NOT NULL CHECK ("status" IN ('pending', 'active', 'draining', 'drained', 'failed', 'pruned')),
    "created_at" TEXT NOT NULL,
    "updated_at" TEXT NOT NULL,
    PRIMARY KEY ("id")
);
-- #[toasty::breakpoint]
CREATE INDEX "index_deployments_by_app_id" ON "deployments" ("app_id");
-- #[toasty::breakpoint]
CREATE INDEX "index_deployments_by_image_ref" ON "deployments" ("image_ref");
-- #[toasty::breakpoint]
CREATE INDEX "index_deployments_by_container_id" ON "deployments" ("container_id");
-- #[toasty::breakpoint]
CREATE TABLE "deployment_options" (
    "id" BLOB NOT NULL,
    "deployment_id" BLOB NOT NULL,
    "role" TEXT NOT NULL CHECK ("role" IN ('web', 'worker')),
    "runtime_cmd" TEXT,
    "runtime_restart" TEXT,
    "runtime_memory_limit" BIGINT,
    "runtime_cpu_limit" BIGINT,
    "runtime_network" TEXT,
    "healthcheck_start_period" INTEGER NOT NULL,
    "healthcheck_interval" INTEGER NOT NULL,
    "healthcheck_timeout" INTEGER NOT NULL,
    "healthcheck_retries" INTEGER NOT NULL,
    "healthcheck_stabilization" INTEGER NOT NULL,
    "healthcheck_required_successes" INTEGER NOT NULL,
    "healthcheck_path" TEXT,
    PRIMARY KEY ("id")
);
-- #[toasty::breakpoint]
CREATE UNIQUE INDEX "index_deployment_options_by_deployment_id" ON "deployment_options" ("deployment_id");
