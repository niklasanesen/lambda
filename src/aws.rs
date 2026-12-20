use crate::{
    Ctx,
    database::{ConnectionPool, DatabaseConnection},
    error::AppError,
};
use anyhow::Context;
use askama::Template;
use aws_config::SdkConfig;
use aws_sdk_sts::{
    config::{Credentials, SharedCredentialsProvider},
    error::ProvideErrorMetadata,
};
use axum::{
    Json, Router,
    extract::{FromRef, FromRequestParts, OptionalFromRequestParts, State},
    http::request::Parts,
    response::{Html, IntoResponse, Redirect},
    routing::{get, post},
};
use axum_extra::extract::{
    CookieJar,
    cookie::{Cookie, SameSite},
};
use redis::{AsyncCommands, aio::MultiplexedConnection};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

const SESSION: &str = "session";
const SESSION_TTL: u64 = 60 * 60 * 24 * 30;

pub struct AwsConnection(pub SdkConfig);

impl<S> OptionalFromRequestParts<S> for AwsConnection
where
    ConnectionPool: FromRef<S>,
    SdkConfig: FromRef<S>,
    S: Send + Sync,
{
    type Rejection = AppError;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &S,
    ) -> Result<Option<Self>, Self::Rejection> {
        let Ok(jar) = CookieJar::from_request_parts(parts, state).await;
        let DatabaseConnection(mut db_conn) =
            DatabaseConnection::from_request_parts(parts, state).await?;
        if let Some(session) = jar.get(SESSION)
            && let Ok(session_id) = session.value().parse::<Uuid>()
            && let Some(external_id) = db_conn
                .get::<_, Option<Uuid>>(format!("session:{session_id}:aws"))
                .await?
            && let Some(role_arn) = db_conn
                .get::<_, Option<String>>(format!("aws:{external_id}"))
                .await?
            && !role_arn.is_empty()
        {
            return Ok(
                try_assume_role(false, SdkConfig::from_ref(state), &role_arn, external_id)
                    .await
                    .ok()
                    .map(Self),
            );
        }
        Ok(None)
    }
}

impl FromRef<Ctx> for SdkConfig {
    fn from_ref(ctx: &Ctx) -> SdkConfig {
        ctx.aws_cfg.clone()
    }
}

pub fn mount() -> Router<Ctx> {
    Router::new()
        .route("/connect", post(connect))
        .route("/events", post(events))
        .route("/disconnect", post(disconnect))
        .route("/status", get(status))
}

async fn connect(
    jar: CookieJar,
    DatabaseConnection(mut db_conn): DatabaseConnection,
    State(Ctx { prod, .. }): State<Ctx>,
) -> Result<impl IntoResponse, AppError> {
    let session_id = jar
        .get(SESSION)
        .and_then(|c| c.value().parse::<Uuid>().ok())
        .unwrap_or_else(Uuid::new_v4);
    let external_id = Uuid::new_v4();

    redis::pipe()
        .atomic()
        .set_ex(format!("aws:{external_id}"), "", 3600)
        .set_ex(
            format!("session:{session_id}:aws"),
            external_id,
            SESSION_TTL,
        )
        .query_async::<()>(&mut *db_conn)
        .await?;

    let session = Cookie::build((SESSION, session_id.to_string()))
        .path("/")
        .http_only(true)
        .secure(prod)
        .same_site(SameSite::Lax)
        .max_age(time::Duration::seconds(SESSION_TTL as i64));

    let connect_url = format!(
        "https://eu-west-1.console.aws.amazon.com/cloudformation/home?region=eu-west-1#/stacks/create/review?templateURL=https://lambda-new-bucket-511515044357.s3.eu-west-1.amazonaws.com/connect.json&stackName=lambda-new-stack-{external_id}&param_ExternalId={external_id}"
    );

    Ok((jar.add(session), Redirect::to(&connect_url)))
}

