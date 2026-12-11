use std::time::Duration;

use elevon_agent::{api::run_api_server, cli::ApiArgs, config::Config, env::ElevonEnv};

const API_PORT: u16 = 3333;

#[tokio::test]
#[cfg(feature = "heavy_tests")]
async fn test_api() {
    use elevon_config::ElevonConfig;

    let config = Config::from_file("./tests/config_test_1.yml".to_owned()).unwrap();
    ElevonEnv::setup(config).unwrap();

    let env = ElevonEnv::load().unwrap();

    let server =
        tokio::spawn(async move { run_api_server(ApiArgs { port: API_PORT }, &env).await });

    check_server_health().await;

    // TODO: Add tests

    server.abort();
    let _ = server.await;
}

async fn check_server_health() {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let Ok(response) =
                reqwest::get(format!("http://127.0.0.1:{}/health", API_PORT)).await
            {
                if response.status().is_success() {
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("API did not become ready");
}
