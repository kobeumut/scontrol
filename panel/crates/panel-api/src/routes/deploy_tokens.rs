//! Deploy tokens (CapRover "app tokens") for CI.
//!
//! A token belongs to one service and authorizes exactly one thing: queueing
//! a deployment of that service (`POST /api/deploy-tokens/deploy` with
//! `Authorization: Bearer scd_…`). Tokens are created, listed, and revoked
//! under `/api/compose-projects/:id/deploy-tokens` by someone who may deploy
//! the service. The token is returned once; the panel keeps only its prefix
//! and an Argon2id hash, like an API key.
//!
//! The deploy endpoint has no session and no `Principal`: it answers `401`
//! for every way a token can fail (missing, malformed, unknown, wrong secret,
//! revoked, expired), checks the token before it parses the body, and never
//! writes the token to a log, audit entry, queue row, or response. A deploy
//! token is not accepted anywhere else, and an API key is not accepted here.

use crate::auth::deploy_tokens as tokens;
use crate::auth::{perm, ServiceAccess};
use crate::db;
use crate::db::deploy_tokens::ActiveToken;
use crate::error::{ApiError, ApiResult};
use crate::routes::access::audit;
use crate::state::AppState;
use axum::extract::{DefaultBodyLimit, Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use bytes::Bytes;
use panel_core::types::{ComposeSource, DeploymentInfo};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// The deploy request has two optional short fields.
const MAX_DEPLOY_BODY: usize = 8 * 1024;

/// Queued deployments one service may have before a token request is
/// refused, so a leaked token cannot bury the queue. Like the token limit
/// below, this is a soft guard: the count and the insert are separate
/// statements, so a burst of simultaneous requests can overshoot it by a few.
const MAX_QUEUED: i64 = 10;

/// The token-authenticated endpoint, mounted at `/api/deploy-tokens`.
pub fn router() -> Router<AppState> {
    Router::new()
        .route("/deploy", post(deploy))
        .layer(DefaultBodyLimit::max(MAX_DEPLOY_BODY))
}

/// Token management, merged into the `/api/compose-projects` router.
pub fn service_router() -> Router<AppState> {
    Router::new()
        .route("/:id/deploy-tokens", get(list).post(create))
        .route("/:id/deploy-tokens/:token_id", delete(revoke))
}

#[derive(Deserialize)]
struct CreateBody {
    name: String,
    /// Days until the token stops working; never when omitted.
    #[serde(default)]
    expires_in_days: Option<u32>,
}

#[derive(Serialize)]
struct Created {
    deploy_token: db::deploy_tokens::DeployToken,
    /// The token, shown this once.
    token: String,
}

async fn list(
    _: ServiceAccess<perm::ServicesDeploy>,
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
) -> ApiResult<Json<Vec<db::deploy_tokens::DeployToken>>> {
    Ok(Json(db::deploy_tokens::list(&state.db, id).await?))
}

async fn create(
    ServiceAccess {
        principal: user, ..
    }: ServiceAccess<perm::ServicesDeploy>,
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
    Json(body): Json<CreateBody>,
) -> ApiResult<(StatusCode, Json<Created>)> {
    // A token outlives the key that minted it, so a leaked CI key must not
    // be able to leave a backdoor behind: tokens are made from a session.
    if user.api_key_id.is_some() {
        return Err(ApiError::Forbidden);
    }
    let project = db::compose_projects::find_by_id(&state.db, id)
        .await?
        .ok_or_else(|| ApiError::NotFound("Compose project not found".into()))?;
    if matches!(project.source, ComposeSource::Database(_)) {
        return Err(ApiError::BadRequest(
            "database services have no deploy tokens".into(),
        ));
    }
    let name = body.name.trim();
    if name.is_empty() || name.chars().count() > 100 {
        return Err(ApiError::BadRequest("name must be 1–100 characters".into()));
    }
    let expires_at = match body.expires_in_days {
        None => None,
        Some(days @ 1..=3650) => Some(chrono::Utc::now() + chrono::Duration::days(i64::from(days))),
        Some(_) => {
            return Err(ApiError::BadRequest(
                "expires_in_days must be between 1 and 3650".into(),
            ))
        }
    };
    if db::deploy_tokens::count_active(&state.db, id).await?
        >= db::deploy_tokens::MAX_ACTIVE_PER_SERVICE
    {
        return Err(ApiError::Conflict(format!(
            "a service can have at most {} active deploy tokens; revoke one first",
            db::deploy_tokens::MAX_ACTIVE_PER_SERVICE
        )));
    }
    let token = tokio::task::spawn_blocking(tokens::generate)
        .await
        .map_err(|e| anyhow::anyhow!(e))??;
    let row = db::deploy_tokens::insert(
        &state.db,
        Uuid::new_v4(),
        id,
        name,
        &token.prefix,
        &token.secret_hash,
        user.id,
        expires_at,
    )
    .await?;
    audit(
        &state,
        &user,
        "create_deploy_token",
        &project.slug,
        serde_json::json!({
            "project_id": project.id,
            "deploy_token_id": row.id,
            "prefix": row.prefix,
            "name": row.name,
        }),
    )
    .await;
    Ok((
        StatusCode::CREATED,
        Json(Created {
            deploy_token: row,
            token: token.token,
        }),
    ))
}

/// Revokes a token of this service at once.
async fn revoke(
    ServiceAccess {
        principal: user, ..
    }: ServiceAccess<perm::ServicesDeploy>,
    State(state): State<AppState>,
    Path((id, token_id)): Path<(Uuid, Uuid)>,
) -> ApiResult<StatusCode> {
    let token = db::deploy_tokens::find(&state.db, id, token_id)
        .await?
        .ok_or_else(|| ApiError::NotFound("deploy token not found".into()))?;
    let project = db::compose_projects::find_by_id(&state.db, id)
        .await?
        .ok_or_else(|| ApiError::NotFound("Compose project not found".into()))?;
    db::deploy_tokens::revoke(&state.db, id, token_id).await?;
    audit(
        &state,
        &user,
        "revoke_deploy_token",
        &project.slug,
        serde_json::json!({
            "project_id": project.id,
            "deploy_token_id": token.id,
            "prefix": token.prefix,
        }),
    )
    .await;
    Ok(StatusCode::NO_CONTENT)
}

/// Optional fields of the deploy request. Anything else (`branch`,
/// `commit`, …) is refused rather than ignored, so a caller never believes
/// it deployed something it did not.
#[derive(Deserialize, Default, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct DeployBody {
    /// Image to deploy this once, for an image application (`caprover deploy
    /// -i`). Checked like a stored image, and it may only change the tag or
    /// digest of the service's own image: deploying a service is not
    /// choosing what it runs (see `ComposeSource::with_image_override`).
    #[serde(default)]
    image: Option<String>,
    /// The service the caller thinks the token belongs to. The token alone
    /// decides what is deployed; a different id here is refused, so a token
    /// pasted into the wrong project's CI fails instead of deploying.
    #[serde(default)]
    service_id: Option<Uuid>,
}

