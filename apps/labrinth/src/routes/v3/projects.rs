use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use crate::auth::checks::{
    check_resource_ban, filter_visible_versions, is_visible_project,
};
use crate::auth::{
    filter_visible_projects, get_optional_user_from_headers,
    get_user_from_headers,
};
use crate::database::models::notification_item::NotificationBuilder;
use crate::database::models::project_item::{GalleryItem, ModCategory};
use crate::database::models::project_pricing_item::ProjectPricing;
use crate::database::models::thread_item::ThreadMessageBuilder;
use crate::database::models::user_purchase_item::UserPurchase;
use crate::database::models::{TeamMember, ids as db_ids, image_item};
use crate::database::redis::RedisPool;
use crate::database::{self, models as db_models};
use crate::file_hosting::FileHost;
use crate::models;
// BBSMC 上游提交 79c263301: 移除 parse_base62，使用数据库 text_id_lower 列检查 slug 冲突
use crate::models::images::ImageContext;
use crate::models::notifications::NotificationBody;
use crate::models::pats::Scopes;
use crate::models::projects::{
    MonetizationStatus, Project, ProjectId, ProjectStatus, SearchRequest,
};
use crate::models::teams::ProjectPermissions;
use crate::models::threads::MessageBody;
use crate::queue::moderation::AutomatedModerationQueue;
use crate::queue::session::AuthQueue;
use crate::routes::ApiError;
use crate::search::indexing::remove_documents;
use crate::search::{SearchConfig, SearchError, search_for_project};
use crate::util::img;
use crate::util::img::{delete_old_images, upload_image_optimized};
use crate::util::routes::{parse_limited_ids_json, read_from_payload};
use crate::util::validate::validation_errors_to_string;
use actix_web::{HttpRequest, HttpResponse, web};
use chrono::Utc;
use futures::TryStreamExt;
use itertools::Itertools;
use serde::{Deserialize, Serialize};
use serde_json::json;
use sqlx::PgPool;
use validator::Validate;

pub fn config(cfg: &mut web::ServiceConfig) {
    cfg.route("search", web::get().to(project_search));
    cfg.route("projects", web::get().to(projects_get));
    cfg.route("projects", web::patch().to(projects_edit));
    cfg.route("projects_random", web::get().to(random_projects_get));

    cfg.service(
        web::scope("project")
            .route("{id}", web::get().to(project_get))
            .route("{id}/check", web::get().to(project_get_check))
            .route("{id}", web::delete().to(project_delete))
            .route("{id}", web::patch().to(project_edit))
            .route(
                "{id}/incentive/apply",
                web::post().to(super::incentive::apply_incentive),
            )
            .route(
                "{id}/incentive/application",
                web::get().to(super::incentive::get_application),
            )
            .route(
                "{id}/incentive/application",
                web::delete().to(super::incentive::withdraw_application),
            )
            .route("{id}/icon", web::patch().to(project_icon_edit))
            .route("{id}/icon", web::delete().to(delete_project_icon))
            .route("{id}/gallery", web::post().to(add_gallery_item))
            .route("{id}/gallery", web::patch().to(edit_gallery_item))
            .route("{id}/gallery", web::delete().to(delete_gallery_item))
            .route("{id}/follow", web::post().to(project_follow))
            .route("{id}/follow", web::delete().to(project_unfollow))
            .route("{id}/organization", web::get().to(project_get_organization))
            .route("{id}/wiki", web::get().to(super::wikis::wiki_list))
            .route(
                "{id}/wiki_submit",
                web::post().to(super::wikis::wiki_submit),
            )
            .route(
                "{id}/wiki_submit_again/{id2}",
                web::post().to(super::wikis::wiki_submit_again),
            )
            .route(
                "{id}/wiki_given_up/{id2}",
                web::post().to(super::wikis::wiki_given_up),
            )
            .route(
                "{id}/wiki_reject",
                web::post().to(super::wikis::wiki_reject),
            )
            .route(
                "{id}/wiki_accept",
                web::post().to(super::wikis::wiki_accept),
            )
            .route(
                "{id}/wiki_edit_start",
                web::post().to(super::wikis::wiki_edit_start),
            )
            .route(
                "{id}/wiki_create",
                web::post().to(super::wikis::wiki_create),
            )
            .route("{id}/wiki_edit", web::post().to(super::wikis::wiki_edit))
            .route(
                "{id}/wiki_edit_star",
                web::post().to(super::wikis::wiki_star),
            )
            .route(
                "{id}/wiki_delete",
                web::delete().to(super::wikis::wiki_delete),
            )
            .route("{id}/forum", web::post().to(project_forum_create))
            .service(
                web::scope("{id}")
                    .route(
                        "members",
                        web::get().to(super::teams::team_members_get_project),
                    )
                    .route(
                        "version",
                        web::get().to(super::versions::version_list),
                    )
                    .route(
                        "version/{slug}",
                        web::get().to(super::versions::version_project_get),
                    )
                    .route("dependencies", web::get().to(dependency_list))
                    .route(
                        "translation_links",
                        web::get().to(get_translation_links),
                    )
                    // 定价路由
                    .route(
                        "pricing",
                        web::get().to(super::project_pricing::get_pricing),
                    )
                    .route(
                        "pricing",
                        web::post().to(super::project_pricing::set_pricing),
                    )
                    .route(
                        "pricing",
                        web::patch().to(super::project_pricing::update_pricing),
                    )
                    .route(
                        "pricing/purchasers",
                        web::get().to(super::project_pricing::get_purchasers),
                    )
                    .route(
                        "pricing/purchasers/{user_id}",
                        web::delete()
                            .to(super::project_pricing::revoke_purchase),
                    ),
            ),
    );
}

#[derive(Deserialize, Validate)]
pub struct RandomProjects {
    #[validate(range(min = 1, max = 100))]
    pub count: u32,
}

pub async fn random_projects_get(
    web::Query(count): web::Query<RandomProjects>,
    pool: web::Data<PgPool>,
    redis: web::Data<RedisPool>,
) -> Result<HttpResponse, ApiError> {
    count.validate().map_err(|err| {
        ApiError::Validation(validation_errors_to_string(err, None))
    })?;

    // 使用更高效的随机查询方法
    // ID 是随机生成的（参见 generate_ids 宏），所以按 ID 排序等同于随机排序
    // 使用 OFFSET 随机跳过一些行，然后 LIMIT 获取指定数量
    let project_ids = sqlx::query!(
        "SELECT id FROM mods WHERE status = ANY($1)
        ORDER BY id
        LIMIT $2
        OFFSET GREATEST(ROUND(RANDOM() * (SELECT COUNT(*) FROM mods WHERE status = ANY($1)))::int8 - $2, 0)",
        &*crate::models::projects::ProjectStatus::iterator()
            .filter(|x| x.is_searchable())
            .map(|x| x.to_string())
            .collect::<Vec<String>>(),
        count.count as i64,
    )
    .fetch(&**pool)
    .map_ok(|m| db_ids::ProjectId(m.id))
    .try_collect::<Vec<_>>()
    .await?;

    let projects_data =
        db_models::Project::get_many_ids(&project_ids, &**pool, &redis)
            .await?
            .into_iter()
            .map(Project::from)
            .collect::<Vec<_>>();

    Ok(HttpResponse::Ok().json(projects_data))
}

#[derive(Serialize, Deserialize)]
pub struct ProjectIds {
    pub ids: String,
}

pub async fn projects_get(
    req: HttpRequest,
    web::Query(ids): web::Query<ProjectIds>,
    pool: web::Data<PgPool>,
    redis: web::Data<RedisPool>,
    session_queue: web::Data<AuthQueue>,
) -> Result<HttpResponse, ApiError> {
    let mut seen = HashSet::new();
    let ids = parse_limited_ids_json::<String>(&ids.ids)?
        .into_iter()
        .filter(|id| seen.insert(id.to_lowercase()))
        .collect::<Vec<_>>();
    let projects_data =
        db_models::Project::get_many(&ids, &**pool, &redis).await?;

    let user_option = get_optional_user_from_headers(
        &req,
        &**pool,
        &redis,
        &session_queue,
        Some(&[Scopes::PROJECT_READ]),
    )
    .await?;

    let mut projects =
        filter_visible_projects(projects_data, &user_option, &pool, false)
            .await?;

    // 批量设置用户购买状态
    apply_purchase_status_batch(&mut projects, &user_option, &pool, &redis)
        .await;

    Ok(HttpResponse::Ok().json(projects))
}

pub async fn project_get(
    req: HttpRequest,
    info: web::Path<(String,)>,
    pool: web::Data<PgPool>,
    redis: web::Data<RedisPool>,
    session_queue: web::Data<AuthQueue>,
) -> Result<HttpResponse, ApiError> {
    let string = info.into_inner().0;

    let project_data =
        db_models::Project::get(&string, &**pool, &redis).await?;
    let user_option = get_optional_user_from_headers(
        &req,
        &**pool,
        &redis,
        &session_queue,
        Some(&[Scopes::PROJECT_READ]),
    )
    .await?;

    if let Some(data) = project_data
        && is_visible_project(&data.inner, &user_option, &pool, false).await?
    {
        let mut project = Project::from(data);

        // 设置用户购买状态
        project.user_has_purchased = get_user_purchase_status(
            &user_option,
            project.id.into(),
            &pool,
            &redis,
        )
        .await;

        // 如果是付费项目，加载定价信息
        if project.is_paid
            && let Ok(Some(pricing)) =
                ProjectPricing::get(project.id.into(), &**pool).await
        {
            project.price = Some(pricing.price);
            project.validity_days = pricing.validity_days;
        }

        return Ok(HttpResponse::Ok().json(project));
    }
    Err(ApiError::NotFound)
}

#[derive(Serialize, Deserialize, Validate)]
pub struct EditProject {
    #[validate(
        length(min = 3, max = 64),
        custom(function = "crate::util::validate::validate_name")
    )]
    pub name: Option<String>,
    #[validate(length(min = 3, max = 256))]
    pub summary: Option<String>,
    #[validate(length(max = 65536))]
    pub description: Option<String>,
    #[validate(length(max = 3))]
    pub categories: Option<Vec<String>>,
    #[validate(length(max = 256))]
    pub additional_categories: Option<Vec<String>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "::serde_with::rust::double_option"
    )]
    #[validate(
        custom(function = "crate::util::validate::validate_url"),
        length(max = 2048)
    )]
    pub license_url: Option<Option<String>>,
    #[validate(custom(
        function = "crate::util::validate::validate_url_hashmap_optional_values"
    ))]
    // <名称, 链接> (留空链接表示删除)
    pub link_urls: Option<HashMap<String, Option<String>>>,
    pub license_id: Option<String>,
    #[validate(
        length(min = 3, max = 64),
        regex(path = *crate::util::validate::RE_URL_SAFE)
    )]
    pub slug: Option<String>,
    pub status: Option<ProjectStatus>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "::serde_with::rust::double_option"
    )]
    pub requested_status: Option<Option<ProjectStatus>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "::serde_with::rust::double_option"
    )]
    #[validate(length(max = 2000))]
    pub moderation_message: Option<Option<String>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "::serde_with::rust::double_option"
    )]
    #[validate(length(max = 65536))]
    pub moderation_message_body: Option<Option<String>>,
    pub monetization_status: Option<MonetizationStatus>,

    pub wiki_open: Option<bool>,

    #[validate(range(min = 0, max = 3))]
    pub issues_type: Option<i32>,

    /// 汉化追踪标记，仅管理员可设置，且仅限 bbsmc-2 组织下的项目
    pub translation_tracking: Option<bool>,

    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "::serde_with::rust::double_option"
    )]
    pub affiliate: Option<Option<EditProjectAffiliate>>,
}

