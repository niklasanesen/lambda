use crate::{Ctx, database::DatabaseConnection, error::AppError};
use anyhow::Context;
use aws_config::SdkConfig;
use aws_sdk_sts::{
    config::{Credentials, SharedCredentialsProvider},
    error::ProvideErrorMetadata,
};
use axum::{
    Json,
    extract::State,
    response::{IntoResponse, Redirect},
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

pub async fn connect(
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
pub struct CfReq {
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

pub async fn events(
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
