use crate::database::ConnectionPool;
use aws_config::{BehaviorVersion, SdkConfig};
use axum::{Router, http::HeaderValue, routing::get};
use reqwest::Method;
use std::env;
use tower_http::{
    cors::{AllowHeaders, CorsLayer},
    services::ServeDir,
};

mod aws;
mod database;
mod error;

#[derive(Clone)]
struct Ctx {
    redis: ConnectionPool,
    prod: bool,
    reqwest: reqwest::Client,
    aws_cfg: SdkConfig,
    client_url: String,
    api_url: String,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    dotenvy::dotenv().ok();

    let redis = bb8::Pool::builder()
        .build(redis::Client::open(env::var("REDIS_URL")?)?)
        .await?;

    let prod = env::var("ENVIRONMENT").unwrap_or_else(|_| "development".to_owned()) == "production";
    let client_url =
        env::var("CLIENT_URL").unwrap_or_else(|_| "http://127.0.0.1:8080/web".to_owned());
    let api_url = env::var("API_URL").unwrap_or_else(|_| "http://127.0.0.1:8080".to_owned());

    let reqwest = reqwest::Client::new();

    let aws_cfg = aws_config::load_defaults(BehaviorVersion::latest()).await;

    let ctx = Ctx {
        redis,
        prod,
        reqwest,
        aws_cfg,
        client_url,
        api_url,
    };

    let cors = CorsLayer::new()
        .allow_methods([Method::GET])
        .allow_origin("https://lambda.new".parse::<HeaderValue>()?)
        .allow_headers(AllowHeaders::mirror_request())
        .allow_credentials(true);

    let mut app = Router::new()
        .route("/", get(|| async { "Hello, World!" }))
        .nest("/aws", aws::mount())
        .with_state(ctx)
        .layer(cors);

    if !prod {
        app = app.nest_service("/web", ServeDir::new("web"))
    }

    let listener = tokio::net::TcpListener::bind("127.0.0.1:8080").await?;
    println!("listening on http://{}", listener.local_addr()?);
    Ok(axum::serve(listener, app).await?)
}