#[derive(Serialize, Deserialize, Clone)]
pub struct EditProjectAffiliate {
    pub name: String,
    #[serde(default)]
    pub code: Option<String>,
    pub link: String,
}

#[allow(clippy::too_many_arguments)]
pub async fn project_edit(
    req: HttpRequest,
    info: web::Path<(String,)>,
    pool: web::Data<PgPool>,
    search_config: web::Data<SearchConfig>,
    new_project: web::Json<EditProject>,
    redis: web::Data<RedisPool>,
    session_queue: web::Data<AuthQueue>,
    moderation_queue: web::Data<AutomatedModerationQueue>,
) -> Result<HttpResponse, ApiError> {
    let user = get_user_from_headers(
        &req,
        &**pool,
        &redis,
        &session_queue,
        Some(&[Scopes::PROJECT_WRITE]),
    )
    .await?
    .1;

    // 检查用户是否被资源类封禁
    check_resource_ban(&user, &pool).await?;

    new_project.validate().map_err(|err| {
        ApiError::Validation(validation_errors_to_string(err, None))
    })?;

    let string = info.into_inner().0;
    let result = db_models::Project::get(&string, &**pool, &redis).await?;
    if let Some(project_item) = result {
        let id = project_item.inner.id;

        let (team_member, organization_team_member) =
            db_models::TeamMember::get_for_project_permissions(
                &project_item.inner,
                user.id.into(),
                &**pool,
            )
            .await?;

        let permissions = ProjectPermissions::get_permissions_by_role(
            &user.role,
            &team_member,
            &organization_team_member,
        );

        if let Some(perms) = permissions {
            let mut transaction = pool.begin().await?;

            // BBSMC 上游修复 97e4d8e13: 记录需要从搜索索引中删除的版本
            let mut versions_to_remove: Option<
                Vec<crate::models::ids::VersionId>,
            > = None;

            if let Some(name) = &new_project.name {
                if !perms.contains(ProjectPermissions::EDIT_DETAILS) {
                    return Err(ApiError::CustomAuthentication(
                        "您没有权限编辑此项目的名称！".to_string(),
                    ));
                }
                let _risk = crate::util::risk::check_text_risk(
                    name,
                    &user.username,
                    &format!(
                        "/project/{}",
                        project_item.inner.slug.clone().unwrap_or_default()
                    ),
                    "项目名称",
                    &redis,
                )
                .await?;
                // if !risk {
                //     return Err(ApiError::InvalidInput(
                //         "项目名称包含敏感词，已被记录该次提交，请勿在本网站使用涉及敏感词的项目名称".to_string(),
                //     ));
                // }

                sqlx::query!(
                    "
                    UPDATE mods
                    SET name = $1
                    WHERE (id = $2)
                    ",
                    name.trim(),
                    id as db_ids::ProjectId,
                )
                .execute(&mut *transaction)
                .await?;
            }

            if let Some(wiki_open) = &new_project.wiki_open {
                if !perms.contains(ProjectPermissions::EDIT_DETAILS) {
                    return Err(ApiError::CustomAuthentication(
                        "您没有权限编辑此项目的 Wiki 开放设置!".to_string(),
                    ));
                }

                sqlx::query!(
                    "
                    UPDATE mods
                    SET wiki_open = $1
                    WHERE (id = $2)
                    ",
                    wiki_open,
                    id as db_ids::ProjectId,
                )
                .execute(&mut *transaction)
                .await?;
            }

            if let Some(summary) = &new_project.summary {
                if !perms.contains(ProjectPermissions::EDIT_DETAILS) {
                    return Err(ApiError::CustomAuthentication(
                        "您没有权限编辑此项目的摘要!".to_string(),
                    ));
                }

                let _risk = crate::util::risk::check_text_risk(
                    summary,
                    &user.username,
                    &format!(
                        "/project/{}",
                        project_item.inner.slug.clone().unwrap_or_default()
                    ),
                    "项目摘要",
                    &redis,
                )
                .await?;
                // if !risk {
                //     return Err(ApiError::InvalidInput(
                //         "项目摘要包含敏感词，已被记录该次提交，请勿在本网站使用涉及敏感词的项目摘要".to_string(),
                //     ));
                // }

                sqlx::query!(
                    "
                    UPDATE mods
                    SET summary = $1
                    WHERE (id = $2)
                    ",
                    summary,
                    id as db_ids::ProjectId,
                )
                .execute(&mut *transaction)
                .await?;
            }

            if let Some(status) = &new_project.status {
                if !perms.contains(ProjectPermissions::EDIT_DETAILS) {
                    return Err(ApiError::CustomAuthentication(
                        "您没有权限编辑此项目的状态!".to_string(),
                    ));
                }

                if !(user.role.is_mod()
                    || !project_item.inner.status.is_approved()
                        && status == &ProjectStatus::Processing
                    || project_item.inner.status.is_approved()
                        && status.can_be_requested())
                {
                    return Err(ApiError::CustomAuthentication(
                        "您没有权限设置此状态!".to_string(),
                    ));
                }

                if status == &ProjectStatus::Processing {
                    if project_item.versions.is_empty() {
                        return Err(ApiError::InvalidInput(String::from(
                            "项目提交审核时没有初始版本",
                        )));
                    }

                    sqlx::query!(
                        "
                        UPDATE mods
                        SET moderation_message = NULL, moderation_message_body = NULL, queued = NOW()
                        WHERE (id = $1)
                        ",
                        id as db_ids::ProjectId,
                    )
                    .execute(&mut *transaction)
                    .await?;

                    moderation_queue
                        .projects
                        .insert(project_item.inner.id.into());
                }

                if status.is_approved()
                    && !project_item.inner.status.is_approved()
                {
                    sqlx::query!(
                        "
                        UPDATE mods
                        SET approved = NOW()
                        WHERE id = $1 AND approved IS NULL
                        ",
                        id as db_ids::ProjectId,
                    )
                    .execute(&mut *transaction)
                    .await?;
                }
                if status.is_searchable()
                    && !project_item.inner.webhook_sent
                    && let Ok(webhook_url) =
                        dotenvy::var("PUBLIC_DISCORD_WEBHOOK")
                {
                    crate::util::webhook::send_discord_webhook(
                        project_item.inner.id.into(),
                        &pool,
                        &redis,
                        webhook_url,
                        None,
                    )
                    .await
                    .ok();

                    sqlx::query!(
                        "
                            UPDATE mods
                            SET webhook_sent = TRUE
                            WHERE id = $1
                            ",
                        id as db_ids::ProjectId,
                    )
                    .execute(&mut *transaction)
                    .await?;
                }

                // 项目审核通过变为可搜索时，通知 Bing IndexNow（含子页面+所有版本）
                if status.is_searchable()
                    && !project_item.inner.status.is_searchable()
                    && let (Some(slug), Some(project_type)) = (
                        &project_item.inner.slug,
                        project_item.project_types.first(),
                    )
                {
                    let version_numbers: Vec<String> = sqlx::query_scalar!(
                        "SELECT version_number FROM versions WHERE mod_id = $1",
                        id as db_ids::ProjectId,
                    )
                    .fetch_all(&**pool)
                    .await
                    .unwrap_or_default();

                    crate::util::indexnow::notify_project_with_versions(
                        project_type,
                        slug,
                        &version_numbers,
                    );
                }

                if user.role.is_mod()
                    && let Ok(webhook_url) =
                        dotenvy::var("MODERATION_SLACK_WEBHOOK")
                {
                    crate::util::webhook::send_slack_webhook(
                            project_item.inner.id.into(),
                            &pool,
                            &redis,
                            webhook_url,
                            Some(
                                format!(
                                    "*<{}/user/{}|{}>* 将项目状态从 *{}* 更改为 *{}*",
                                    dotenvy::var("SITE_URL")?,
                                    user.username,
                                    user.username,
                                    &project_item.inner.status.as_friendly_str(),
                                    status.as_friendly_str(),
                                )
                                .to_string(),
                            ),
                        )
                        .await
                        .ok();
                }

                if team_member.map(|x| !x.accepted).unwrap_or(true) {
                    let notified_members = sqlx::query!(
                        "
                        SELECT tm.user_id id
                        FROM team_members tm
                        WHERE tm.team_id = $1 AND tm.accepted
                        ",
                        project_item.inner.team_id as db_ids::TeamId
                    )
                    .fetch(&mut *transaction)
                    .map_ok(|c| db_models::UserId(c.id))
                    .try_collect::<Vec<_>>()
                    .await?;

                    NotificationBuilder {
                        body: NotificationBody::StatusChange {
                            project_id: project_item.inner.id.into(),
                            old_status: project_item.inner.status,
                            new_status: *status,
                        },
                    }
                    .insert_many(notified_members, &mut transaction, &redis)
                    .await?;
                }

                ThreadMessageBuilder {
                    author_id: Some(user.id.into()),
                    body: MessageBody::StatusChange {
                        new_status: *status,
                        old_status: project_item.inner.status,
                    },
                    thread_id: project_item.thread_id,
                    hide_identity: user.role.is_mod(),
                }
                .insert(&mut transaction)
                .await?;

                sqlx::query!(
                    "
                    UPDATE mods
                    SET status = $1
                    WHERE (id = $2)
                    ",
                    status.as_str(),
                    id as db_ids::ProjectId,
                )
                .execute(&mut *transaction)
                .await?;

                // 如果这是个汉化包项目且状态发生变化，清除所有目标版本的缓存
                // 获取该项目的所有版本
                let version_ids = sqlx::query!(
                    "
                    SELECT id FROM versions WHERE mod_id = $1
                    ",
                    id as db_ids::ProjectId,
                )
                .fetch_all(&mut *transaction)
                .await?;

                // 获取所有版本链接的目标版本
                for version_id in version_ids {
                    let version_links = sqlx::query!(
                        "
                        SELECT joining_version_id FROM version_link_version WHERE version_id = $1
                        ",
                        db_ids::VersionId(version_id.id).0,
                    )
                    .fetch_all(&mut *transaction)
                    .await?;

                    // 清除所有目标版本的缓存
                    for link in version_links {
                        let target_version_id =
                            db_ids::VersionId(link.joining_version_id);
                        if let Some(target_version) = db_models::Version::get(
                            target_version_id,
                            &mut *transaction,
                            &redis,
                        )
                        .await?
                        {
                            db_models::Version::clear_cache(
                                &target_version,
                                &redis,
                            )
                            .await?;
                        }
                    }
                }

                // BBSMC 上游修复 97e4d8e13: 记录需要从搜索索引中删除的版本
                // 将实际删除操作移到 transaction.commit() 之后
                if project_item.inner.status.is_searchable()
                    && !status.is_searchable()
                {
                    versions_to_remove = Some(
                        project_item
                            .versions
                            .iter()
                            .map(|x| (*x).into())
                            .collect::<Vec<_>>(),
                    );

                    // 项目从可搜索变为不可搜索（隐藏/删除），通知 Bing IndexNow 以加速下架
                    if let (Some(slug), Some(project_type)) = (
                        &project_item.inner.slug,
                        project_item.project_types.first(),
                    ) {
                        crate::util::indexnow::notify_project(
                            project_type,
                            slug,
                        );
                    }
                }
            }

            if let Some(requested_status) = &new_project.requested_status {
                if !perms.contains(ProjectPermissions::EDIT_DETAILS) {
                    return Err(ApiError::CustomAuthentication(
                        "您没有权限编辑此项目的请求状态!".to_string(),
                    ));
                }

                if !requested_status
                    .map(|x| x.can_be_requested())
                    .unwrap_or(true)
                {
                    return Err(ApiError::InvalidInput(String::from(
                        "指定的状态无法请求!",
                    )));
                }

                sqlx::query!(
                    "
                    UPDATE mods
                    SET requested_status = $1
                    WHERE (id = $2)
                    ",
                    requested_status.map(|x| x.as_str()),
                    id as db_ids::ProjectId,
                )
                .execute(&mut *transaction)
                .await?;

                // 如果这是个汉化包项目且请求状态发生变化，清除所有目标版本的缓存
                // 获取该项目的所有版本
                let version_ids = sqlx::query!(
                    "
                    SELECT id FROM versions WHERE mod_id = $1
                    ",
                    id as db_ids::ProjectId,
                )
                .fetch_all(&mut *transaction)
                .await?;

                // 获取所有版本链接的目标版本
                for version_id in version_ids {
                    let version_links = sqlx::query!(
                        "
                        SELECT joining_version_id FROM version_link_version WHERE version_id = $1
                        ",
                        db_ids::VersionId(version_id.id).0,
                    )
                    .fetch_all(&mut *transaction)
                    .await?;

                    // 清除所有目标版本的缓存
                    for link in version_links {
                        let target_version_id =
                            db_ids::VersionId(link.joining_version_id);
                        if let Some(target_version) = db_models::Version::get(
                            target_version_id,
                            &mut *transaction,
                            &redis,
                        )
                        .await?
                        {
                            db_models::Version::clear_cache(
                                &target_version,
                                &redis,
                            )
                            .await?;
                        }
                    }
                }
            }

            if perms.contains(ProjectPermissions::EDIT_DETAILS) {
                if new_project.categories.is_some() {
                    sqlx::query!(
                        "
                        DELETE FROM mods_categories
                        WHERE joining_mod_id = $1 AND is_additional = FALSE
                        ",
                        id as db_ids::ProjectId,
                    )
                    .execute(&mut *transaction)
                    .await?;
                }

                if new_project.additional_categories.is_some() {
                    sqlx::query!(
                        "
                        DELETE FROM mods_categories
                        WHERE joining_mod_id = $1 AND is_additional = TRUE
                        ",
                        id as db_ids::ProjectId,
                    )
                    .execute(&mut *transaction)
                    .await?;
                }
            }

            if let Some(categories) = &new_project.categories {
                edit_project_categories(
                    categories,
                    &perms,
                    id as db_ids::ProjectId,
                    false,
                    &mut transaction,
                )
                .await?;
            }

            if let Some(categories) = &new_project.additional_categories {
                edit_project_categories(
                    categories,
                    &perms,
                    id as db_ids::ProjectId,
                    true,
                    &mut transaction,
                )
                .await?;
            }

            if let Some(license_url) = &new_project.license_url {
                if !perms.contains(ProjectPermissions::EDIT_DETAILS) {
                    return Err(ApiError::CustomAuthentication(
                        "您没有权限编辑此项目的许可证 URL!".to_string(),
                    ));
                }

                sqlx::query!(
                    "
                    UPDATE mods
                    SET license_url = $1
                    WHERE (id = $2)
                    ",
                    license_url.as_deref(),
                    id as db_ids::ProjectId,
                )
                .execute(&mut *transaction)
                .await?;
            }

            if let Some(slug) = &new_project.slug {
                if !perms.contains(ProjectPermissions::EDIT_DETAILS) {
                    return Err(ApiError::CustomAuthentication(
                        "您没有权限编辑此项目的自定义链接!".to_string(),
                    ));
                }

                // BBSMC 上游提交 79c263301: 使用 DBProject::get 检查 slug 是否与现有项目 ID 冲突
                let existing = db_models::Project::get(
                    &slug.to_lowercase(),
                    &mut *transaction,
                    &redis,
                )
                .await?;
                if existing.is_some() {
                    return Err(ApiError::InvalidInput(
                        "自定义链接（slug）与另一个项目的 ID 冲突!".to_string(),
                    ));
                }

                // 确保新 slug 与旧 slug 不同
                // 我们能够在这里解包，因为 slug 总是被设置的
                if !slug.eq(&project_item
                    .inner
                    .slug
                    .clone()
                    .unwrap_or_default())
                {
                    // BBSMC 上游提交 79c263301: 添加 text_id_lower 检查
                    let results = sqlx::query!(
                        "
                        SELECT EXISTS(
                            SELECT 1 FROM mods
                            WHERE
                                slug = LOWER($1)
                                OR text_id_lower = LOWER($1)
                        )
                        ",
                        slug
                    )
                    .fetch_one(&mut *transaction)
                    .await?;

                    if results.exists.unwrap_or(true) {
                        return Err(ApiError::InvalidInput(
                            "自定义链接（slug）与另一个项目的链接或 ID 冲突!"
                                .to_string(),
                        ));
                    }
                }

                sqlx::query!(
                    "
                    UPDATE mods
                    SET slug = LOWER($1)
                    WHERE (id = $2)
                    ",
                    Some(slug),
                    id as db_ids::ProjectId,
                )
                .execute(&mut *transaction)
                .await?;
            }

            if let Some(license) = &new_project.license_id {
                if !perms.contains(ProjectPermissions::EDIT_DETAILS) {
                    return Err(ApiError::CustomAuthentication(
                        "您没有权限编辑此项目的许可证!".to_string(),
                    ));
                }

                let mut license = license.clone();

                if license.to_lowercase() == "arr" {
                    license = models::projects::DEFAULT_LICENSE_ID.to_string();
                }

                spdx::Expression::parse(&license).map_err(|err| {
                    ApiError::InvalidInput(format!(
                        "SPDX 许可证标识符无效: {err}"
                    ))
                })?;

                sqlx::query!(
                    "
                    UPDATE mods
                    SET license = $1
                    WHERE (id = $2)
                    ",
                    license,
                    id as db_ids::ProjectId,
                )
                .execute(&mut *transaction)
                .await?;
            }
            if let Some(links) = &new_project.link_urls
                && !links.is_empty()
            {
                if !perms.contains(ProjectPermissions::EDIT_DETAILS) {
                    return Err(ApiError::CustomAuthentication(
                        "您没有权限编辑此项目的链接!".to_string(),
                    ));
                }

                let ids_to_delete =
                    links.keys().cloned().collect::<Vec<String>>();
                // 从 hashmap 中删除所有链接- 要么将被删除，要么将被替换
                sqlx::query!(
                    "
                        DELETE FROM mods_links
                        WHERE joining_mod_id = $1 AND joining_platform_id IN (
                            SELECT id FROM link_platforms WHERE name = ANY($2)
                        )
                        ",
                    id as db_ids::ProjectId,
                    &ids_to_delete
                )
                .execute(&mut *transaction)
                .await?;

                for (platform, url) in links {
                    if let Some(url) = url {
                        let platform_id =
                            db_models::categories::LinkPlatform::get_id(
                                platform,
                                &mut *transaction,
                            )
                            .await?
                            .ok_or_else(|| {
                                ApiError::InvalidInput(format!(
                                    "平台 {} 不存在!",
                                    platform.clone()
                                ))
                            })?;
                        sqlx::query!(
                                "
                                INSERT INTO mods_links (joining_mod_id, joining_platform_id, url)
                                VALUES ($1, $2, $3)
                                ",
                                id as db_ids::ProjectId,
                                platform_id as db_ids::LinkPlatformId,
                                url
                            )
                            .execute(&mut *transaction)
                            .await?;
                    }
                }
            }
            if let Some(moderation_message) = &new_project.moderation_message {
                if !user.role.is_mod()
                    && (!project_item.inner.status.is_approved()
                        || moderation_message.is_some())
                {
                    return Err(ApiError::CustomAuthentication(
                        "您没有权限编辑此项目的审核消息!".to_string(),
                    ));
                }

                sqlx::query!(
                    "
                    UPDATE mods
                    SET moderation_message = $1
                    WHERE (id = $2)
                    ",
                    moderation_message.as_deref(),
                    id as db_ids::ProjectId,
                )
                .execute(&mut *transaction)
                .await?;
            }

            if let Some(moderation_message_body) =
                &new_project.moderation_message_body
            {
                if !user.role.is_mod()
                    && (!project_item.inner.status.is_approved()
                        || moderation_message_body.is_some())
                {
                    return Err(ApiError::CustomAuthentication(
                        "您没有权限编辑此项目的审核消息!".to_string(),
                    ));
                }

                sqlx::query!(
                    "
                    UPDATE mods
                    SET moderation_message_body = $1
                    WHERE (id = $2)
                    ",
                    moderation_message_body.as_deref(),
                    id as db_ids::ProjectId,
                )
                .execute(&mut *transaction)
                .await?;
            }

            if let Some(description) = &new_project.description {
                if !perms.contains(ProjectPermissions::EDIT_BODY) {
                    return Err(ApiError::CustomAuthentication(
                        "您没有权限编辑此项目的描述!".to_string(),
                    ));
                }
                let _risk = crate::util::risk::check_text_risk(
                    description,
                    &user.username,
                    &format!(
                        "/project/{}",
                        project_item.inner.slug.clone().unwrap_or_default()
                    ),
                    "项目描述",
                    &redis,
                )
                .await?;
                // if !risk {
                //     return Err(ApiError::InvalidInput(
                //         "项目描述包含敏感词，已被记录该次提交，请勿在本网站使用涉及敏感词的项目描述".to_string(),
                //     ));
                // }

                sqlx::query!(
                    "
                    UPDATE mods
                    SET description = $1
                    WHERE (id = $2)
                    ",
                    description,
                    id as db_ids::ProjectId,
                )
                .execute(&mut *transaction)
                .await?;
            }

            if let Some(monetization_status) = &new_project.monetization_status
            {
                if !perms.contains(ProjectPermissions::EDIT_DETAILS) {
                    return Err(ApiError::CustomAuthentication(
                        "您没有权限编辑此项目的盈利状态!".to_string(),
                    ));
                }

                if (*monetization_status
                    == MonetizationStatus::ForceDemonetized
                    || project_item.inner.monetization_status
                        == MonetizationStatus::ForceDemonetized)
                    && !user.role.is_mod()
                {
                    return Err(ApiError::CustomAuthentication(
                        "您没有权限编辑此项目的强制取消盈利状态!".to_string(),
                    ));
                }

                sqlx::query!(
                    "
                    UPDATE mods
                    SET monetization_status = $1
                    WHERE (id = $2)
                    ",
                    monetization_status.as_str(),
                    id as db_ids::ProjectId,
                )
                .execute(&mut *transaction)
                .await?;
            }

            if let Some(issues_type) = &new_project.issues_type {
                if !perms.contains(ProjectPermissions::EDIT_DETAILS) {
                    return Err(ApiError::CustomAuthentication(
                        "您没有权限编辑此项目的问题反馈类型!".to_string(),
                    ));
                }
                sqlx::query!(
                    "
                    UPDATE mods
                    SET issues_type = $1
                    WHERE (id = $2)
                    ",
                    *issues_type,
                    id as db_ids::ProjectId,
                )
                .execute(&mut *transaction)
                .await?;
            }

            // 汉化追踪设置（仅管理员可操作，仅 bbsmc 组织项目）
            if let Some(translation_tracking) =
                &new_project.translation_tracking
            {
                // 权限检查：只有管理员可以设置
                if !user.role.is_mod() {
                    return Err(ApiError::CustomAuthentication(
                        "只有管理员可以设置汉化追踪标记!".to_string(),
                    ));
                }

                // 组织检查：只允许 bbsmc 组织下的项目
                // 允许的组织 ID 列表
                const ALLOWED_ORG_IDS: &[&str] = &["87ze5gIz", "6FNyvmc5"];

                let is_allowed_org = if let Some(org_id) =
                    project_item.inner.organization_id
                {
                    let org_id_str = crate::models::ids::base62_impl::to_base62(
                        org_id.0 as u64,
                    );
                    ALLOWED_ORG_IDS.contains(&org_id_str.as_str())
                } else {
                    false
                };

                if !is_allowed_org {
                    return Err(ApiError::InvalidInput(
                        "汉化追踪只能为 bbsmc 组织下的项目开启!".to_string(),
                    ));
                }

                sqlx::query!(
                    "
                    UPDATE mods
                    SET translation_tracking = $1
                    WHERE (id = $2)
                    ",
                    *translation_tracking,
                    id as db_ids::ProjectId,
                )
                .execute(&mut *transaction)
                .await?;
            }

            if let Some(affiliate) = &new_project.affiliate {
                if !user.role.is_admin() {
                    return Err(ApiError::CustomAuthentication(
                        "只有管理员可以设置联机合作方!".to_string(),
                    ));
                }

                match affiliate {
                    Some(affiliate) => {
                        let name = crate::util::validate::validate_text_len(
                            &affiliate.name,
                            "合作方名称",
                            1,
                            128,
                        )?;
                        let code = crate::util::validate::validate_text_len(
                            affiliate.code.as_deref().unwrap_or(""),
                            "优惠码",
                            0,
                            64,
                        )?;
                        let link = crate::util::validate::validate_site_link(
                            &affiliate.link,
                            "购买链接",
                            false,
                        )?;

                        sqlx::query!(
                            "
                            INSERT INTO mods_affiliates (mod_id, name, code, link, updated_by)
                            VALUES ($1, $2, $3, $4, $5)
                            ON CONFLICT (mod_id) DO UPDATE
                            SET name = EXCLUDED.name, code = EXCLUDED.code, link = EXCLUDED.link,
                                updated_by = EXCLUDED.updated_by, updated_at = NOW()
                            ",
                            id as db_ids::ProjectId,
                            name,
                            code,
                            link,
                            db_ids::UserId::from(user.id).0,
                        )
                        .execute(&mut *transaction)
                        .await?;
                    }
                    None => {
                        sqlx::query!(
                            "
                            DELETE FROM mods_affiliates
                            WHERE mod_id = $1
                            ",
                            id as db_ids::ProjectId,
                        )
                        .execute(&mut *transaction)
                        .await?;
                    }
                }
            }

            // 检查新的描述和正文中是否仍引用了关联图片
            // 如果图片不再被描述或正文引用，则删除它们
            let checkable_strings: Vec<&str> =
                vec![&new_project.description, &new_project.summary]
                    .into_iter()
                    .filter_map(|x| x.as_ref().map(|y| y.as_str()))
                    .collect();

            let context = ImageContext::Project {
                project_id: Some(id.into()),
            };

            img::delete_unused_images(
                context,
                checkable_strings,
                &mut transaction,
                &redis,
            )
            .await?;

            transaction.commit().await?;

            // 项目状态变更时清除待处理计数缓存
            if new_project.status.is_some() {
                crate::routes::internal::moderation::clear_pending_counts_cache(&redis).await;
            }

            // 判断编辑后的最终状态是否可搜索
            let final_status = new_project
                .status
                .as_ref()
                .unwrap_or(&project_item.inner.status);
            let indexnow_slug = project_item.inner.slug.clone();
            let indexnow_project_type =
                project_item.project_types.first().cloned();
            db_models::Project::clear_cache(
                project_item.inner.id,
                project_item.inner.slug,
                None,
                &redis,
            )
            .await?;

            // BBSMC 上游修复 97e4d8e13: 确保版本在路由执行结束前从搜索索引中删除
            // 在事务提交和缓存清理后再删除搜索索引，确保任务完成后再返回响应
            // 上游修复思路 345ada27c: 事务已提交，搜索索引删除失败只记录日志，
            // 不再因 Meilisearch 超时把已成功的请求变成 500；每小时的全量重建兜底。
            if let Some(versions) = versions_to_remove
                && let Err(e) =
                    remove_documents(&versions, &search_config).await
            {
                log::error!(
                    "从搜索索引删除版本失败 versions={versions:?}: {e:?}"
                );
            }

            // 仅在项目可搜索状态下通知 Bing IndexNow（内容编辑）
            // 排除已在状态变更中通知过的情况（searchable <-> non-searchable 转换）
            let status_already_notified =
                new_project.status.as_ref().is_some_and(|s| {
                    s.is_searchable()
                        != project_item.inner.status.is_searchable()
                });
            if final_status.is_searchable()
                && !status_already_notified
                && let (Some(slug), Some(project_type)) =
                    (&indexnow_slug, &indexnow_project_type)
            {
                crate::util::indexnow::notify_project(project_type, slug);
            }

            Ok(HttpResponse::NoContent().body(""))
        } else {
            Err(ApiError::CustomAuthentication(
                "您没有权限编辑此项目!".to_string(),
            ))
        }
    } else {
        Err(ApiError::NotFound)
    }
}

