use crate::{Ctx, database::DatabaseConnection, error::AppError};
use axum::{
    extract::State,
    response::{IntoResponse, Redirect},
};
use axum_extra::extract::{
    CookieJar,
    cookie::{Cookie, SameSite},
};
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