/// The token behind `Authorization: Bearer scd_…`, or `401` for every way
/// it can fail. Revocation and expiry are read from the database on each
/// request; only the Argon2 work is cached.
async fn authenticate(state: &AppState, headers: &HeaderMap) -> ApiResult<ActiveToken> {
    let presented = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .map(str::trim)
        .ok_or(ApiError::Unauthorized)?;
    let (prefix, secret) = tokens::parse(presented).ok_or(ApiError::Unauthorized)?;
    let token = db::deploy_tokens::find_active(&state.db, prefix)
        .await?
        .ok_or(ApiError::Unauthorized)?;
    if !state
        .deploy_tokens
        .verify(token.id, secret, &token.secret_hash)
        .await
    {
        tracing::warn!(deploy_token_id = %token.id, "deploy token with a wrong secret");
        return Err(ApiError::Unauthorized);
    }
    Ok(token)
}

/// An empty body, or a JSON object of [`DeployBody`]. Serde would also
/// build a struct from a JSON array; that is refused so `["x"]` is not an
/// image.
fn parse_body(body: &[u8]) -> ApiResult<DeployBody> {
    let invalid = || {
        ApiError::BadRequest(
            "the body must be empty or a JSON object with optional `image` and `service_id`".into(),
        )
    };
    if body.iter().all(u8::is_ascii_whitespace) {
        return Ok(DeployBody::default());
    }
    let value: serde_json::Value = serde_json::from_slice(body).map_err(|_| invalid())?;
    if !value.is_object() {
        return Err(invalid());
    }
    serde_json::from_value(value).map_err(|_| invalid())
}