pub async fn edit_project_categories(
    categories: &Vec<String>,
    perms: &ProjectPermissions,
    project_id: db_ids::ProjectId,
    additional: bool,
    transaction: &mut sqlx::Transaction<'_, sqlx::Postgres>,
) -> Result<(), ApiError> {
    if !perms.contains(ProjectPermissions::EDIT_DETAILS) {
        let additional_str = if additional { "附加 " } else { "" };
        return Err(ApiError::CustomAuthentication(format!(
            "您没有权限编辑此项目的 {additional_str}类别!",
        )));
    }

    let mut mod_categories = Vec::new();
    for category in categories {
        let category_ids = db_models::categories::Category::get_ids(
            category,
            &mut **transaction,
        )
        .await?;
        // TODO: 我们应该过滤掉与任何版本的项目类型不匹配的类别
        // ie: 如果 mod 和 modpack 共享一个名称，则只有 modpack 应该存在，如果它只有 modpack 作为版本

        let mcategories = category_ids
            .values()
            .map(|x| ModCategory::new(project_id, *x, additional))
            .collect::<Vec<_>>();
        mod_categories.extend(mcategories);
    }
    ModCategory::insert_many(mod_categories, &mut *transaction).await?;

    Ok(())
}

// TODO: 如果我们要匹配 v3 Projects 结构到 v3 Search Result 结构，否则删除
// #[derive(Serialize, Deserialize)]
// pub struct ReturnSearchResults {
//     pub hits: Vec<Project>,
//     pub page: usize,
//     pub hits_per_page: usize,
//     pub total_hits: usize,
// }

