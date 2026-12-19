use crate::database::ConnectionPool;
use aws_config::{BehaviorVersion, SdkConfig};
use axum::{
    Router,
    routing::{get, post},
};
use std::env;

mod aws;
mod database;
mod error;

#[derive(Clone)]
struct Ctx {
    redis: ConnectionPool,
    prod: bool,
    reqwest: reqwest::Client,
    aws_cfg: SdkConfig,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    dotenvy::dotenv().ok();

    let redis = bb8::Pool::builder()
        .build(redis::Client::open(env::var("REDIS_URL")?)?)
        .await?;

    let prod = env::var("ENVIRONMENT").unwrap_or_else(|_| "development".to_owned()) == "production";

    let reqwest = reqwest::Client::new();

    let aws_cfg = aws_config::load_defaults(BehaviorVersion::latest()).await;

    let ctx = Ctx {
        redis,
        prod,
        reqwest,
        aws_cfg,
    };

    let app = Router::new()
        .route("/", get(|| async { "Hello, World!" }))
        .route("/aws/connect", get(aws::connect))
        .route("/aws/events", post(aws::events))
        .with_state(ctx);

    let listener = tokio::net::TcpListener::bind("127.0.0.1:8080").await?;
    println!("listening on http://{}", listener.local_addr()?);
    Ok(axum::serve(listener, app).await?)
}
