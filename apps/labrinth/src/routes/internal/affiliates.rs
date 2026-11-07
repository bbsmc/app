use actix_web::{HttpRequest, HttpResponse, web};
use chrono::{DateTime, Utc};
use serde::Serialize;
use sqlx::PgPool;

use crate::auth::check_is_admin_from_headers;
use crate::database::redis::RedisPool;
use crate::models::ids::ProjectId;
use crate::models::pats::Scopes;
use crate::queue::session::AuthQueue;
use crate::routes::ApiError;

pub fn config(cfg: &mut web::ServiceConfig) {
    cfg.route("affiliates", web::get().to(list_affiliates));
}

#[derive(Serialize)]
pub struct ProjectAffiliateRow {
    pub project_id: ProjectId,
    pub slug: Option<String>,
    pub project_name: String,
    pub icon_url: Option<String>,
    pub name: String,
    pub code: Option<String>,
    pub link: String,
    pub updated_at: DateTime<Utc>,
}

pub async fn list_affiliates(
    req: HttpRequest,
    pool: web::Data<PgPool>,
    redis: web::Data<RedisPool>,
    session_queue: web::Data<AuthQueue>,
) -> Result<HttpResponse, ApiError> {
    check_is_admin_from_headers(
        &req,
        &**pool,
        &redis,
        &session_queue,
        Some(&[Scopes::USER_READ]),
    )
    .await?;

    let rows = sqlx::query!(
        "
        SELECT ma.mod_id, m.slug, m.name AS project_name, m.icon_url,
               ma.name, ma.code, ma.link, ma.updated_at
        FROM mods_affiliates ma
        INNER JOIN mods m ON m.id = ma.mod_id
        ORDER BY ma.updated_at DESC
        "
    )
    .fetch_all(&**pool)
    .await?;

    let items = rows
        .into_iter()
        .map(|r| ProjectAffiliateRow {
            project_id: ProjectId(r.mod_id as u64),
            slug: r.slug,
            project_name: r.project_name,
            icon_url: r.icon_url,
            name: r.name,
            code: Some(r.code).filter(|c| !c.is_empty()),
            link: r.link,
            updated_at: r.updated_at,
        })
        .collect::<Vec<_>>();

    Ok(HttpResponse::Ok().json(items))
}