pub async fn project_search(
    web::Query(info): web::Query<SearchRequest>,
    config: web::Data<SearchConfig>,
) -> Result<HttpResponse, SearchError> {
    let results = search_for_project(&info, &config).await?;

    // TODO: 添加此内容
    // let results = ReturnSearchResults {
    //     hits: results
    //         .hits
    //         .into_iter()
    //         .filter_map(Project::from_search)
    //         .collect::<Vec<_>>(),
    //     page: results.page,
    //     hits_per_page: results.hits_per_page,
    //     total_hits: results.total_hits,
    // };

    Ok(HttpResponse::Ok().json(results))
}

// 检查项目 ID 或 slug 的有效性
pub async fn project_get_check(
    info: web::Path<(String,)>,
    pool: web::Data<PgPool>,
    redis: web::Data<RedisPool>,
) -> Result<HttpResponse, ApiError> {
    let slug = info.into_inner().0;

    let project_data = db_models::Project::get(&slug, &**pool, &redis).await?;

    if let Some(project) = project_data {
        Ok(HttpResponse::Ok().json(json! ({
            "id": models::ids::ProjectId::from(project.inner.id)
        })))
    } else {
        Err(ApiError::NotFound)
    }
}

#[derive(Serialize, Deserialize)]
pub struct DependencyInfo {
    pub projects: Vec<Project>,
    pub versions: Vec<models::projects::Version>,
}

pub async fn dependency_list(
    req: HttpRequest,
    info: web::Path<(String,)>,
    pool: web::Data<PgPool>,
    redis: web::Data<RedisPool>,
    session_queue: web::Data<AuthQueue>,
) -> Result<HttpResponse, ApiError> {
    let string = info.into_inner().0;

    let result = db_models::Project::get(&string, &**pool, &redis).await?;

    let user_option = get_optional_user_from_headers(
        &req,
        &**pool,
        &redis,
        &session_queue,
        Some(&[Scopes::PROJECT_READ]),
    )
    .await?;

    if let Some(project) = result {
        if !is_visible_project(&project.inner, &user_option, &pool, false)
            .await?
        {
            return Err(ApiError::NotFound);
        }

        let dependencies = database::Project::get_dependencies(
            project.inner.id,
            &**pool,
            &redis,
        )
        .await?;
        let project_ids = dependencies
            .iter()
            .filter_map(|x| {
                if x.0.is_none() {
                    if let Some(mod_dependency_id) = x.2 {
                        Some(mod_dependency_id)
                    } else {
                        x.1
                    }
                } else {
                    x.1
                }
            })
            .unique()
            .collect::<Vec<_>>();

        let dep_version_ids = dependencies
            .iter()
            .filter_map(|x| x.0)
            .unique()
            .collect::<Vec<db_models::VersionId>>();
        let (projects_result, versions_result) = futures::future::try_join(
            database::Project::get_many_ids(&project_ids, &**pool, &redis),
            database::Version::get_many(&dep_version_ids, &**pool, &redis),
        )
        .await?;

        let mut projects = filter_visible_projects(
            projects_result,
            &user_option,
            &pool,
            false,
        )
        .await?;
        let mut versions = filter_visible_versions(
            versions_result,
            &user_option,
            &pool,
            &redis,
        )
        .await?;

        projects.sort_by(|a, b| b.published.cmp(&a.published));
        projects.dedup_by(|a, b| a.id == b.id);

        versions.sort_by(|a, b| b.date_published.cmp(&a.date_published));
        versions.dedup_by(|a, b| a.id == b.id);

        Ok(HttpResponse::Ok().json(DependencyInfo { projects, versions }))
    } else {
        Err(ApiError::NotFound)
    }
}

#[derive(derive_new::new)]
pub struct CategoryChanges<'a> {
    pub categories: &'a Option<Vec<String>>,
    pub add_categories: &'a Option<Vec<String>>,
    pub remove_categories: &'a Option<Vec<String>>,
}

#[derive(Deserialize, Validate)]
pub struct BulkEditProject {
    #[validate(length(max = 3))]
    pub categories: Option<Vec<String>>,
    #[validate(length(max = 3))]
    pub add_categories: Option<Vec<String>>,
    pub remove_categories: Option<Vec<String>>,

    #[validate(length(max = 256))]
    pub additional_categories: Option<Vec<String>>,
    #[validate(length(max = 3))]
    pub add_additional_categories: Option<Vec<String>>,
    pub remove_additional_categories: Option<Vec<String>>,

    #[validate(custom(
        function = " crate::util::validate::validate_url_hashmap_optional_values"
    ))]
    pub link_urls: Option<HashMap<String, Option<String>>>,
}