/// Queues a deployment of the token's service (CI: `curl -X POST -H
/// "Authorization: Bearer scd_…" …/api/deploy-tokens/deploy`). Every token
/// failure is `401`.
#[utoipa::path(
    post,
    operation_id = "deployWithToken",
    path = "/api/deploy-tokens/deploy",
    tag = "deploy",
    request_body(content = Option<DeployBody>, description = "Optional; empty body deploys as configured"),
    responses(
        (status = 202, description = "Queued", body = crate::routes::openapi::DeploymentInfoDoc),
        (status = 400, description = "Invalid body or image"),
        (status = 401, description = "Missing, unknown, revoked, or expired token"),
    ),
    security(("deploy_token" = []))
)]
pub(crate) async fn deploy(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult<(StatusCode, Json<DeploymentInfo>)> {
    // The body (at most 8 KiB) is only parsed once the token has been accepted.
    let token = authenticate(&state, &headers).await?;
    let body = parse_body(&body)?;
    let project = db::compose_projects::find_by_id(&state.db, token.compose_project_id)
        .await?
        .ok_or(ApiError::Unauthorized)?;
    if body.service_id.is_some_and(|id| id != project.id)
        || matches!(project.source, ComposeSource::Database(_))
    {
        return Err(ApiError::Forbidden);
    }
    let image = body.image.as_deref();
    if let Some(image) = image {
        project
            .source
            .with_image_override(image)
            .map_err(ApiError::BadRequest)?;
    }
    if db::compose_projects::queued_count(&state.db, project.id).await? >= MAX_QUEUED {
        return Err(ApiError::Conflict(
            "too many deployments are already queued for this service".into(),
        ));
    }
    db::deploy_tokens::touch(&state.db, token.id).await.ok();
    let deployment = state
        .deploy_queue
        .enqueue_token(&state.db, project.id, &project.slug, token.id, image)
        .await?;
    db::audit::record(
        &state.db,
        None,
        "deploy_token",
        "deploy_compose_project",
        Some(&project.slug),
        serde_json::json!({
            "project_id": project.id,
            "deployment_id": deployment.id,
            "deploy_token_id": token.id,
            "prefix": token.prefix,
            "image": image,
        }),
    )
    .await
    .ok();
    Ok((StatusCode::ACCEPTED, Json(deployment)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support;
    use axum::body::Body;
    use axum::http::{Method, Request};
    use panel_core::adapters::mock::MockAdapter;
    use panel_core::rbac::{Permission, Scope};
    use serde_json::{json, Value};
    use std::sync::Arc;
    use tower::ServiceExt;

    enum Auth<'a> {
        Cookie(&'a str),
        Bearer(&'a str),
        None,
    }

    async fn call(
        router: &axum::Router,
        auth: Auth<'_>,
        method: Method,
        uri: &str,
        body: Option<&str>,
    ) -> (StatusCode, Value) {
        let mut request = Request::builder().method(method).uri(uri);
        request = match auth {
            Auth::Cookie(cookie) => request.header("cookie", cookie),
            Auth::Bearer(token) => request.header("authorization", format!("Bearer {token}")),
            Auth::None => request,
        };
        if body.is_some() {
            request = request.header("content-type", "application/json");
        }
        let request = request
            .body(body.map_or_else(Body::empty, |b| Body::from(b.to_string())))
            .unwrap();
        let response = router.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    struct World {
        state: AppState,
        router: axum::Router,
        admin_cookie: String,
        environment: Uuid,
        project: Uuid,
        /// Raw Compose service, an image application, and a second raw
        /// service in the same environment.
        raw: Uuid,
        image_app: Uuid,
        other: Uuid,
    }

    async fn service(world: &AppState, owner: Uuid, environment: Uuid, source: Value) -> Uuid {
        let id = Uuid::new_v4();
        let slug = format!("s{}", &Uuid::new_v4().simple().to_string()[..10]);
        sqlx::query(
            "INSERT INTO compose_projects (id, name, slug, owner_user_id, source, environment_id) \
             VALUES ($1, $2, $2, $3, $4, $5)",
        )
        .bind(id)
        .bind(&slug)
        .bind(owner)
        .bind(source)
        .bind(environment)
        .execute(&world.db)
        .await
        .unwrap();
        id
    }

    async fn world() -> World {
        let pool = test_support::test_pool().await;
        let state = test_support::app_state(pool.clone(), Arc::new(MockAdapter::new()));
        let admin = test_support::user(&pool, true).await;
        let (project, environment) = (Uuid::new_v4(), Uuid::new_v4());
        let slug = format!("p{}", &Uuid::new_v4().simple().to_string()[..10]);
        sqlx::query("INSERT INTO projects (id, name, slug, owner_user_id) VALUES ($1, $2, $2, $3)")
            .bind(project)
            .bind(&slug)
            .bind(admin.id)
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO environments (id, project_id, name, slug) VALUES ($1, $2, 'production', 'production')",
        )
        .bind(environment)
        .bind(project)
        .execute(&pool)
        .await
        .unwrap();
        let raw_source = json!({"kind": "raw", "compose_yaml": "services: {}"});
        let image_source = json!({
            "kind": "application",
            "build": {"type": "image", "image": "ghcr.io/acme/shop:1.0"},
        });
        World {
            raw: service(&state, admin.id, environment, raw_source.clone()).await,
            image_app: service(&state, admin.id, environment, image_source).await,
            other: service(&state, admin.id, environment, raw_source).await,
            admin_cookie: test_support::session_cookie(&state, admin.id).await,
            router: crate::routes::build_router(state.clone()),
            state,
            environment,
            project,
        }
    }

    async fn mint(w: &World, service: Uuid, name: &str) -> (Uuid, String) {
        let (status, body) = call(
            &w.router,
            Auth::Cookie(&w.admin_cookie),
            Method::POST,
            &format!("/api/compose-projects/{service}/deploy-tokens"),
            Some(&json!({ "name": name }).to_string()),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        (
            body["deploy_token"]["id"]
                .as_str()
                .unwrap()
                .parse()
                .unwrap(),
            body["token"].as_str().unwrap().to_string(),
        )
    }

    async fn deploy_with(w: &World, token: &str, body: Option<&str>) -> (StatusCode, Value) {
        call(
            &w.router,
            Auth::Bearer(token),
            Method::POST,
            "/api/deploy-tokens/deploy",
            body,
        )
        .await
    }

    async fn queued(w: &World, service: Uuid) -> i64 {
        sqlx::query_scalar("SELECT count(*) FROM compose_deployments WHERE project_id = $1")
            .bind(service)
            .fetch_one(&w.state.db)
            .await
            .unwrap()
    }

    /// A token deploys its own service with `trigger = token`, is shown
    /// once, and its secret appears in no listing, audit entry, or queue row.
    #[tokio::test]
    async fn a_token_deploys_only_its_service_and_never_reappears() {
        let w = world().await;
        let (token_id, token) = mint(&w, w.raw, "github actions").await;
        assert!(token.starts_with("scd_"));
        let secret = tokens::parse(&token).unwrap().1.to_string();

        let (status, deployment) = deploy_with(&w, &token, None).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{deployment}");
        assert_eq!(deployment["trigger"], "token");
        assert_eq!(deployment["project_id"], w.raw.to_string());
        assert_eq!(deployment["status"], "queued");
        assert_eq!(queued(&w, w.raw).await, 1);
        assert_eq!(queued(&w, w.other).await, 0, "another service is untouched");

        let (token_of_row, image): (Option<Uuid>, Option<String>) = sqlx::query_as(
            "SELECT deploy_token_id, image_override FROM compose_deployments WHERE project_id = $1",
        )
        .bind(w.raw)
        .fetch_one(&w.state.db)
        .await
        .unwrap();
        assert_eq!(token_of_row, Some(token_id));
        assert_eq!(image, None);

        // Listing shows the prefix, name, and last use, nothing else.
        let (status, list) = call(
            &w.router,
            Auth::Cookie(&w.admin_cookie),
            Method::GET,
            &format!("/api/compose-projects/{}/deploy-tokens", w.raw),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(list[0]["name"], "github actions");
        assert!(list[0]["prefix"].as_str().unwrap().len() == 12);
        assert!(list[0]["last_used_at"].is_string(), "use is recorded");
        assert!(list[0].get("secret_hash").is_none() && list[0].get("token").is_none());

        // The deploy shows up in the audit log as a token action.
        let audit: Vec<(String, Value)> = sqlx::query_as(
            "SELECT actor_kind, metadata FROM audit_log \
             WHERE action IN ('create_deploy_token', 'deploy_compose_project') \
               AND metadata->>'deploy_token_id' = $1 ORDER BY action",
        )
        .bind(token_id.to_string())
        .fetch_all(&w.state.db)
        .await
        .unwrap();
        assert_eq!(audit.len(), 2);
        assert_eq!(audit[0].0, "user");
        assert_eq!(audit[1].0, "deploy_token");

        // The secret is in none of: list, audit, deployment rows, hashes.
        let everything = [
            list.to_string(),
            json!(audit).to_string(),
            deployment.to_string(),
            sqlx::query_scalar::<_, String>(
                "SELECT coalesce(string_agg(d::text, ' '), '') FROM compose_deployments d WHERE project_id = $1",
            )
            .bind(w.raw)
            .fetch_one(&w.state.db)
            .await
            .unwrap(),
            sqlx::query_scalar::<_, String>("SELECT secret_hash FROM deploy_tokens WHERE id = $1")
                .bind(token_id)
                .fetch_one(&w.state.db)
                .await
                .unwrap(),
        ]
        .join(" ");
        assert!(!everything.contains(&secret));
        assert!(!everything.contains(&token));
    }

    #[tokio::test]
    async fn bad_tokens_are_refused_with_401_and_nothing_is_queued() {
        let w = world().await;
        let (token_id, token) = mint(&w, w.raw, "ci").await;
        let (prefix, secret) = tokens::parse(&token).unwrap();
        let wrong_secret = format!("scd_{prefix}_{}", "A".repeat(secret.len()));
        let unknown_prefix = format!("scd_{}_{secret}", "0".repeat(12));
        let key = crate::auth::api_keys::generate().unwrap().token;

        for presented in [
            wrong_secret.as_str(),
            unknown_prefix.as_str(),
            key.as_str(),
            "scd_",
            "garbage",
        ] {
            let (status, _) = deploy_with(&w, presented, None).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{presented}");
        }
        let (status, _) = call(
            &w.router,
            Auth::None,
            Method::POST,
            "/api/deploy-tokens/deploy",
            None,
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        // A session cookie is not a deploy token.
        let (status, _) = call(
            &w.router,
            Auth::Cookie(&w.admin_cookie),
            Method::POST,
            "/api/deploy-tokens/deploy",
            None,
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        // Authentication comes before the body is looked at.
        let (status, _) = deploy_with(&w, &wrong_secret, Some("{not json")).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(queued(&w, w.raw).await, 0);

        // The token itself works, then stops the moment it is revoked, even
        // though its secret was just verified (and so is cached).
        assert_eq!(deploy_with(&w, &token, None).await.0, StatusCode::ACCEPTED);
        let (status, _) = call(
            &w.router,
            Auth::Cookie(&w.admin_cookie),
            Method::DELETE,
            &format!("/api/compose-projects/{}/deploy-tokens/{token_id}", w.raw),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        assert_eq!(
            deploy_with(&w, &token, None).await.0,
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(queued(&w, w.raw).await, 1);

        // An expired token is refused the same way.
        let (expiring, expiring_token) = mint(&w, w.raw, "short").await;
        assert_eq!(
            deploy_with(&w, &expiring_token, None).await.0,
            StatusCode::ACCEPTED
        );
        sqlx::query(
            "UPDATE deploy_tokens SET expires_at = now() - interval '1 second' WHERE id = $1",
        )
        .bind(expiring)
        .execute(&w.state.db)
        .await
        .unwrap();
        assert_eq!(
            deploy_with(&w, &expiring_token, None).await.0,
            StatusCode::UNAUTHORIZED
        );

        // A deploy token is not a credential anywhere else.
        for uri in [
            format!("/api/compose-projects/{}", w.raw),
            "/api/compose-projects".to_string(),
            "/api/projects".to_string(),
        ] {
            let (status, _) = call(&w.router, Auth::Bearer(&token), Method::GET, &uri, None).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{uri}");
        }
    }

    /// The token decides the service; naming another one is refused, and one
    /// service's token cannot be managed through another service's path.
    #[tokio::test]
    async fn a_token_cannot_reach_another_service() {
        let w = world().await;
        let (token_id, token) = mint(&w, w.raw, "ci").await;

        let wrong = json!({ "service_id": w.other }).to_string();
        let (status, _) = deploy_with(&w, &token, Some(&wrong)).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(queued(&w, w.other).await + queued(&w, w.raw).await, 0);
        let right = json!({ "service_id": w.raw }).to_string();
        assert_eq!(
            deploy_with(&w, &token, Some(&right)).await.0,
            StatusCode::ACCEPTED
        );
        assert_eq!(queued(&w, w.other).await, 0);

        // Token ids are scoped to the service in the path.
        let (status, _) = call(
            &w.router,
            Auth::Cookie(&w.admin_cookie),
            Method::DELETE,
            &format!("/api/compose-projects/{}/deploy-tokens/{token_id}", w.other),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(deploy_with(&w, &token, None).await.0, StatusCode::ACCEPTED);
        let (_, others) = call(
            &w.router,
            Auth::Cookie(&w.admin_cookie),
            Method::GET,
            &format!("/api/compose-projects/{}/deploy-tokens", w.other),
            None,
        )
        .await;
        assert_eq!(others, json!([]));
    }

    #[tokio::test]
    async fn the_request_body_is_strict() {
        let w = world().await;
        let (_, raw_token) = mint(&w, w.raw, "raw").await;
        let (_, app_token) = mint(&w, w.image_app, "app").await;

        for (token, body) in [
            // No branch/commit selection, and nothing unknown is ignored.
            (&raw_token, r#"{"branch": "main"}"#),
            (&raw_token, r#"{"commit": "abc"}"#),
            (&raw_token, "{not json"),
            (&raw_token, "[]"),
            // An image only makes sense for an image application...
            (&raw_token, r#"{"image": "nginx:1.27"}"#),
            // ...and must pass the same validation as a stored image.
            (&app_token, r#"{"image": ""}"#),
            (&app_token, r#"{"image": "Bad Image"}"#),
            (&app_token, r#"{"image": "-v /:/host alpine"}"#),
            (&app_token, r#"{"image": "user:pass@evil.example/app:1"}"#),
            // ...and may only change the tag or digest of the service's own
            // image (`ghcr.io/acme/shop`), never the repository.
            (&app_token, r#"{"image": "evil.example/x:1"}"#),
            (&app_token, r#"{"image": "ghcr.io/acme/other:1"}"#),
            (&app_token, r#"{"image": "ghcr.io/acme/shop/sub:1"}"#),
            (&app_token, r#"{"image": "shop:2.0"}"#),
        ] {
            let (status, _) = deploy_with(&w, token, Some(body)).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        }
        assert_eq!(queued(&w, w.raw).await + queued(&w, w.image_app).await, 0);

        // Empty and whitespace-only bodies deploy as stored.
        assert_eq!(
            deploy_with(&w, &raw_token, None).await.0,
            StatusCode::ACCEPTED
        );
        assert_eq!(
            deploy_with(&w, &raw_token, Some("  \n")).await.0,
            StatusCode::ACCEPTED
        );

        // A valid image is kept on the deployment row, not on the service.
        let (status, _) = deploy_with(
            &w,
            &app_token,
            Some(r#"{"image": "ghcr.io/acme/shop:2.0"}"#),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED);
        let image: Option<String> = sqlx::query_scalar(
            "SELECT image_override FROM compose_deployments WHERE project_id = $1",
        )
        .bind(w.image_app)
        .fetch_one(&w.state.db)
        .await
        .unwrap();
        assert_eq!(image.as_deref(), Some("ghcr.io/acme/shop:2.0"));
        // ...and the deployment history shows it, so what ran is visible.
        let listed = db::compose_projects::list_deployments(&w.state.db, w.image_app)
            .await
            .unwrap();
        assert_eq!(
            listed[0].image_override.as_deref(),
            Some("ghcr.io/acme/shop:2.0")
        );
        let stored = db::compose_projects::find_by_id(&w.state.db, w.image_app)
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(
            &stored.source,
            ComposeSource::Application(spec)
                if matches!(&spec.build, panel_core::types::ApplicationBuild::Image { image } if image == "ghcr.io/acme/shop:1.0")
        ));

        // A digest of the same repository, and the bare repository, are fine.
        let by_digest = format!(
            r#"{{"image": "ghcr.io/acme/shop@sha256:{}"}}"#,
            "c".repeat(64)
        );
        assert_eq!(
            deploy_with(&w, &app_token, Some(&by_digest)).await.0,
            StatusCode::ACCEPTED
        );
        assert_eq!(
            deploy_with(&w, &app_token, Some(r#"{"image": "ghcr.io/acme/shop"}"#))
                .await
                .0,
            StatusCode::ACCEPTED
        );
    }

    /// Deploying is not choosing what runs: a `deployer` (who has neither
    /// `services:create` nor `services:update`) cannot use a token to start
    /// another image with the service's variables, volumes and domain.
    #[tokio::test]
    async fn a_deployer_cannot_point_a_token_at_another_image() {
        let w = world().await;
        let deployer = test_support::user(&w.state.db, false).await;
        bind(&w, deployer.id, "deployer").await;
        let cookie = test_support::session_cookie(&w.state, deployer.id).await;
        let (status, created) = call(
            &w.router,
            Auth::Cookie(&cookie),
            Method::POST,
            &format!("/api/compose-projects/{}/deploy-tokens", w.image_app),
            Some(r#"{"name": "mine"}"#),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{created}");
        let token = created["token"].as_str().unwrap().to_string();

        for image in [
            "evil.example/x:1",
            "ghcr.io/acme/other:1",
            "docker.io/library/alpine:3",
            "alpine",
        ] {
            let body = json!({ "image": image }).to_string();
            let (status, error) = deploy_with(&w, &token, Some(&body)).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{image}: {error}");
        }
        assert_eq!(queued(&w, w.image_app).await, 0, "nothing was queued");

        // What the token is for still works: a new tag of the same image.
        let (status, _) =
            deploy_with(&w, &token, Some(r#"{"image": "ghcr.io/acme/shop:2.0"}"#)).await;
        assert_eq!(status, StatusCode::ACCEPTED);
        assert_eq!(queued(&w, w.image_app).await, 1);
    }

    #[tokio::test]
    async fn queued_deployments_are_capped_and_tokens_are_limited() {
        // Other tests claim queued rows from the shared table; this one
        // counts them, so it takes the same lock they do.
        let _serial = test_support::QUEUE_TESTS.lock().await;
        let w = world().await;
        let (_, token) = mint(&w, w.raw, "ci").await;
        for _ in 0..MAX_QUEUED {
            assert_eq!(deploy_with(&w, &token, None).await.0, StatusCode::ACCEPTED);
        }
        assert_eq!(deploy_with(&w, &token, None).await.0, StatusCode::CONFLICT);
        assert_eq!(queued(&w, w.raw).await, MAX_QUEUED);

        for n in 1..db::deploy_tokens::MAX_ACTIVE_PER_SERVICE {
            mint(&w, w.other, &format!("t{n}")).await;
        }
        mint(&w, w.other, "last").await;
        let (status, _) = call(
            &w.router,
            Auth::Cookie(&w.admin_cookie),
            Method::POST,
            &format!("/api/compose-projects/{}/deploy-tokens", w.other),
            Some(r#"{"name": "one too many"}"#),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
    }

    #[tokio::test]
    async fn creating_a_token_validates_its_input() {
        let w = world().await;
        let url = format!("/api/compose-projects/{}/deploy-tokens", w.raw);
        for body in [
            r#"{"name": ""}"#.to_string(),
            r#"{"name": "   "}"#.to_string(),
            json!({ "name": "x".repeat(101) }).to_string(),
            r#"{"name": "x", "expires_in_days": 0}"#.to_string(),
            r#"{"name": "x", "expires_in_days": 4000}"#.to_string(),
        ] {
            let (status, _) = call(
                &w.router,
                Auth::Cookie(&w.admin_cookie),
                Method::POST,
                &url,
                Some(&body),
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        }
        let (status, created) = call(
            &w.router,
            Auth::Cookie(&w.admin_cookie),
            Method::POST,
            &url,
            Some(r#"{"name": " nightly ", "expires_in_days": 30}"#),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        assert_eq!(created["deploy_token"]["name"], "nightly");
        assert!(created["deploy_token"]["expires_at"].is_string());

        // Database services deploy through their own flow.
        let database = Uuid::new_v4();
        let slug = format!("d{}", &Uuid::new_v4().simple().to_string()[..10]);
        sqlx::query(
            "INSERT INTO compose_projects (id, name, slug, owner_user_id, source, environment_id) \
             SELECT $1, $2, $2, owner_user_id, \
                    '{\"kind\":\"database\",\"engine\":\"postgres\",\"version\":\"16\",\"database_name\":\"app\",\"username\":\"app\"}', environment_id \
             FROM compose_projects WHERE id = $3",
        )
        .bind(database)
        .bind(&slug)
        .bind(w.raw)
        .execute(&w.state.db)
        .await
        .unwrap();
        let (status, _) = call(
            &w.router,
            Auth::Cookie(&w.admin_cookie),
            Method::POST,
            &format!("/api/compose-projects/{database}/deploy-tokens"),
            Some(r#"{"name": "db"}"#),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }

    /// Managing tokens needs `services:deploy` on the service's environment,
    /// a session, and nothing a key or a read-only role holds.
    #[tokio::test]
    async fn managing_tokens_needs_deploy_on_that_service() {
        let w = world().await;
        let (token_id, _) = mint(&w, w.raw, "existing").await;
        let uri = format!("/api/compose-projects/{}/deploy-tokens", w.raw);
        let new = Some(r#"{"name": "x"}"#);

        let reader = test_support::user(&w.state.db, false).await;
        bind(&w, reader.id, "viewer").await;
        let reader_cookie = test_support::session_cookie(&w.state, reader.id).await;
        let deployer = test_support::user(&w.state.db, false).await;
        bind(&w, deployer.id, "deployer").await;
        let deployer_cookie = test_support::session_cookie(&w.state, deployer.id).await;
        let stranger = test_support::user(&w.state.db, false).await;
        let stranger_cookie = test_support::session_cookie(&w.state, stranger.id).await;

        for cookie in [&reader_cookie, &stranger_cookie] {
            for (method, uri, body) in [
                (Method::GET, uri.clone(), None),
                (Method::POST, uri.clone(), new),
                (Method::DELETE, format!("{uri}/{token_id}"), None),
            ] {
                let (status, _) =
                    call(&w.router, Auth::Cookie(cookie), method.clone(), &uri, body).await;
                assert_eq!(status, StatusCode::FORBIDDEN, "{method} {uri}");
            }
        }
        let (status, _) = call(&w.router, Auth::None, Method::GET, &uri, None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);

        let (status, created) = call(
            &w.router,
            Auth::Cookie(&deployer_cookie),
            Method::POST,
            &uri,
            new,
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{created}");

        // An API key with `services:deploy` can list and revoke, but not
        // mint a token that would outlive it.
        let key = crate::auth::api_keys::generate().unwrap();
        db::api_keys::insert(
            &w.state.db,
            Uuid::new_v4(),
            deployer.id,
            "ci key",
            &key.prefix,
            &key.secret_hash,
            &[panel_core::rbac::Grant {
                permission: Permission::ServicesDeploy,
                scope: Scope::Global,
            }],
            None,
        )
        .await
        .unwrap();
        let (status, _) = call(&w.router, Auth::Bearer(&key.token), Method::POST, &uri, new).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let (status, _) = call(&w.router, Auth::Bearer(&key.token), Method::GET, &uri, None).await;
        assert_eq!(status, StatusCode::OK);
        let (status, _) = call(
            &w.router,
            Auth::Bearer(&key.token),
            Method::DELETE,
            &format!("{uri}/{token_id}"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
    }

    async fn bind(w: &World, user: Uuid, role: &str) {
        let role = db::rbac::role_id_by_name(&w.state.db, role)
            .await
            .unwrap()
            .unwrap();
        db::rbac::create_binding(
            &w.state.db,
            user,
            role,
            Scope::Environment {
                project_id: w.project,
                environment_id: w.environment,
            },
            None,
        )
        .await
        .unwrap();
    }
}
