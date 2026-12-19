use crate::database::ConnectionPool;
use axum::{Router, routing::get};
use std::env;

mod database;
mod error;

#[derive(Clone)]
struct Ctx {
    redis: ConnectionPool,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    dotenvy::dotenv().ok();

    let redis = bb8::Pool::builder()
        .build(redis::Client::open(env::var("REDIS_URL")?)?)
        .await?;

    let ctx = Ctx { redis };

    let app = Router::new()
        .route("/", get(|| async { "Hello, World!" }))
        .with_state(ctx);

    let listener = tokio::net::TcpListener::bind("127.0.0.1:8080").await?;
    println!("listening on http://{}", listener.local_addr()?);
    Ok(axum::serve(listener, app).await?)
}