pub async fn projects_edit(
    req: HttpRequest,
    web::Query(ids): web::Query<ProjectIds>,
    pool: web::Data<PgPool>,
    bulk_edit_project: web::Json<BulkEditProject>,
    redis: web::Data<RedisPool>,
    session_queue: web::Data<AuthQueue>,
) -> Result<HttpResponse, ApiError> {
    let user = get_user_from_headers(
        &req,
        &**pool,
        &redis,
        &session_queue,
        Some(&[Scopes::PROJECT_WRITE]),
    )
    .await?
    .1;

    bulk_edit_project.validate().map_err(|err| {
        ApiError::Validation(validation_errors_to_string(err, None))
    })?;

    let project_ids: Vec<db_ids::ProjectId> =
        parse_limited_ids_json::<ProjectId>(&ids.ids)?
            .into_iter()
            .map(|x| x.into())
            .collect();

    let projects_data =
        db_models::Project::get_many_ids(&project_ids, &**pool, &redis).await?;

    if let Some(id) = project_ids
        .iter()
        .find(|x| !projects_data.iter().any(|y| x == &&y.inner.id))
    {
        return Err(ApiError::InvalidInput(format!(
            "项目 {} 未找到",
            ProjectId(id.0 as u64)
        )));
    }

    let team_ids = projects_data
        .iter()
        .map(|x| x.inner.team_id)
        .collect::<Vec<db_models::TeamId>>();
    let team_members = db_models::TeamMember::get_from_team_full_many(
        &team_ids, &**pool, &redis,
    )
    .await?;

    let organization_ids = projects_data
        .iter()
        .filter_map(|x| x.inner.organization_id)
        .collect::<Vec<db_models::OrganizationId>>();
    let organizations = db_models::Organization::get_many_ids(
        &organization_ids,
        &**pool,
        &redis,
    )
    .await?;

    let organization_team_ids = organizations
        .iter()
        .map(|x| x.team_id)
        .collect::<Vec<db_models::TeamId>>();
    let organization_team_members =
        db_models::TeamMember::get_from_team_full_many(
            &organization_team_ids,
            &**pool,
            &redis,
        )
        .await?;

    let categories =
        db_models::categories::Category::list(&**pool, &redis).await?;
    let link_platforms =
        db_models::categories::LinkPlatform::list(&**pool, &redis).await?;

    let mut transaction = pool.begin().await?;

    for project in projects_data {
        if !user.role.is_mod() {
            let team_member = team_members.iter().find(|x| {
                x.team_id == project.inner.team_id
                    && x.user_id == user.id.into()
            });

            let organization = project
                .inner
                .organization_id
                .and_then(|oid| organizations.iter().find(|x| x.id == oid));

            let organization_team_member =
                if let Some(organization) = organization {
                    organization_team_members.iter().find(|x| {
                        x.team_id == organization.team_id
                            && x.user_id == user.id.into()
                    })
                } else {
                    None
                };

            let permissions = ProjectPermissions::get_permissions_by_role(
                &user.role,
                &team_member.cloned(),
                &organization_team_member.cloned(),
            )
            .unwrap_or_default();

            if team_member.is_some() {
                if !permissions.contains(ProjectPermissions::EDIT_DETAILS) {
                    return Err(ApiError::CustomAuthentication(format!(
                        "您没有权限批量编辑项目 {}!",
                        project.inner.name
                    )));
                }
            } else if project.inner.status.is_hidden() {
                return Err(ApiError::InvalidInput(format!(
                    "项目 {} 未找到",
                    ProjectId(project.inner.id.0 as u64)
                )));
            } else {
                return Err(ApiError::CustomAuthentication(format!(
                    "您不是项目 {} 的成员!",
                    project.inner.name
                )));
            };
        }

        bulk_edit_project_categories(
            &categories,
            &project.categories,
            project.inner.id as db_ids::ProjectId,
            CategoryChanges::new(
                &bulk_edit_project.categories,
                &bulk_edit_project.add_categories,
                &bulk_edit_project.remove_categories,
            ),
            3,
            false,
            &mut transaction,
        )
        .await?;

        bulk_edit_project_categories(
            &categories,
            &project.additional_categories,
            project.inner.id as db_ids::ProjectId,
            CategoryChanges::new(
                &bulk_edit_project.additional_categories,
                &bulk_edit_project.add_additional_categories,
                &bulk_edit_project.remove_additional_categories,
            ),
            256,
            true,
            &mut transaction,
        )
        .await?;

        if let Some(links) = &bulk_edit_project.link_urls {
            let ids_to_delete = links.keys().cloned().collect::<Vec<String>>();
            // 从 hashmap 中删除所有链接- 要么将被删除，要么将被替换
            sqlx::query!(
                "
                DELETE FROM mods_links
                WHERE joining_mod_id = $1 AND joining_platform_id IN (
                    SELECT id FROM link_platforms WHERE name = ANY($2)
                )
                ",
                project.inner.id as db_ids::ProjectId,
                &ids_to_delete
            )
            .execute(&mut *transaction)
            .await?;

            for (platform, url) in links {
                if let Some(url) = url {
                    let platform_id = link_platforms
                        .iter()
                        .find(|x| &x.name == platform)
                        .ok_or_else(|| {
                            ApiError::InvalidInput(format!(
                                "平台 {} 不存在!",
                                platform.clone()
                            ))
                        })?
                        .id;
                    sqlx::query!(
                        "
                        INSERT INTO mods_links (joining_mod_id, joining_platform_id, url)
                        VALUES ($1, $2, $3)
                        ",
                        project.inner.id as db_ids::ProjectId,
                        platform_id as db_ids::LinkPlatformId,
                        url
                    )
                    .execute(&mut *transaction)
                    .await?;
                }
            }
        }

        db_models::Project::clear_cache(
            project.inner.id,
            project.inner.slug,
            None,
            &redis,
        )
        .await?;
    }

    transaction.commit().await?;

    Ok(HttpResponse::NoContent().body(""))
}

pub async fn bulk_edit_project_categories(
    all_db_categories: &[db_models::categories::Category],
    project_categories: &Vec<String>,
    project_id: db_ids::ProjectId,
    bulk_changes: CategoryChanges<'_>,
    max_num_categories: usize,
    is_additional: bool,
    transaction: &mut sqlx::Transaction<'_, sqlx::Postgres>,
) -> Result<(), ApiError> {
    let mut set_categories =
        if let Some(categories) = bulk_changes.categories.clone() {
            categories
        } else {
            project_categories.clone()
        };

    if let Some(delete_categories) = &bulk_changes.remove_categories {
        for category in delete_categories {
            if let Some(pos) = set_categories.iter().position(|x| x == category)
            {
                set_categories.remove(pos);
            }
        }
    }

    if let Some(add_categories) = &bulk_changes.add_categories {
        for category in add_categories {
            if set_categories.len() < max_num_categories {
                set_categories.push(category.clone());
            } else {
                break;
            }
        }
    }

    if &set_categories != project_categories {
        sqlx::query!(
            "
            DELETE FROM mods_categories
            WHERE joining_mod_id = $1 AND is_additional = $2
            ",
            project_id as db_ids::ProjectId,
            is_additional
        )
        .execute(&mut **transaction)
        .await?;

        let mut mod_categories = Vec::new();
        for category in set_categories {
            let category_id = all_db_categories
                .iter()
                .find(|x| x.category == category)
                .ok_or_else(|| {
                    ApiError::InvalidInput(format!(
                        "类别 {} 不存在!",
                        category.clone()
                    ))
                })?
                .id;
            mod_categories.push(ModCategory::new(
                project_id,
                category_id,
                is_additional,
            ));
        }
        ModCategory::insert_many(mod_categories, &mut *transaction).await?;
    }

    Ok(())
}

#[derive(Serialize, Deserialize)]
pub struct Extension {
    pub ext: String,
}

#[allow(clippy::too_many_arguments)]
pub async fn project_icon_edit(
    web::Query(ext): web::Query<Extension>,
    req: HttpRequest,
    info: web::Path<(String,)>,
    pool: web::Data<PgPool>,
    redis: web::Data<RedisPool>,
    file_host: web::Data<Arc<dyn FileHost + Send + Sync>>,
    mut payload: web::Payload,
    session_queue: web::Data<AuthQueue>,
) -> Result<HttpResponse, ApiError> {
    let user = get_user_from_headers(
        &req,
        &**pool,
        &redis,
        &session_queue,
        Some(&[Scopes::PROJECT_WRITE]),
    )
    .await?
    .1;
    let string = info.into_inner().0;

    let project_item = db_models::Project::get(&string, &**pool, &redis)
        .await?
        .ok_or_else(|| {
            ApiError::InvalidInput("指定的项目不存在!".to_string())
        })?;

    if !user.role.is_mod() {
        let (team_member, organization_team_member) =
            db_models::TeamMember::get_for_project_permissions(
                &project_item.inner,
                user.id.into(),
                &**pool,
            )
            .await?;

        // 隐藏项目
        if team_member.is_none() && organization_team_member.is_none() {
            return Err(ApiError::CustomAuthentication(
                "指定的项目不存在!".to_string(),
            ));
        }

        let permissions = ProjectPermissions::get_permissions_by_role(
            &user.role,
            &team_member,
            &organization_team_member,
        )
        .unwrap_or_default();

        if !permissions.contains(ProjectPermissions::EDIT_DETAILS) {
            return Err(ApiError::CustomAuthentication(
                "您没有权限编辑此项目的图标!".to_string(),
            ));
        }
    }

    delete_old_images(
        project_item.inner.icon_url,
        project_item.inner.raw_icon_url,
        &***file_host,
    )
    .await?;

    let bytes =
        read_from_payload(&mut payload, 1048576, "图标必须小于 1MiB").await?;

    let project_id: ProjectId = project_item.inner.id.into();
    let upload_result = upload_image_optimized(
        &format!("data/{}", project_id),
        bytes.freeze(),
        &ext.ext,
        Some(96),
        Some(1.0),
        &***file_host,
        crate::util::img::UploadImagePos {
            pos: "项目图标".to_string(),
            url: format!("/project/{}", project_id),
            username: user.username.clone(),
        },
        &redis,
        false,
    )
    .await?;

    let mut transaction = pool.begin().await?;

    sqlx::query!(
        "
            UPDATE mods
            SET icon_url = $1, raw_icon_url = $2, color = $3
            WHERE (id = $4)
            ",
        upload_result.url,
        upload_result.raw_url,
        upload_result.color.map(|x| x as i32),
        project_item.inner.id as db_ids::ProjectId,
    )
    .execute(&mut *transaction)
    .await?;

    transaction.commit().await?;
    db_models::Project::clear_cache(
        project_item.inner.id,
        project_item.inner.slug,
        None,
        &redis,
    )
    .await?;

    Ok(HttpResponse::NoContent().body(""))
}