#[derive(Deserialize)]
enum ReqType {
    Create,
    Update,
    Delete,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Props {
    external_id: Uuid,
    role_arn: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct CfReq {
    request_type: ReqType,
    request_id: String,
    stack_id: String,
    #[serde(rename = "ResponseURL")]
    response_url: String,
    logical_resource_id: String,
    resource_properties: Props,
}

#[derive(Serialize)]
#[serde(rename_all = "UPPERCASE")]
enum Status {
    Success,
    Failed,
}

#[derive(Serialize)]
#[serde(rename_all = "PascalCase")]
struct CfRes {
    status: Status,
    request_id: String,
    stack_id: String,
    logical_resource_id: String,
    physical_resource_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<String>,
}

async fn events(
    DatabaseConnection(mut db_conn): DatabaseConnection,
    State(Ctx {
        reqwest, aws_cfg, ..
    }): State<Ctx>,
    Json(CfReq {
        request_type,
        request_id,
        stack_id,
        response_url,
        logical_resource_id,
        resource_properties,
    }): Json<CfReq>,
) -> Result<(), AppError> {
    let (status, reason) =
        match events_helper(&resource_properties, &mut db_conn, request_type, aws_cfg).await {
            Ok(()) => (Status::Success, None),
            Err(e) => (Status::Failed, Some(e.to_string())),
        };
    let body = CfRes {
        status,
        request_id,
        stack_id,
        logical_resource_id,
        physical_resource_id: resource_properties.external_id.to_string(),
        reason,
    };
    reqwest
        .put(response_url)
        .json(&body)
        .send()
        .await
        .context("failed to send request to cloudformation")?
        .error_for_status()
        .context("cloudformation server returned an error")?;
    Ok(())
}

async fn events_helper(
    Props {
        external_id,
        role_arn,
    }: &Props,
    db_conn: &mut MultiplexedConnection,
    request_type: ReqType,
    aws_cfg: SdkConfig,
) -> anyhow::Result<()> {
    let aws_key = format!("aws:{external_id}");
    let stored_role_arn: Option<String> = db_conn.get(&aws_key).await?;
    match request_type {
        ReqType::Create | ReqType::Update => {
            let stored_role_arn = stored_role_arn.context("unknown or expired aws connection")?;
            if !stored_role_arn.is_empty() {
                anyhow::ensure!(
                    stored_role_arn == *role_arn,
                    "aws connection already in use"
                );
                return Ok(());
            }
            try_assume_role(true, aws_cfg, role_arn, *external_id).await?;
            db_conn
                .set_ex::<_, _, ()>(aws_key, role_arn, SESSION_TTL)
                .await?;
        }
        ReqType::Delete => {
            if stored_role_arn.as_deref() == Some(role_arn.as_str()) {
                db_conn.del::<_, ()>(aws_key).await?;
            }
        }
    };
    Ok(())
}

async fn try_assume_role(
    delay: bool,
    aws_cfg: SdkConfig,
    role_arn: &str,
    external_id: Uuid,
) -> anyhow::Result<SdkConfig> {
    if delay {
        tokio::time::sleep(tokio::time::Duration::from_secs(5)).await;
    }
    let sts = aws_sdk_sts::Client::new(&aws_cfg);
    let mut attempt = 1;
    let out = loop {
        let res = sts
            .assume_role()
            .role_arn(role_arn)
            .external_id(external_id)
            .role_session_name("lambda-new-session")
            .send()
            .await;
        match res {
            Ok(out) => break out,
            Err(e) if attempt < 3 => match e.code() {
                Some("AccessDenied") => {
                    tokio::time::sleep(tokio::time::Duration::from_secs(attempt * 5)).await;
                    attempt += 1;
                }
                _ => anyhow::bail!("failed to assume role"),
            },
            Err(_) => anyhow::bail!("failed to assume role"),
        }
    };
    let creds = out
        .credentials
        .context("missing credentials from assume role output")?;
    Ok(aws_cfg
        .into_builder()
        .credentials_provider(SharedCredentialsProvider::new(Credentials::new(
            creds.access_key_id,
            creds.secret_access_key,
            Some(creds.session_token),
            std::time::SystemTime::try_from(creds.expiration).ok(),
            "lambda-new-provider",
        )))
        .build())
}

async fn disconnect(
    jar: CookieJar,
    DatabaseConnection(mut db_conn): DatabaseConnection,
    State(Ctx { client_url, .. }): State<Ctx>,
) -> Result<impl IntoResponse, AppError> {
    if let Some(session) = jar.get(SESSION)
        && let Ok(session_id) = session.value().parse::<Uuid>()
        && let Some(external_id) = db_conn
            .get_del::<_, Option<Uuid>>(format!("session:{session_id}:aws"))
            .await?
    {
        db_conn.del::<_, ()>(format!("aws:{external_id}")).await?;
    }
    Ok(Redirect::to(&format!("{client_url}/")))
}

#[derive(Template)]
#[template(
    ext = "html",
    source = r#"
<form
    method="post"
    action="{{ api_url }}/aws/{% if connected %}disconnect{% else %}connect{% endif %}"
    {% if !connected %}target="_blank"{% endif %}
>
    <button class="btn btn-primary duration-300">
        <span class="shrink-0 size-2.5 rounded-full {% if connected %}bg-green-500{% else %}bg-red-500{% endif %}"></span>
        {% if connected %}disconnect aws{% else %}connect aws{% endif %}
    </button>
</form>
"#
)]
struct StatusTemplate {
    api_url: String,
    connected: bool,
}

async fn status(
    State(Ctx { api_url, .. }): State<Ctx>,
    aws_conn: Option<AwsConnection>,
) -> Result<Html<String>, AppError> {
    Ok(Html(
        StatusTemplate {
            api_url,
            connected: aws_conn.is_some(),
        }
        .render()?,
    ))
}
