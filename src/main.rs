use crate::database::ConnectionPool;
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
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    dotenvy::dotenv().ok();

    let redis = bb8::Pool::builder()
        .build(redis::Client::open(env::var("REDIS_URL")?)?)
        .await?;

    let prod = env::var("ENVIRONMENT").unwrap_or_else(|_| "development".to_owned()) == "production";

    let reqwest = reqwest::Client::new();

    let ctx = Ctx {
        redis,
        prod,
        reqwest,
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