pub async fn delete_project_icon(
    req: HttpRequest,
    info: web::Path<(String,)>,
    pool: web::Data<PgPool>,
    redis: web::Data<RedisPool>,
    file_host: web::Data<Arc<dyn FileHost + Send + Sync>>,
    session_queue: web::Data<AuthQueue>,
) -> Result<HttpResponse, ApiError> {
    let user = get_user_from_headers(
        &req,
        &**pool,
        &redis,
        &session_queue,
        Some(&[Scopes::PROJECT_WRITE]),
    )
    .await?
    .1;
    let string = info.into_inner().0;

    let project_item = db_models::Project::get(&string, &**pool, &redis)
        .await?
        .ok_or_else(|| {
            ApiError::InvalidInput("指定的项目不存在!".to_string())
        })?;

    if !user.role.is_mod() {
        let (team_member, organization_team_member) =
            db_models::TeamMember::get_for_project_permissions(
                &project_item.inner,
                user.id.into(),
                &**pool,
            )
            .await?;

        // 隐藏项目
        if team_member.is_none() && organization_team_member.is_none() {
            return Err(ApiError::CustomAuthentication(
                "指定的项目不存在!".to_string(),
            ));
        }
        let permissions = ProjectPermissions::get_permissions_by_role(
            &user.role,
            &team_member,
            &organization_team_member,
        )
        .unwrap_or_default();

        if !permissions.contains(ProjectPermissions::EDIT_DETAILS) {
            return Err(ApiError::CustomAuthentication(
                "您没有权限编辑此项目的图标!".to_string(),
            ));
        }
    }

    delete_old_images(
        project_item.inner.icon_url,
        project_item.inner.raw_icon_url,
        &***file_host,
    )
    .await?;

    let mut transaction = pool.begin().await?;

    sqlx::query!(
        "
        UPDATE mods
        SET icon_url = NULL, raw_icon_url = NULL, color = NULL
        WHERE (id = $1)
        ",
        project_item.inner.id as db_ids::ProjectId,
    )
    .execute(&mut *transaction)
    .await?;

    transaction.commit().await?;
    db_models::Project::clear_cache(
        project_item.inner.id,
        project_item.inner.slug,
        None,
        &redis,
    )
    .await?;

    Ok(HttpResponse::NoContent().body(""))
}

#[derive(Serialize, Deserialize, Validate)]
pub struct GalleryCreateQuery {
    pub featured: bool,
    #[validate(length(min = 1, max = 255))]
    pub name: Option<String>,
    #[validate(length(min = 1, max = 2048))]
    pub description: Option<String>,
    pub ordering: Option<i64>,
}

#[allow(clippy::too_many_arguments)]
pub async fn add_gallery_item(
    web::Query(ext): web::Query<Extension>,
    req: HttpRequest,
    web::Query(item): web::Query<GalleryCreateQuery>,
    info: web::Path<(String,)>,
    pool: web::Data<PgPool>,
    redis: web::Data<RedisPool>,
    file_host: web::Data<Arc<dyn FileHost + Send + Sync>>,
    mut payload: web::Payload,
    session_queue: web::Data<AuthQueue>,
) -> Result<HttpResponse, ApiError> {
    item.validate().map_err(|err| {
        ApiError::Validation(validation_errors_to_string(err, None))
    })?;

    let user = get_user_from_headers(
        &req,
        &**pool,
        &redis,
        &session_queue,
        Some(&[Scopes::PROJECT_WRITE]),
    )
    .await?
    .1;
    let string = info.into_inner().0;

    let project_item = db_models::Project::get(&string, &**pool, &redis)
        .await?
        .ok_or_else(|| {
            ApiError::InvalidInput("指定的项目不存在!".to_string())
        })?;

    if project_item.gallery_items.len() > 64
        && user.username.to_lowercase() != "bbsmc"
    {
        return Err(ApiError::CustomAuthentication(
            "您已达到上传渲染图的最大数量!".to_string(),
        ));
    }

    if !user.role.is_admin() {
        let (team_member, organization_team_member) =
            db_models::TeamMember::get_for_project_permissions(
                &project_item.inner,
                user.id.into(),
                &**pool,
            )
            .await?;

        // 隐藏项目
        if team_member.is_none() && organization_team_member.is_none() {
            return Err(ApiError::CustomAuthentication(
                "指定的项目不存在!".to_string(),
            ));
        }

        let permissions = ProjectPermissions::get_permissions_by_role(
            &user.role,
            &team_member,
            &organization_team_member,
        )
        .unwrap_or_default();

        if !permissions.contains(ProjectPermissions::EDIT_DETAILS) {
            return Err(ApiError::CustomAuthentication(
                "您没有权限编辑此项目的渲染图!".to_string(),
            ));
        }
    }

    // 管理员用户可上传更大图片
    let admin_usernames = dotenvy::var("ADMIN_USERNAMES").unwrap_or_default();
    let is_admin = admin_usernames
        .split(',')
        .map(|s| s.trim().to_lowercase())
        .any(|admin| admin == user.username.to_lowercase());

    let bytes = if is_admin {
        read_from_payload(
            &mut payload,
            10 * (1 << 20),
            "渲染图文件大小不能超过 10MiB",
        )
        .await?
    } else {
        read_from_payload(
            &mut payload,
            3 * (1 << 20),
            "渲染图文件大小不能超过 3MiB",
        )
        .await?
    };

    let id: ProjectId = project_item.inner.id.into();
    // 跳过内置风控，手动检查
    let upload_result = upload_image_optimized(
        &format!("data/{}/images", id),
        bytes.freeze(),
        &ext.ext,
        Some(350),
        Some(1.0),
        &***file_host,
        crate::util::img::UploadImagePos {
            pos: "项目渲染图".to_string(),
            url: format!("/project/{}", id),
            username: user.username.clone(),
        },
        &redis,
        true,
    )
    .await?;

    if project_item
        .gallery_items
        .iter()
        .any(|x| x.image_url == upload_result.url)
    {
        return Err(ApiError::InvalidInput(
            "您不能上传重复的渲染图!".to_string(),
        ));
    }

    // 同步风控检查（在保存到数据库之前）
    let uploader_id = crate::database::models::UserId::from(user.id).0;
    let project_db_id = project_item.inner.id.0;
    let risk_result = crate::util::risk::check_image_risk_with_labels(
        &upload_result.url,
        &format!("/project/{}", id),
        &user.username,
        "项目渲染图",
        &redis,
    )
    .await;

    // 涉政内容：直接拦截，删除 S3，不保存到数据库
    if let Ok(ref result) = risk_result
        && !result.passed
        && crate::util::risk::contains_political_labels(&result.labels)
    {
        super::image_reviews::handle_political_image_delete(
            &upload_result.url,
            Some(&upload_result.raw_url),
            result.frame_url.as_deref(),
            &user.username,
            uploader_id,
            &result.labels,
            "gallery",
            None,
            Some(project_db_id),
            &pool,
            &***file_host,
        )
        .await;
        return Err(ApiError::InvalidInput(
            "图片内容违规，已被拦截".to_string(),
        ));
    }

    // 非涉政或风控通过：保存到数据库
    let mut transaction = pool.begin().await?;

    if item.featured {
        sqlx::query!(
            "
                UPDATE mods_gallery
                SET featured = $2
                WHERE mod_id = $1
                ",
            project_item.inner.id as db_ids::ProjectId,
            false,
        )
        .execute(&mut *transaction)
        .await?;
    }

    let gallery_item = vec![db_models::project_item::GalleryItem {
        image_url: upload_result.url.clone(),
        raw_image_url: upload_result.raw_url.clone(),
        featured: item.featured,
        name: item.name,
        description: item.description,
        created: Utc::now(),
        ordering: item.ordering.unwrap_or(0),
    }];
    GalleryItem::insert_many(
        gallery_item,
        project_item.inner.id,
        &mut transaction,
    )
    .await?;

    transaction.commit().await?;
    db_models::Project::clear_cache(
        project_item.inner.id,
        project_item.inner.slug,
        None,
        &redis,
    )
    .await?;

    // 非涉政风控未通过：创建审核记录
    if let Ok(ref result) = risk_result
        && !result.passed
    {
        super::image_reviews::create_review_record(
            &upload_result.url,
            Some(&upload_result.raw_url),
            result.frame_url.as_deref(),
            uploader_id,
            &result.labels,
            "gallery",
            None,
            Some(project_db_id),
            &pool,
            &redis,
        )
        .await;
    }

    Ok(HttpResponse::NoContent().body(""))
}

#[derive(Serialize, Deserialize, Validate)]
pub struct GalleryEditQuery {
    /// 要编辑的渲染图的 URL
    pub url: String,
    pub featured: Option<bool>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "::serde_with::rust::double_option"
    )]
    #[validate(length(min = 1, max = 255))]
    pub name: Option<Option<String>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "::serde_with::rust::double_option"
    )]
    #[validate(length(min = 1, max = 2048))]
    pub description: Option<Option<String>>,
    pub ordering: Option<i64>,
}

pub async fn edit_gallery_item(
    req: HttpRequest,
    web::Query(item): web::Query<GalleryEditQuery>,
    info: web::Path<(String,)>,
    pool: web::Data<PgPool>,
    redis: web::Data<RedisPool>,
    session_queue: web::Data<AuthQueue>,
) -> Result<HttpResponse, ApiError> {
    let user = get_user_from_headers(
        &req,
        &**pool,
        &redis,
        &session_queue,
        Some(&[Scopes::PROJECT_WRITE]),
    )
    .await?
    .1;
    let string = info.into_inner().0;

    item.validate().map_err(|err| {
        ApiError::Validation(validation_errors_to_string(err, None))
    })?;

    let project_item = db_models::Project::get(&string, &**pool, &redis)
        .await?
        .ok_or_else(|| {
            ApiError::InvalidInput("指定的项目不存在!".to_string())
        })?;

    if !user.role.is_mod() {
        let (team_member, organization_team_member) =
            db_models::TeamMember::get_for_project_permissions(
                &project_item.inner,
                user.id.into(),
                &**pool,
            )
            .await?;

        // 隐藏项目
        if team_member.is_none() && organization_team_member.is_none() {
            return Err(ApiError::CustomAuthentication(
                "指定的项目不存在!".to_string(),
            ));
        }
        let permissions = ProjectPermissions::get_permissions_by_role(
            &user.role,
            &team_member,
            &organization_team_member,
        )
        .unwrap_or_default();

        if !permissions.contains(ProjectPermissions::EDIT_DETAILS) {
            return Err(ApiError::CustomAuthentication(
                "您没有权限编辑此项目的渲染图!".to_string(),
            ));
        }
    }
    let mut transaction = pool.begin().await?;

    let id = sqlx::query!(
        "
        SELECT id FROM mods_gallery
        WHERE image_url = $1
        ",
        item.url
    )
    .fetch_optional(&mut *transaction)
    .await?
    .ok_or_else(|| {
        ApiError::InvalidInput(format!(
            "URL {} 的渲染图不属于此项目!",
            item.url
        ))
    })?
    .id;

    let mut transaction = pool.begin().await?;

    if let Some(featured) = item.featured {
        if featured {
            sqlx::query!(
                "
                UPDATE mods_gallery
                SET featured = $2
                WHERE mod_id = $1
                ",
                project_item.inner.id as db_ids::ProjectId,
                false,
            )
            .execute(&mut *transaction)
            .await?;
        }

        sqlx::query!(
            "
            UPDATE mods_gallery
            SET featured = $2
            WHERE id = $1
            ",
            id,
            featured
        )
        .execute(&mut *transaction)
        .await?;
    }
    if let Some(name) = item.name {
        sqlx::query!(
            "
            UPDATE mods_gallery
            SET name = $2
            WHERE id = $1
            ",
            id,
            name
        )
        .execute(&mut *transaction)
        .await?;
    }
    if let Some(description) = item.description {
        sqlx::query!(
            "
            UPDATE mods_gallery
            SET description = $2
            WHERE id = $1
            ",
            id,
            description
        )
        .execute(&mut *transaction)
        .await?;
    }
    if let Some(ordering) = item.ordering {
        sqlx::query!(
            "
            UPDATE mods_gallery
            SET ordering = $2
            WHERE id = $1
            ",
            id,
            ordering
        )
        .execute(&mut *transaction)
        .await?;
    }

    transaction.commit().await?;

    db_models::Project::clear_cache(
        project_item.inner.id,
        project_item.inner.slug,
        None,
        &redis,
    )
    .await?;

    Ok(HttpResponse::NoContent().body(""))
}

#[derive(Serialize, Deserialize)]
pub struct GalleryDeleteQuery {
    pub url: String,
}

pub async fn delete_gallery_item(
    req: HttpRequest,
    web::Query(item): web::Query<GalleryDeleteQuery>,
    info: web::Path<(String,)>,
    pool: web::Data<PgPool>,
    redis: web::Data<RedisPool>,
    file_host: web::Data<Arc<dyn FileHost + Send + Sync>>,
    session_queue: web::Data<AuthQueue>,
) -> Result<HttpResponse, ApiError> {
    let user = get_user_from_headers(
        &req,
        &**pool,
        &redis,
        &session_queue,
        Some(&[Scopes::PROJECT_WRITE]),
    )
    .await?
    .1;
    let string = info.into_inner().0;

    let project_item = db_models::Project::get(&string, &**pool, &redis)
        .await?
        .ok_or_else(|| {
            ApiError::InvalidInput("指定的项目不存在!".to_string())
        })?;

    if !user.role.is_mod() {
        let (team_member, organization_team_member) =
            db_models::TeamMember::get_for_project_permissions(
                &project_item.inner,
                user.id.into(),
                &**pool,
            )
            .await?;

        // 隐藏项目
        if team_member.is_none() && organization_team_member.is_none() {
            return Err(ApiError::CustomAuthentication(
                "指定的项目不存在!".to_string(),
            ));
        }

        let permissions = ProjectPermissions::get_permissions_by_role(
            &user.role,
            &team_member,
            &organization_team_member,
        )
        .unwrap_or_default();

        if !permissions.contains(ProjectPermissions::EDIT_DETAILS) {
            return Err(ApiError::CustomAuthentication(
                "您没有权限编辑此项目的渲染图!".to_string(),
            ));
        }
    }
    let mut transaction = pool.begin().await?;

    let item = sqlx::query!(
        "
        SELECT id, image_url, raw_image_url FROM mods_gallery
        WHERE image_url = $1
        ",
        item.url
    )
    .fetch_optional(&mut *transaction)
    .await?
    .ok_or_else(|| {
        ApiError::InvalidInput(format!(
            "URL {} 的渲染图不属于此项目!",
            item.url
        ))
    })?;

    delete_old_images(
        Some(item.image_url),
        Some(item.raw_image_url),
        &***file_host,
    )
    .await?;

    let mut transaction = pool.begin().await?;

    sqlx::query!(
        "
        DELETE FROM mods_gallery
        WHERE id = $1
        ",
        item.id
    )
    .execute(&mut *transaction)
    .await?;

    transaction.commit().await?;

    db_models::Project::clear_cache(
        project_item.inner.id,
        project_item.inner.slug,
        None,
        &redis,
    )
    .await?;

    Ok(HttpResponse::NoContent().body(""))
}

pub async fn project_delete(
    req: HttpRequest,
    info: web::Path<(String,)>,
    pool: web::Data<PgPool>,
    redis: web::Data<RedisPool>,
    search_config: web::Data<SearchConfig>,
    session_queue: web::Data<AuthQueue>,
) -> Result<HttpResponse, ApiError> {
    let user = get_user_from_headers(
        &req,
        &**pool,
        &redis,
        &session_queue,
        Some(&[Scopes::PROJECT_DELETE]),
    )
    .await?
    .1;

    // 检查用户是否被资源类封禁
    check_resource_ban(&user, &pool).await?;

    let string = info.into_inner().0;

    let project = db_models::Project::get(&string, &**pool, &redis)
        .await?
        .ok_or_else(|| {
            ApiError::InvalidInput("指定的项目不存在!".to_string())
        })?;

    if !user.role.is_admin() {
        let (team_member, organization_team_member) =
            db_models::TeamMember::get_for_project_permissions(
                &project.inner,
                user.id.into(),
                &**pool,
            )
            .await?;

        // 隐藏项目
        if team_member.is_none() && organization_team_member.is_none() {
            return Err(ApiError::CustomAuthentication(
                "指定的项目不存在!".to_string(),
            ));
        }

        let permissions = ProjectPermissions::get_permissions_by_role(
            &user.role,
            &team_member,
            &organization_team_member,
        )
        .unwrap_or_default();

        if !permissions.contains(ProjectPermissions::DELETE_PROJECT) {
            return Err(ApiError::CustomAuthentication(
                "您没有权限删除此项目!".to_string(),
            ));
        }
    }

    let mut transaction = pool.begin().await?;
    let context = ImageContext::Project {
        project_id: Some(project.inner.id.into()),
    };
    let uploaded_images =
        db_models::Image::get_many_contexted(context, &mut transaction).await?;
    for image in uploaded_images {
        image_item::Image::remove(image.id, &mut transaction, &redis).await?;
    }

    sqlx::query!(
        "
        DELETE FROM collections_mods
        WHERE mod_id = $1
        ",
        project.inner.id as db_ids::ProjectId,
    )
    .execute(&mut *transaction)
    .await?;

    let result =
        db_models::Project::remove(project.inner.id, &mut transaction, &redis)
            .await?;

    transaction.commit().await?;

    // 如果被删除的项目之前是可搜索的，通知 Bing IndexNow 以加速下架
    if project.inner.status.is_searchable()
        && let (Some(slug), Some(project_type)) =
            (&project.inner.slug, project.project_types.first())
    {
        crate::util::indexnow::notify_project(project_type, slug);
    }

    // 事务已提交，搜索索引删除失败只记录日志，不让删除请求返回 500
    let removed_version_ids = project
        .versions
        .into_iter()
        .map(|x| x.into())
        .collect::<Vec<_>>();
    if let Err(e) = remove_documents(&removed_version_ids, &search_config).await
    {
        log::error!(
            "从搜索索引删除项目版本失败 ids={removed_version_ids:?}: {e:?}"
        );
    }

    if result.is_some() {
        Ok(HttpResponse::NoContent().body(""))
    } else {
        Err(ApiError::NotFound)
    }
}

pub async fn project_follow(
    req: HttpRequest,
    info: web::Path<(String,)>,
    pool: web::Data<PgPool>,
    redis: web::Data<RedisPool>,
    session_queue: web::Data<AuthQueue>,
) -> Result<HttpResponse, ApiError> {
    let user = get_user_from_headers(
        &req,
        &**pool,
        &redis,
        &session_queue,
        Some(&[Scopes::USER_WRITE]),
    )
    .await?
    .1;
    let string = info.into_inner().0;

    let result = db_models::Project::get(&string, &**pool, &redis)
        .await?
        .ok_or_else(|| {
            ApiError::InvalidInput("指定的项目不存在!".to_string())
        })?;

    let user_id: db_ids::UserId = user.id.into();
    let project_id: db_ids::ProjectId = result.inner.id;

    if !is_visible_project(&result.inner, &Some(user), &pool, false).await? {
        return Err(ApiError::NotFound);
    }

    // 上游修复: 249e43db7 (#7402) - 原来先 SELECT EXISTS 再写入，存在竞态：并发关注会
    // 撞主键报 500、并发取关会重复扣减计数（可能为负）。改为原子操作，并清理项目缓存。
    let mut transaction = pool.begin().await?;

    let inserted = sqlx::query!(
        "
        INSERT INTO mod_follows (follower_id, mod_id)
        VALUES ($1, $2)
        ON CONFLICT DO NOTHING
        ",
        user_id as db_ids::UserId,
        project_id as db_ids::ProjectId
    )
    .execute(&mut *transaction)
    .await?
    .rows_affected();

    if inserted == 0 {
        // 事务回滚，计数不变
        return Err(ApiError::InvalidInput("您已经关注了此项目!".to_string()));
    }

    sqlx::query!(
        "
        UPDATE mods
        SET follows = follows + 1
        WHERE id = $1
        ",
        project_id as db_ids::ProjectId,
    )
    .execute(&mut *transaction)
    .await?;

    transaction.commit().await?;

    db_models::Project::clear_cache(
        project_id,
        result.inner.slug,
        None,
        &redis,
    )
    .await?;

    Ok(HttpResponse::NoContent().body(""))
}

pub async fn project_unfollow(
    req: HttpRequest,
    info: web::Path<(String,)>,
    pool: web::Data<PgPool>,
    redis: web::Data<RedisPool>,
    session_queue: web::Data<AuthQueue>,
) -> Result<HttpResponse, ApiError> {
    let user = get_user_from_headers(
        &req,
        &**pool,
        &redis,
        &session_queue,
        Some(&[Scopes::USER_WRITE]),
    )
    .await?
    .1;
    let string = info.into_inner().0;

    let result = db_models::Project::get(&string, &**pool, &redis)
        .await?
        .ok_or_else(|| {
            ApiError::InvalidInput("指定的项目不存在!".to_string())
        })?;

    let user_id: db_ids::UserId = user.id.into();
    let project_id = result.inner.id;

    // 上游修复: 249e43db7 (#7402) - 原子取关，按影响行数判断是否关注过，
    // 计数用 GREATEST(..,0) 防止为负，并清理项目缓存。
    let mut transaction = pool.begin().await?;

    let deleted = sqlx::query!(
        "
        DELETE FROM mod_follows
        WHERE follower_id = $1 AND mod_id = $2
        ",
        user_id as db_ids::UserId,
        project_id as db_ids::ProjectId
    )
    .execute(&mut *transaction)
    .await?
    .rows_affected();

    if deleted == 0 {
        return Err(ApiError::InvalidInput("您没有关注此项目!".to_string()));
    }

    sqlx::query!(
        "
        UPDATE mods
        SET follows = GREATEST(follows - 1, 0)
        WHERE id = $1
        ",
        project_id as db_ids::ProjectId,
    )
    .execute(&mut *transaction)
    .await?;

    transaction.commit().await?;

    db_models::Project::clear_cache(
        project_id,
        result.inner.slug,
        None,
        &redis,
    )
    .await?;

    Ok(HttpResponse::NoContent().body(""))
}

pub async fn project_get_organization(
    req: HttpRequest,
    info: web::Path<(String,)>,
    pool: web::Data<PgPool>,
    redis: web::Data<RedisPool>,
    session_queue: web::Data<AuthQueue>,
) -> Result<HttpResponse, ApiError> {
    let current_user = get_optional_user_from_headers(
        &req,
        &**pool,
        &redis,
        &session_queue,
        Some(&[Scopes::PROJECT_READ, Scopes::ORGANIZATION_READ]),
    )
    .await?;
    let user_id = current_user.as_ref().map(|x| x.id.into());

    let string = info.into_inner().0;
    let result = db_models::Project::get(&string, &**pool, &redis)
        .await?
        .ok_or_else(|| {
            ApiError::InvalidInput("指定的项目不存在!".to_string())
        })?;

    if !is_visible_project(&result.inner, &current_user, &pool, false).await? {
        Err(ApiError::InvalidInput("指定的项目不存在!".to_string()))
    } else if let Some(organization_id) = result.inner.organization_id {
        let organization =
            db_models::Organization::get_id(organization_id, &**pool, &redis)
                .await?
                .ok_or_else(|| {
                    ApiError::InvalidInput("关联的组织不存在!".to_string())
                })?;

        let members_data = TeamMember::get_from_team_full(
            organization.team_id,
            &**pool,
            &redis,
        )
        .await?;

        let users = crate::database::models::User::get_many_ids(
            &members_data.iter().map(|x| x.user_id).collect::<Vec<_>>(),
            &**pool,
            &redis,
        )
        .await?;
        let logged_in = current_user
            .as_ref()
            .and_then(|user| {
                members_data
                    .iter()
                    .find(|x| x.user_id == user.id.into() && x.accepted)
            })
            .is_some();
        let team_members: Vec<_> = members_data
            .into_iter()
            .filter(|x| {
                logged_in
                    || x.accepted
                    || user_id
                        .map(|y: crate::database::models::UserId| {
                            y == x.user_id
                        })
                        .unwrap_or(false)
            })
            .flat_map(|data| {
                users.iter().find(|x| x.id == data.user_id).map(|user| {
                    crate::models::teams::TeamMember::from(
                        data,
                        user.clone(),
                        !logged_in,
                    )
                })
            })
            .collect();

        let organization = models::organizations::Organization::from(
            organization,
            team_members,
        );
        Ok(HttpResponse::Ok().json(organization))
    } else {
        Err(ApiError::NotFound)
    }
}

pub async fn project_forum_create(
    req: HttpRequest,
    info: web::Path<(String,)>,
    pool: web::Data<PgPool>,
    redis: web::Data<RedisPool>,
    session_queue: web::Data<AuthQueue>,
) -> Result<HttpResponse, ApiError> {
    let string = info.into_inner().0;
    let result =
        database::models::Project::get(&string, &**pool, &redis).await?;

    let user = get_user_from_headers(
        &req,
        &**pool,
        &redis,
        &session_queue,
        Some(&[Scopes::PROJECT_READ, Scopes::VERSION_READ]),
    )
    .await?
    .1;
    let user_option = Some(user);

    if let Some(project) = result {
        if !is_visible_project(&project.inner, &user_option, &pool, false)
            .await?
        {
            return Err(ApiError::NotFound);
        }

        let (team_member, organization_team_member) =
            crate::database::models::TeamMember::get_for_project_permissions(
                &project.inner,
                database::models::ids::UserId::from(
                    user_option.as_ref().unwrap().id,
                ),
                &**pool,
            )
            .await?;

        let team_members =
            crate::database::models::TeamMember::get_from_team_full(
                project.inner.team_id,
                &**pool,
                &redis,
            )
            .await?
            .into_iter()
            .filter(|x| x.is_owner)
            .collect::<Vec<_>>();

        let permissions = ProjectPermissions::get_permissions_by_role(
            &user_option.as_ref().unwrap().role,
            &team_member,
            &organization_team_member,
        );
        if permissions.is_none()
            || !permissions
                .unwrap()
                .contains(ProjectPermissions::EDIT_MEMBER)
        {
            return Err(ApiError::Validation(
                "您没有权限创建讨论区".to_string(),
            ));
        }

        if project.inner.forum.is_some() {
            return Err(ApiError::InvalidInput(
                "该资源已开启过讨论区".to_string(),
            ));
        }
        let mut transaction = pool.begin().await?;
        let discussion_id =
            crate::database::models::ids::generate_discussion_id(
                &mut transaction,
            )
            .await?;

        let mut user_id =
            database::models::UserId::from(user_option.as_ref().unwrap().id);

        if !team_members.is_empty() {
            let team_member = team_members.first().unwrap();
            if team_member.user_id == user_id {
                user_id = team_member.user_id;
            }
        }

        let discussion = database::models::forum::Discussion {
            id: discussion_id,
            title: project.inner.name.clone(),
            content: "".to_string(),
            category: "project".to_string(),
            created_at: Utc::now(),
            updated_at: None,
            user_id,
            last_post_time: Utc::now(),
            state: "open".to_string(),
            pinned: false,
            deleted: false,
            deleted_at: None,
            user_name: "".to_string(),
            avatar: None,
            organization: None,
            organization_id: None,
            project_id: None,
        };
        discussion.insert(&mut transaction).await?;
        discussion
            .update_project_discussion(project.inner.id, &mut transaction)
            .await?;
        transaction.commit().await?;
        db_models::Project::clear_cache(
            project.inner.id,
            project.inner.slug,
            None,
            &redis,
        )
        .await?;
        crate::database::models::forum::Discussion::clear_cache_discussions(
            &["all".to_string()],
            &redis,
        )
        .await?;
        let id_: models::forum::DiscussionId = discussion_id.into();
        Ok(HttpResponse::Ok().json(json!({
            "id": id_
        })))
    } else {
        Err(ApiError::NotFound)
    }
}

#[derive(Serialize)]
pub struct TranslationLinkResponse {
    pub joining_version_id: String,
    pub target_version_id: String,
    pub target_version_number: String,
    pub link_type: String,
    pub language_code: String,
    pub description: Option<String>,
    pub approval_status: String,
    pub thread_id: Option<String>,
    pub project_id: String,
    pub project_title: String,
    pub project_slug: Option<String>,
    pub project_icon: Option<String>,
    pub version_number: String,
    pub submitter_id: String,
    pub submitter_username: String,
    pub submitter_avatar: Option<String>,
    pub date_published: chrono::DateTime<Utc>,
}

pub async fn get_translation_links(
    req: HttpRequest,
    info: web::Path<(String,)>,
    pool: web::Data<PgPool>,
    redis: web::Data<RedisPool>,
    auth_queue: web::Data<AuthQueue>,
) -> Result<HttpResponse, ApiError> {
    let project_id = info.into_inner().0;

    let user_option = get_optional_user_from_headers(
        &req,
        &**pool,
        &redis,
        &auth_queue,
        Some(&[Scopes::PROJECT_READ]),
    )
    .await?;

    let project = db_models::Project::get(&project_id, &**pool, &redis).await?;

    if let Some(project) = project {
        // 检查用户是否有权限查看翻译链接（需要是团队成员）
        let team_member = if let Some(user) = &user_option {
            TeamMember::get_from_user_id_project(
                project.inner.id,
                user.id.into(),
                false,
                &**pool,
            )
            .await?
        } else {
            None
        };

        // 只有团队成员或管理员可以查看所有翻译链接（包括待审核的）
        let is_admin_or_mod = user_option
            .as_ref()
            .is_some_and(|u| u.role.is_admin() || u.role.is_mod());
        if team_member.is_none() && !is_admin_or_mod {
            return Err(ApiError::CustomAuthentication(
                "您需要是项目团队成员才能查看翻译链接审核信息".to_string(),
            ));
        }

        // 获取项目的所有版本
        let versions = database::models::Version::get_many(
            &project.versions,
            &**pool,
            &redis,
        )
        .await?;

        let mut all_links = Vec::new();

        // 获取每个版本的所有翻译链接（包括待审核的）
        for version in versions {
            // 直接查询数据库获取所有链接，不管审批状态
            let links = sqlx::query!(
                r#"
                SELECT vlv.version_id, vlv.joining_version_id, vlv.link_type, 
                       vlv.language_code, vlv.description, vlv.approval_status, vlv.thread_id
                FROM version_link_version vlv
                WHERE vlv.joining_version_id = $1
                "#,
                version.inner.id.0
            )
            .fetch_all(&**pool)
            .await?;

            for link in links {
                // 获取翻译版本的详细信息
                let translation_version = database::models::Version::get(
                    db_ids::VersionId(link.version_id),
                    &**pool,
                    &redis,
                )
                .await?;

                if let Some(trans_ver) = translation_version {
                    // 获取翻译项目的信息
                    let trans_project = db_models::Project::get_id(
                        trans_ver.inner.project_id,
                        &**pool,
                        &redis,
                    )
                    .await?;

                    if let Some(trans_proj) = trans_project {
                        // 获取提交者信息
                        let submitter = database::models::User::get_id(
                            trans_ver.inner.author_id,
                            &**pool,
                            &redis,
                        )
                        .await?;

                        if let Some(user) = submitter {
                            // 转换ID到API格式
                            let api_version_id: models::ids::VersionId =
                                db_ids::VersionId(link.version_id).into();
                            let api_target_version_id: models::ids::VersionId =
                                version.inner.id.into();
                            let api_project_id: models::ids::ProjectId =
                                trans_proj.inner.id.into();
                            let api_user_id: models::ids::UserId =
                                user.id.into();

                            all_links.push(TranslationLinkResponse {
                                joining_version_id: api_version_id.to_string(),
                                target_version_id: api_target_version_id
                                    .to_string(),
                                target_version_number: version
                                    .inner
                                    .version_number
                                    .clone(),
                                link_type: link.link_type,
                                language_code: link.language_code,
                                description: link.description,
                                approval_status: link.approval_status,
                                thread_id: link.thread_id.map(|id| {
                                    crate::models::ids::ThreadId(id as u64)
                                        .to_string()
                                }),
                                project_id: api_project_id.to_string(),
                                project_title: trans_proj.inner.name,
                                project_slug: trans_proj.inner.slug,
                                project_icon: trans_proj.inner.icon_url,
                                version_number: trans_ver.inner.version_number,
                                submitter_id: api_user_id.to_string(),
                                submitter_username: user.username,
                                submitter_avatar: user.avatar_url,
                                date_published: trans_ver.inner.date_published,
                            });
                        }
                    }
                }
            }
        }

        Ok(HttpResponse::Ok().json(all_links))
    } else {
        Err(ApiError::NotFound)
    }
}

// ==================== 用户购买状态辅助函数 ====================

/// 获取单个项目的用户购买状态（考虑权限）
///
/// 返回值:
/// - Some(true): 已登录且有访问权限（已购买/团队成员/管理员）
/// - Some(false): 已登录但无访问权限
/// - None: 未登录
async fn get_user_purchase_status(
    user_option: &Option<models::users::User>,
    project_id: db_ids::ProjectId,
    pool: &PgPool,
    redis: &RedisPool,
) -> Option<bool> {
    let user = user_option.as_ref()?;
    let user_id = db_ids::UserId(user.id.0 as i64);

    // 1. 管理员和版主有所有权限
    if user.role.is_admin() || user.role.is_mod() {
        return Some(true);
    }

    // 2. 检查是否为项目团队成员
    if let Ok(Some(_team_member)) = TeamMember::get_from_user_id_project(
        project_id, user_id, false, // 不包含待接受的邀请
        pool,
    )
    .await
    {
        return Some(true);
    }

    // 3. 检查是否已购买（使用缓存）
    let purchased_set = UserPurchase::get_user_purchased_project_ids_cached(
        user_id, pool, redis,
    )
    .await
    .ok()?;

    Some(purchased_set.contains(&project_id.0))
}

/// 批量为项目列表设置用户购买状态
async fn apply_purchase_status_batch(
    projects: &mut [Project],
    user_option: &Option<models::users::User>,
    pool: &PgPool,
    redis: &RedisPool,
) {
    // 未登录用户，所有项目的购买状态都是 None（默认值）
    let Some(user) = user_option else {
        return;
    };

    let user_id = db_ids::UserId(user.id.0 as i64);

    // 获取用户已购买的所有项目 ID（带缓存）
    let purchased_set =
        match UserPurchase::get_user_purchased_project_ids_cached(
            user_id, pool, redis,
        )
        .await
        {
            Ok(set) => set,
            Err(e) => {
                log::error!("获取用户购买状态失败: {}", e);
                return;
            }
        };

    // 为每个项目设置购买状态
    for project in projects.iter_mut() {
        let project_id: db_ids::ProjectId = project.id.into();
        project.user_has_purchased =
            Some(purchased_set.contains(&project_id.0));
    }
}
