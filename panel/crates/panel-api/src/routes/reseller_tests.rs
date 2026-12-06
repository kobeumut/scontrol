//! Acceptance tests of the reseller model through the real router against
//! PostgreSQL: tenant isolation on every surface (REST and MCP), the quota
//! race, placement by capacity and pool, metering, and the migration.

use crate::db;
use crate::state::AppState;
use crate::test_support;
use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use chrono::{Duration, Utc};
use panel_core::adapters::mock::MockAdapter;
use panel_core::billing::{hour_floor, Month};
use serde_json::{json, Value};
use std::sync::Arc;
use tower::ServiceExt;
use uuid::Uuid;

/// Tests that move the metering cursor share one table row.
static BILLING: once_cell::sync::Lazy<tokio::sync::Mutex<()>> =
    once_cell::sync::Lazy::new(|| tokio::sync::Mutex::new(()));

#[derive(Clone, Copy)]
enum Auth<'a> {
    Cookie(&'a str),
    Bearer(&'a str),
}

async fn call(
    router: &axum::Router,
    auth: Auth<'_>,
    method: Method,
    uri: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut request = Request::builder().method(method).uri(uri);
    request = match auth {
        Auth::Cookie(cookie) => request.header("cookie", cookie),
        Auth::Bearer(token) => request.header("authorization", format!("Bearer {token}")),
    };
    if body.is_some() {
        request = request.header("content-type", "application/json");
    }
    let request = request
        .body(body.map_or_else(Body::empty, |b| Body::from(b.to_string())))
        .unwrap();
    let response = router.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), 4 << 20)
        .await
        .unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

fn unique(prefix: &str) -> String {
    format!("{prefix}{}", &Uuid::new_v4().simple().to_string()[..10])
}

fn id_of(value: &Value) -> Uuid {
    value["id"].as_str().unwrap().parse().unwrap()
}

struct Stack {
    state: AppState,
    /// The mock agent of this host.
    adapter: Arc<MockAdapter>,
    router: axum::Router,
    admin: String,
    /// Keeps this test's servers `online` (see `test_support::SERVER_STATUS`).
    _servers: tokio::sync::RwLockReadGuard<'static, ()>,
}

async fn stack() -> Stack {
    let servers = test_support::SERVER_STATUS.read().await;
    let pool = test_support::test_pool().await;
    let adapter = Arc::new(MockAdapter::new());
    let state = test_support::app_state(pool.clone(), adapter.clone());
    let admin = test_support::user(&pool, true).await;
    Stack {
        admin: test_support::session_cookie(&state, admin.id).await,
        router: crate::routes::build_router(state.clone()),
        state,
        adapter,
        _servers: servers,
    }
}

impl Stack {
    async fn ok(&self, auth: &str, method: Method, uri: &str, body: Option<Value>) -> Value {
        let (status, value) = call(&self.router, Auth::Cookie(auth), method, uri, body).await;
        assert!(status.is_success(), "{uri}: {status} {value}");
        value
    }

    /// An online Docker server offering `capacity_mb`, with no agent behind
    /// it (these tests never deploy).
    async fn server(&self, capacity_mb: Option<i32>) -> Uuid {
        let id = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO servers (id, name, transport, address, status, docker, capacity_memory_mb)
             VALUES ($1, $2, 'ssh_socket', $3, 'online', TRUE, $4)",
        )
        .bind(id)
        .bind(unique("srv-"))
        .bind(format!("/run/scontrol/remote/{id}.sock"))
        .bind(capacity_mb)
        .execute(&self.state.db)
        .await
        .unwrap();
        id
    }

    async fn pool(&self, servers: &[Uuid]) -> Uuid {
        let pool = self
            .ok(
                &self.admin,
                Method::POST,
                "/api/pools",
                Some(json!({ "name": unique("pool ") })),
            )
            .await;
        let id = id_of(&pool);
        self.ok(
            &self.admin,
            Method::PUT,
            &format!("/api/pools/{id}/servers"),
            Some(json!({ "server_ids": servers })),
        )
        .await;
        id
    }

    /// A reseller with access to `pools` at `wholesale` micros per
    /// unit-hour; returns its id and session cookie.
    async fn reseller(&self, pools: &[Uuid], wholesale: i64) -> (Uuid, String) {
        let account = self
            .ok(
                &self.admin,
                Method::POST,
                "/api/customers",
                Some(json!({
                    "username": unique("r"),
                    "email": format!("{}@example.com", Uuid::new_v4()),
                    "password": "correct horse battery",
                    "account_kind": "reseller",
                })),
            )
            .await;
        let id = id_of(&account);
        for pool in pools {
            self.ok(
                &self.admin,
                Method::PUT,
                &format!("/api/pools/{pool}/resellers/{id}"),
                Some(json!({ "unit_price_micros": wholesale })),
            )
            .await;
        }
        (id, test_support::session_cookie(&self.state, id).await)
    }

    async fn plan(&self, seller: &str, pools: &[Uuid], max_units: i32, price: i64) -> Uuid {
        let plan = self
            .ok(
                seller,
                Method::POST,
                "/api/plans",
                Some(json!({
                    "name": unique("plan "),
                    "max_units": max_units,
                    "max_services": 50,
                    "max_projects": 5,
                    "unit_price_micros": price,
                    "pool_ids": pools,
                })),
            )
            .await;
        id_of(&plan)
    }

    async fn customer(&self, seller: &str, plan: Option<Uuid>) -> (Uuid, String) {
        let account = self
            .ok(
                seller,
                Method::POST,
                "/api/customers",
                Some(json!({
                    "username": unique("c"),
                    "email": format!("{}@example.com", Uuid::new_v4()),
                    "password": "correct horse battery",
                    "plan_id": plan,
                })),
            )
            .await;
        let id = id_of(&account);
        (id, test_support::session_cookie(&self.state, id).await)
    }

    /// A project created by `owner`; returns `(project, environment)`.
    async fn project(&self, owner: &str) -> (Uuid, Uuid) {
        let slug = unique("p");
        let project = self
            .ok(
                owner,
                Method::POST,
                "/api/projects",
                Some(json!({ "name": slug, "slug": slug })),
            )
            .await;
        (
            id_of(&project),
            project["environments"][0]["id"]
                .as_str()
                .unwrap()
                .parse()
                .unwrap(),
        )
    }

    async fn create_service(
        &self,
        auth: Auth<'_>,
        environment: Uuid,
        extra: Value,
    ) -> (StatusCode, Value) {
        let slug = unique("s");
        let mut body = json!({
            "name": slug,
            "slug": slug,
            "environment_id": environment,
            "source": { "kind": "raw", "compose_yaml": "services:\n  web:\n    image: nginx:1.27\n" },
            "deploy": false,
        });
        for (key, value) in extra.as_object().unwrap() {
            body[key] = value.clone();
        }
        call(
            &self.router,
            auth,
            Method::POST,
            "/api/compose-projects",
            Some(body),
        )
        .await
    }

    async fn service(&self, owner: &str, environment: Uuid, memory_mb: u32) -> Uuid {
        let (status, created) = self
            .create_service(
                Auth::Cookie(owner),
                environment,
                json!({ "memory_mb": memory_mb }),
            )
            .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{created}");
        id_of(&created["project"])
    }
}

/// Gives a platform user from before the reseller model the built-in
/// `admin` role globally, so it can create projects and services.
async fn grant_everything(stack: &Stack, user: Uuid) {
    let role = db::rbac::role_id_by_name(&stack.state.db, "admin")
        .await
        .unwrap()
        .unwrap();
    db::rbac::create_binding(
        &stack.state.db,
        user,
        role,
        panel_core::rbac::Scope::Global,
        None,
    )
    .await
    .unwrap();
}

/// One reseller with a pool of one server, a plan, a customer, a project
/// and a service.
struct Tenant {
    reseller: Uuid,
    reseller_cookie: String,
    pool: Uuid,
    server: Uuid,
    plan: Uuid,
    customer: Uuid,
    customer_cookie: String,
    project: Uuid,
    environment: Uuid,
    service: Uuid,
}

async fn tenant(stack: &Stack) -> Tenant {
    let server = stack.server(Some(8192)).await;
    let pool = stack.pool(&[server]).await;
    let (reseller, reseller_cookie) = stack.reseller(&[pool], 1000).await;
    let plan = stack.plan(&reseller_cookie, &[pool], 16, 4000).await;
    let (customer, customer_cookie) = stack.customer(&reseller_cookie, Some(plan)).await;
    let (project, environment) = stack.project(&customer_cookie).await;
    let service = stack.service(&customer_cookie, environment, 256).await;
    Tenant {
        reseller,
        reseller_cookie,
        pool,
        server,
        plan,
        customer,
        customer_cookie,
        project,
        environment,
        service,
    }
}

fn tool(name: &str, arguments: Value) -> Value {
    json!({
        "jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": { "name": name, "arguments": arguments },
    })
}

/// Whether `text` mentions any of B's identifiers.
fn leaks(value: &Value, b: &Tenant) -> bool {
    let text = value.to_string();
    [
        b.reseller,
        b.pool,
        b.server,
        b.plan,
        b.customer,
        b.project,
        b.environment,
        b.service,
    ]
    .iter()
    .any(|id| text.contains(&id.to_string()))
}

#[tokio::test]
async fn a_tenant_never_sees_or_changes_another_tenant() {
    let stack = stack().await;
    let a = tenant(&stack).await;
    let b = tenant(&stack).await;

    // A reseller cannot mint a key that reaches beyond its tenant: global
    // grants of per-project or platform permissions are refused outright.
    for permission in [
        "services:read",
        "servers:read",
        "pools:manage",
        "servers:manage",
    ] {
        let (status, answer) = call(
            &stack.router,
            Auth::Cookie(&a.reseller_cookie),
            Method::POST,
            "/api/api-keys",
            Some(json!({
                "name": "too-wide",
                "grants": [{ "permission": permission, "scope": { "kind": "global" } }],
            })),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{permission}: {answer}");
    }
    let (status, _) = call(
        &stack.router,
        Auth::Cookie(&a.reseller_cookie),
        Method::POST,
        "/api/api-keys",
        Some(json!({
            "name": "other-tenant",
            "grants": [{ "permission": "services:read", "scope": { "kind": "project", "project_id": b.project } }],
        })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    // An API key of reseller A with everything a reseller can give a key.
    let own = json!({ "kind": "project", "project_id": a.project });
    let key = stack
        .ok(
            &a.reseller_cookie,
            Method::POST,
            "/api/api-keys",
            Some(json!({
                "name": "automation",
                "grants": [
                    { "permission": "customers:manage", "scope": { "kind": "global" } },
                    { "permission": "plans:manage", "scope": { "kind": "global" } },
                    { "permission": "billing:read", "scope": { "kind": "global" } },
                    { "permission": "projects:create", "scope": { "kind": "global" } },
                    { "permission": "projects:read", "scope": own },
                    { "permission": "services:read", "scope": own },
                    { "permission": "services:deploy", "scope": own },
                    { "permission": "services:delete", "scope": own },
                ],
            })),
        )
        .await;
    let key = key["token"].as_str().unwrap().to_string();

    // The worst misconfiguration: an admin binds the built-in `admin` role
    // globally to A's customer. It still ends at A's tenant.
    let admin_role = db::rbac::role_id_by_name(&stack.state.db, "admin")
        .await
        .unwrap()
        .unwrap();
    db::rbac::create_binding(
        &stack.state.db,
        a.customer,
        admin_role,
        panel_core::rbac::Scope::Global,
        None,
    )
    .await
    .unwrap();

    // A second customer of the same reseller, with a project and service of
    // its own: to the misbound customer it is as foreign as tenant B.
    let (sibling, sibling_cookie) = stack.customer(&a.reseller_cookie, Some(a.plan)).await;
    let (sibling_project, sibling_environment) = stack.project(&sibling_cookie).await;
    let sibling_service = stack
        .service(&sibling_cookie, sibling_environment, 128)
        .await;
    for (method, uri, body) in [
        (
            Method::GET,
            format!("/api/projects/{sibling_project}"),
            None,
        ),
        (
            Method::DELETE,
            format!("/api/projects/{sibling_project}"),
            None,
        ),
        (
            Method::GET,
            format!("/api/projects/{sibling_project}/variables"),
            None,
        ),
        (
            Method::GET,
            format!("/api/projects/{sibling_project}/environments/{sibling_environment}/summary"),
            None,
        ),
        (
            Method::GET,
            format!("/api/compose-projects/{sibling_service}"),
            None,
        ),
        (
            Method::GET,
            format!("/api/compose-projects/{sibling_service}/variables"),
            None,
        ),
        (
            Method::POST,
            format!("/api/compose-projects/{sibling_service}/deploy"),
            None,
        ),
        (
            Method::DELETE,
            format!("/api/compose-projects/{sibling_service}"),
            None,
        ),
        (
            Method::PUT,
            format!("/api/compose-projects/{sibling_service}/resources"),
            Some(json!({ "memory_mb": 256 })),
        ),
        (
            Method::GET,
            format!("/api/billing/statement?user_id={sibling}"),
            None,
        ),
        (
            Method::PATCH,
            format!("/api/customers/{sibling}"),
            Some(json!({ "suspended": true })),
        ),
    ] {
        let (status, answer) = call(
            &stack.router,
            Auth::Cookie(&a.customer_cookie),
            method.clone(),
            &uri,
            body,
        )
        .await;
        assert!(
            matches!(status, StatusCode::FORBIDDEN | StatusCode::NOT_FOUND),
            "sibling {method} {uri}: {status} {answer}"
        );
        for id in [
            sibling,
            sibling_project,
            sibling_environment,
            sibling_service,
        ] {
            assert!(!answer.to_string().contains(&id.to_string()), "{uri} leaks");
        }
    }
    for uri in ["/api/projects", "/api/compose-projects"] {
        let (status, listed) = call(
            &stack.router,
            Auth::Cookie(&a.customer_cookie),
            Method::GET,
            uri,
            None,
        )
        .await;
        let listed = listed.to_string();
        assert!(
            listed.contains(&a.project.to_string()) || listed.contains(&a.service.to_string()),
            "{uri}: {status} {}",
            &listed[..listed.len().min(500)]
        );
        for id in [sibling_project, sibling_service] {
            assert!(!listed.contains(&id.to_string()), "{uri} lists a sibling's");
        }
    }
    let (_, answer) = call(
        &stack.router,
        Auth::Cookie(&a.customer_cookie),
        Method::POST,
        "/api/mcp",
        Some(tool(
            "compose_project_logs",
            json!({ "project_id": sibling_service }),
        )),
    )
    .await;
    assert_eq!(answer["result"]["isError"], true, "{answer}");
    let (status, _) = stack
        .create_service(
            Auth::Cookie(&a.customer_cookie),
            sibling_environment,
            json!({}),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    // The reseller still reaches both customers.
    let (status, _) = call(
        &stack.router,
        Auth::Cookie(&a.reseller_cookie),
        Method::GET,
        &format!("/api/compose-projects/{sibling_service}"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let callers = [
        ("reseller", Auth::Cookie(&a.reseller_cookie)),
        ("customer", Auth::Cookie(&a.customer_cookie)),
        ("key", Auth::Bearer(&key)),
    ];
    for (who, auth) in callers {
        // Lists show nothing of B.
        for uri in [
            "/api/projects",
            "/api/compose-projects",
            "/api/pools/available",
            "/api/access/me",
            "/api/billing/account",
            "/api/billing/statement",
        ] {
            let (status, listed) = call(&stack.router, auth, Method::GET, uri, None).await;
            assert!(
                status.is_success() || status == StatusCode::FORBIDDEN,
                "{who} {uri}: {status}"
            );
            assert!(!leaks(&listed, &b), "{who} {uri} leaks: {listed}");
        }
        for uri in ["/api/customers", "/api/plans", "/api/billing/summary"] {
            let (_, listed) = call(&stack.router, auth, Method::GET, uri, None).await;
            assert!(!leaks(&listed, &b), "{who} {uri} leaks: {listed}");
        }

        // Nothing of B can be read or changed by id. Every answer is a
        // refusal and none carries B's data.
        let project = b.project;
        let environment = b.environment;
        let service = b.service;
        let requests: Vec<(Method, String, Option<Value>)> = vec![
            (Method::GET, format!("/api/projects/{project}"), None),
            (
                Method::PATCH,
                format!("/api/projects/{project}"),
                Some(json!({ "name": "x" })),
            ),
            (Method::DELETE, format!("/api/projects/{project}"), None),
            (
                Method::GET,
                format!("/api/projects/{project}/variables"),
                None,
            ),
            (
                Method::POST,
                format!("/api/projects/{project}/environments"),
                Some(json!({ "name": "x" })),
            ),
            (
                Method::GET,
                format!("/api/projects/{project}/environments/{environment}/summary"),
                None,
            ),
            (
                Method::POST,
                format!("/api/projects/{project}/environments/{environment}/stop"),
                None,
            ),
            (
                Method::POST,
                format!("/api/projects/{project}/environments/{environment}/clone"),
                Some(json!({ "name": "copy" })),
            ),
            (
                Method::GET,
                format!("/api/compose-projects/{service}"),
                None,
            ),
            (
                Method::PATCH,
                format!("/api/compose-projects/{service}"),
                Some(json!({ "description": "x" })),
            ),
            (
                Method::DELETE,
                format!("/api/compose-projects/{service}"),
                None,
            ),
            (
                Method::POST,
                format!("/api/compose-projects/{service}/deploy"),
                None,
            ),
            (
                Method::POST,
                format!("/api/compose-projects/{service}/stop"),
                None,
            ),
            (
                Method::GET,
                format!("/api/compose-projects/{service}/variables"),
                None,
            ),
            (
                Method::GET,
                format!("/api/compose-projects/{service}/deployments"),
                None,
            ),
            (
                Method::GET,
                format!("/api/compose-projects/{service}/deploy-tokens"),
                None,
            ),
            (
                Method::PUT,
                format!("/api/compose-projects/{service}/resources"),
                Some(json!({ "memory_mb": 128 })),
            ),
            (
                Method::PATCH,
                format!("/api/customers/{}", b.customer),
                Some(json!({ "suspended": true })),
            ),
            (
                Method::PATCH,
                format!("/api/customers/{}", b.reseller),
                Some(json!({ "suspended": true })),
            ),
            (
                Method::DELETE,
                format!("/api/customers/{}", b.customer),
                None,
            ),
            (
                Method::GET,
                format!("/api/customers/{}/credits", b.customer),
                None,
            ),
            (
                Method::POST,
                format!("/api/customers/{}/credits", b.customer),
                Some(json!({ "amount_minor": 100 })),
            ),
            (
                Method::PUT,
                format!("/api/plans/{}", b.plan),
                Some(
                    json!({ "name": "x", "max_units": 999, "max_services": 9, "max_projects": 9 }),
                ),
            ),
            (Method::DELETE, format!("/api/plans/{}", b.plan), None),
            (
                Method::GET,
                format!("/api/billing/statement?user_id={}", b.customer),
                None,
            ),
            (
                Method::GET,
                format!("/api/billing/summary?reseller_id={}", b.reseller),
                None,
            ),
            (Method::GET, "/api/billing/resellers".into(), None),
            (Method::GET, "/api/servers".into(), None),
            (Method::GET, format!("/api/servers/{}", b.server), None),
            (Method::GET, "/api/pools".into(), None),
            (
                Method::PUT,
                format!("/api/pools/{}/servers", b.pool),
                Some(json!({ "server_ids": [] })),
            ),
            (
                Method::PUT,
                format!("/api/pools/{}/resellers/{}", b.pool, a.reseller),
                Some(json!({ "unit_price_micros": 0 })),
            ),
            (Method::GET, "/api/access/users".into(), None),
            (Method::GET, "/api/access/bindings".into(), None),
            (Method::GET, "/api/admin/users".into(), None),
            (Method::GET, "/api/sites".into(), None),
            (Method::GET, "/api/observability/requests".into(), None),
        ];
        for (method, uri, body) in requests {
            let (status, answer) = call(&stack.router, auth, method.clone(), &uri, body).await;
            assert!(
                matches!(
                    status,
                    StatusCode::FORBIDDEN | StatusCode::NOT_FOUND | StatusCode::BAD_REQUEST
                ),
                "{who} {method} {uri}: {status} {answer}"
            );
            assert!(!leaks(&answer, &b), "{who} {method} {uri} leaks: {answer}");
        }

        // Nothing can be created inside B, or on B's server or pool.
        let (status, answer) = stack.create_service(auth, b.environment, json!({})).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{who}: {answer}");
        for extra in [
            json!({ "server_id": b.server }),
            json!({ "pool_id": b.pool }),
        ] {
            let (status, answer) = stack.create_service(auth, a.environment, extra).await;
            assert!(
                matches!(status, StatusCode::BAD_REQUEST | StatusCode::FORBIDDEN),
                "{who}: {status} {answer}"
            );
        }
        // The platform's registries and GitHub Apps are not a tenant's to use.
        let (status, answer) = stack
            .create_service(
                auth,
                a.environment,
                json!({ "registry_id": Uuid::new_v4() }),
            )
            .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{who}: {answer}");
        // A plan of B cannot be handed to A's customer, nor B's pool put in
        // A's plan.
        let (status, _) = call(
            &stack.router,
            auth,
            Method::PATCH,
            &format!("/api/customers/{}", a.customer),
            Some(json!({ "plan_id": b.plan })),
        )
        .await;
        assert!(
            matches!(status, StatusCode::BAD_REQUEST | StatusCode::FORBIDDEN),
            "{who}: {status}"
        );
        let (status, _) = call(
            &stack.router,
            auth,
            Method::POST,
            "/api/plans",
            Some(json!({ "name": unique("x"), "max_units": 1, "max_services": 1, "max_projects": 1, "pool_ids": [b.pool] })),
        )
        .await;
        assert!(
            matches!(status, StatusCode::BAD_REQUEST | StatusCode::FORBIDDEN),
            "{who}: {status}"
        );

        // MCP uses the same authority.
        let (_, listed) = call(
            &stack.router,
            auth,
            Method::POST,
            "/api/mcp",
            Some(tool("list_compose_projects", json!({}))),
        )
        .await;
        assert!(!leaks(&listed, &b), "{who} MCP list leaks: {listed}");
        for (name, arguments) in [
            (
                "compose_project_services",
                json!({ "project_id": b.service }),
            ),
            ("compose_project_logs", json!({ "project_id": b.service })),
            ("deploy_compose_project", json!({ "project_id": b.service })),
            (
                "environment_summary",
                json!({ "environment_id": b.environment }),
            ),
            (
                "stop_environment",
                json!({ "environment_id": b.environment }),
            ),
            ("list_sites", json!({})),
            (
                "apply_firewall_rule",
                json!({ "port": 8080, "protocol": "tcp", "action": "allow" }),
            ),
        ] {
            let (_, answer) = call(
                &stack.router,
                auth,
                Method::POST,
                "/api/mcp",
                Some(tool(name, arguments)),
            )
            .await;
            assert_eq!(
                answer["result"]["isError"], true,
                "{who} MCP {name}: {answer}"
            );
            assert!(!leaks(&answer, &b), "{who} MCP {name} leaks: {answer}");
        }
    }

    // B is untouched.
    let untouched: (bool, Option<Uuid>, i64) = sqlx::query_as(
        "SELECT u.suspended_at IS NULL, u.plan_id,
                (SELECT COUNT(*) FROM compose_projects WHERE id = $2)
         FROM users u WHERE u.id = $1",
    )
    .bind(b.customer)
    .bind(b.service)
    .fetch_one(&stack.state.db)
    .await
    .unwrap();
    assert_eq!(untouched, (true, Some(b.plan), 1));

    // What a tenant does see: its own. The reseller sees its customer's
    // project and service but not their variables.
    let own = stack
        .ok(&a.reseller_cookie, Method::GET, "/api/projects", None)
        .await;
    assert!(own.to_string().contains(&a.project.to_string()));
    let customers = stack
        .ok(&a.reseller_cookie, Method::GET, "/api/customers", None)
        .await;
    let mut listed: Vec<Uuid> = customers.as_array().unwrap().iter().map(id_of).collect();
    listed.sort();
    let mut expected = vec![a.customer, sibling];
    expected.sort();
    assert_eq!(listed, expected);
    let (status, _) = call(
        &stack.router,
        Auth::Cookie(&a.reseller_cookie),
        Method::GET,
        &format!("/api/compose-projects/{}/variables", a.service),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let available = stack
        .ok(
            &a.customer_cookie,
            Method::GET,
            "/api/pools/available",
            None,
        )
        .await;
    assert_eq!(available["managed"], true);
    assert_eq!(available["pools"].as_array().unwrap().len(), 1);
    assert_eq!(id_of(&available["pools"][0]), a.pool);
    assert_eq!(available["pools"][0]["unit_price_micros"], 4000);
    // The reseller sees its wholesale price there, never the other way.
    let available = stack
        .ok(
            &a.reseller_cookie,
            Method::GET,
            "/api/pools/available",
            None,
        )
        .await;
    assert_eq!(available["pools"][0]["unit_price_micros"], 1000);
}

#[tokio::test]
async fn customers_cannot_lift_their_own_limits_or_manage_siblings() {
    let stack = stack().await;
    let t = tenant(&stack).await;
    let (sibling, _) = stack.customer(&t.reseller_cookie, Some(t.plan)).await;
    // A customer holds billing:read, not customers:manage or plans:manage.
    for (method, uri, body) in [
        (Method::GET, "/api/customers".to_string(), None),
        (Method::GET, "/api/plans".to_string(), None),
        (
            Method::GET,
            format!("/api/billing/statement?user_id={sibling}"),
            None,
        ),
        (
            Method::PATCH,
            format!("/api/customers/{}", t.customer),
            Some(json!({ "credit_limit_minor": null })),
        ),
        (
            Method::POST,
            format!("/api/customers/{}/credits", t.customer),
            Some(json!({ "amount_minor": 100000 })),
        ),
        (
            Method::PUT,
            "/api/billing/settings".to_string(),
            Some(
                json!({ "currency": "EUR", "minor_decimals": 2, "cpu_millis_per_unit": 4000, "default_units": 1 }),
            ),
        ),
    ] {
        let (status, answer) = call(
            &stack.router,
            Auth::Cookie(&t.customer_cookie),
            method.clone(),
            &uri,
            body,
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{method} {uri}: {answer}");
    }
    // A reseller cannot change itself, make a reseller, or use an account
    // kind it must not.
    let (status, _) = call(
        &stack.router,
        Auth::Cookie(&t.reseller_cookie),
        Method::PATCH,
        &format!("/api/customers/{}", t.reseller),
        Some(json!({ "credit_limit_minor": null })),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    for kind in ["reseller", "admin"] {
        let (status, _) = call(
            &stack.router,
            Auth::Cookie(&t.reseller_cookie),
            Method::POST,
            "/api/customers",
            Some(json!({
                "username": unique("x"), "email": format!("{}@example.com", Uuid::new_v4()),
                "password": "correct horse battery", "account_kind": kind,
            })),
        )
        .await;
        assert!(
            matches!(status, StatusCode::FORBIDDEN | StatusCode::BAD_REQUEST),
            "{kind}: {status}"
        );
    }
    // No password hash or TOTP secret ever leaves.
    let customers = stack
        .ok(&t.reseller_cookie, Method::GET, "/api/customers", None)
        .await
        .to_string();
    assert!(!customers.contains("password") && !customers.contains("totp"));
}

#[tokio::test]
async fn suspending_ends_access_and_deleting_needs_an_empty_account() {
    let stack = stack().await;
    let t = tenant(&stack).await;
    let customer_uri = format!("/api/customers/{}", t.customer);
    stack
        .ok(
            &t.reseller_cookie,
            Method::PATCH,
            &customer_uri,
            Some(json!({ "suspended": true })),
        )
        .await;
    // The old session is gone and a new one is refused everywhere.
    let (status, _) = call(
        &stack.router,
        Auth::Cookie(&t.customer_cookie),
        Method::GET,
        "/api/projects",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let fresh = test_support::session_cookie(&stack.state, t.customer).await;
    let (status, _) = call(
        &stack.router,
        Auth::Cookie(&fresh),
        Method::GET,
        "/api/projects",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    // Its services stay; nothing new can be reserved for it, even by a
    // direct insert.
    let refused = sqlx::query(
        "INSERT INTO compose_projects (id, name, slug, owner_user_id, source, environment_id, server_id)
         VALUES ($1, $2, $2, $3, '{\"kind\":\"raw\",\"compose_yaml\":\"services: {}\"}', $4, $5)",
    )
    .bind(Uuid::new_v4())
    .bind(unique("s"))
    .bind(t.customer)
    .bind(t.environment)
    .bind(t.server)
    .execute(&stack.state.db)
    .await
    .unwrap_err();
    assert_eq!(
        crate::error::allocation_refusal(&refused).as_deref(),
        Some("this account is suspended")
    );
    // Nothing new is deployed for it either, whoever asks.
    let (status, answer) = call(
        &stack.router,
        Auth::Cookie(&stack.admin),
        Method::POST,
        &format!("/api/compose-projects/{}/deploy", t.service),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{answer}");
    assert!(answer["error"].as_str().unwrap().contains("suspended"));
    stack
        .ok(
            &t.reseller_cookie,
            Method::PATCH,
            &customer_uri,
            Some(json!({ "suspended": false })),
        )
        .await;
    let cookie = test_support::session_cookie(&stack.state, t.customer).await;

    // Deleting: refused while it owns anything, by the reseller's own hand
    // afterwards.
    let (status, answer) = call(
        &stack.router,
        Auth::Cookie(&t.reseller_cookie),
        Method::DELETE,
        &customer_uri,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{answer}");
    // A reseller with customers cannot be deleted either, not even in SQL.
    let (status, _) = call(
        &stack.router,
        Auth::Cookie(&stack.admin),
        Method::DELETE,
        &format!("/api/customers/{}", t.reseller),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(sqlx::query("DELETE FROM users WHERE id = $1")
        .bind(t.reseller)
        .execute(&stack.state.db)
        .await
        .is_err());

    sqlx::query("DELETE FROM compose_projects WHERE id = $1")
        .bind(t.service)
        .execute(&stack.state.db)
        .await
        .unwrap();
    let (status, _) = call(
        &stack.router,
        Auth::Cookie(&cookie),
        Method::DELETE,
        &format!("/api/projects/{}", t.project),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, _) = call(
        &stack.router,
        Auth::Cookie(&t.reseller_cookie),
        Method::DELETE,
        &customer_uri,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
}

#[tokio::test]
async fn concurrent_requests_cannot_pass_the_unit_quota() {
    let stack = stack().await;
    let server = stack.server(None).await;
    let pool = stack.pool(&[server]).await;
    let (_, reseller) = stack.reseller(&[pool], 0).await;
    // Room for exactly 5 services of 2 units.
    let plan = stack.plan(&reseller, &[pool], 10, 0).await;
    let (customer, cookie) = stack.customer(&reseller, Some(plan)).await;
    let (_, environment) = stack.project(&cookie).await;

    let attempts = 16;
    let mut tasks = Vec::new();
    for _ in 0..attempts {
        let (router, cookie) = (stack.router.clone(), cookie.clone());
        tasks.push(tokio::spawn(async move {
            let slug = unique("s");
            call(
                &router,
                Auth::Cookie(&cookie),
                Method::POST,
                "/api/compose-projects",
                Some(json!({
                    "name": slug, "slug": slug, "environment_id": environment, "deploy": false,
                    "memory_mb": 256,
                    "source": { "kind": "raw", "compose_yaml": "services:\n  web:\n    image: nginx:1.27\n" },
                })),
            )
            .await
        }));
    }
    let mut accepted = 0;
    for task in tasks {
        let (status, answer) = task.await.unwrap();
        match status {
            StatusCode::ACCEPTED => accepted += 1,
            StatusCode::CONFLICT => {
                assert!(
                    answer["error"]
                        .as_str()
                        .unwrap()
                        .contains("plan allows 10 units"),
                    "{answer}"
                );
            }
            other => panic!("{other} {answer}"),
        }
    }
    assert_eq!(accepted, 5);
    let used = db::accounts::quota_use(&stack.state.db, customer)
        .await
        .unwrap();
    assert_eq!((used.services, used.units), (5, 10));

    // Scaling races the same way: every service asks for 2 more units at
    // once, with none left.
    let services: Vec<Uuid> =
        sqlx::query_scalar("SELECT id FROM compose_projects WHERE environment_id = $1 ORDER BY id")
            .bind(environment)
            .fetch_all(&stack.state.db)
            .await
            .unwrap();
    // Free 2 units, then let all five race for them.
    stack
        .ok(
            &cookie,
            Method::PUT,
            &format!("/api/compose-projects/{}/resources", services[0]),
            Some(json!({ "memory_mb": 128 })),
        )
        .await;
    stack
        .ok(
            &cookie,
            Method::PUT,
            &format!("/api/compose-projects/{}/resources", services[1]),
            Some(json!({ "memory_mb": 128 })),
        )
        .await;
    let mut tasks = Vec::new();
    for &service in services.iter().skip(2) {
        let (router, cookie) = (stack.router.clone(), cookie.clone());
        tasks.push(tokio::spawn(async move {
            call(
                &router,
                Auth::Cookie(&cookie),
                Method::PUT,
                &format!("/api/compose-projects/{service}/resources"),
                Some(json!({ "memory_mb": 512 })),
            )
            .await
            .0
        }));
    }
    let mut grown = 0;
    for task in tasks {
        match task.await.unwrap() {
            StatusCode::OK => grown += 1,
            StatusCode::CONFLICT => {}
            other => panic!("{other}"),
        }
    }
    assert_eq!(grown, 1);
    let used = db::accounts::quota_use(&stack.state.db, customer)
        .await
        .unwrap();
    assert_eq!(used.units, 10);
}

#[tokio::test]
async fn every_allocating_path_is_bound_by_the_quota() {
    let stack = stack().await;
    let server = stack.server(None).await;
    let pool = stack.pool(&[server]).await;
    let (_, reseller) = stack.reseller(&[pool], 0).await;
    let plan = stack.plan(&reseller, &[pool], 6, 0).await;
    let (customer, cookie) = stack.customer(&reseller, Some(plan)).await;
    let (project, environment) = stack.project(&cookie).await;

    // A service without a named size gets the default units and their CPU.
    let (status, created) = stack
        .create_service(Auth::Cookie(&cookie), environment, json!({}))
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{created}");
    assert_eq!(created["project"]["resource_limits"]["memory_mb"], 256);
    assert_eq!(created["project"]["resource_limits"]["cpu_millis"], 200);
    assert_eq!(created["project"]["server_id"], json!(server));
    let service = id_of(&created["project"]);

    // The pool's server has no capacity set: it is not bounded, which is
    // not the same as full.
    let available = stack
        .ok(&cookie, Method::GET, "/api/pools/available", None)
        .await;
    let listed = &available["pools"][0]["servers"][0];
    assert_eq!(listed["id"], json!(server));
    assert!(listed["free_units"].is_null(), "{listed}");
    // What everyone has reserved on a shared server is not a customer's
    // to see.
    assert!(listed.get("reserved_units").is_none() && listed.get("capacity_units").is_none());

    // The limits cannot be removed, and the CPU cannot be chosen.
    let uri = format!("/api/compose-projects/{service}/resources");
    let (status, _) = call(
        &stack.router,
        Auth::Cookie(&cookie),
        Method::PUT,
        &uri,
        Some(json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let scaled = stack
        .ok(
            &cookie,
            Method::PUT,
            &uri,
            Some(json!({ "memory_mb": 384, "cpu_millis": 64000 })),
        )
        .await;
    assert_eq!(scaled["project"]["resource_limits"]["cpu_millis"], 300);
    // Scaling past the quota is refused with the numbers.
    let (status, answer) = call(
        &stack.router,
        Auth::Cookie(&cookie),
        Method::PUT,
        &uri,
        Some(json!({ "memory_mb": 896 })),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{answer}");

    // A database service: 3 used, 2 more fit, a third 2 does not.
    let database = |memory: u32| {
        let slug = unique("db");
        json!({ "name": slug, "slug": slug, "engine": "postgres", "environment_id": environment, "deploy": false, "memory_mb": memory })
    };
    let (status, answer) = call(
        &stack.router,
        Auth::Cookie(&cookie),
        Method::POST,
        "/api/database-services",
        Some(database(256)),
    )
    .await;
    assert!(status.is_success(), "{status} {answer}");
    let (status, answer) = call(
        &stack.router,
        Auth::Cookie(&cookie),
        Method::POST,
        "/api/database-services",
        Some(database(256)),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{answer}");

    // A template install with the default 2 units: 5 used, 1 left.
    let templates = stack.ok(&cookie, Method::GET, "/api/templates", None).await;
    let template = templates[0]["id"].as_str().unwrap().to_string();
    let slug = unique("t");
    let (status, answer) = call(
        &stack.router,
        Auth::Cookie(&cookie),
        Method::POST,
        &format!("/api/templates/{template}/install"),
        Some(json!({ "name": slug, "slug": slug, "environment_id": environment, "deploy": false })),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{answer}");
    let slug = unique("t");
    let (status, answer) = call(
        &stack.router,
        Auth::Cookie(&cookie),
        Method::POST,
        &format!("/api/templates/{template}/install"),
        Some(json!({ "name": slug, "slug": slug, "environment_id": environment, "deploy": false, "memory_mb": 128 })),
    )
    .await;
    assert!(status.is_success(), "{status} {answer}");

    // Cloning the environment would double 6 units: refused as a whole,
    // and nothing of the copy stays behind.
    let environments_before: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM environments WHERE project_id = $1")
            .bind(project)
            .fetch_one(&stack.state.db)
            .await
            .unwrap();
    let (status, answer) = call(
        &stack.router,
        Auth::Cookie(&cookie),
        Method::POST,
        &format!("/api/projects/{project}/environments/{environment}/clone"),
        Some(json!({ "name": "copy" })),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{answer}");
    let environments_after: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM environments WHERE project_id = $1")
            .bind(project)
            .fetch_one(&stack.state.db)
            .await
            .unwrap();
    assert_eq!(environments_before, environments_after);

    // A preview row (the webhook path inserts it like this) is bound too.
    let preview = sqlx::query(
        "INSERT INTO compose_projects (id, name, slug, owner_user_id, environment_id, env_layered,
                                       source, server_id, memory_mb, cpu_millis)
         SELECT $1, $2, $2, owner_user_id, environment_id, env_layered, source, server_id, 512, 500
         FROM compose_projects WHERE id = $3",
    )
    .bind(Uuid::new_v4())
    .bind(unique("pr"))
    .bind(service)
    .execute(&stack.state.db)
    .await
    .unwrap_err();
    assert!(crate::error::allocation_refusal(&preview)
        .unwrap()
        .contains("plan allows 6 units"));

    let used = db::accounts::quota_use(&stack.state.db, customer)
        .await
        .unwrap();
    assert_eq!((used.services, used.units), (3, 6));

    // The project and service quotas.
    sqlx::query("UPDATE plans SET max_projects = 1, max_services = 3 WHERE id = $1")
        .bind(plan)
        .execute(&stack.state.db)
        .await
        .unwrap();
    let slug = unique("p");
    let (status, answer) = call(
        &stack.router,
        Auth::Cookie(&cookie),
        Method::POST,
        "/api/projects",
        Some(json!({ "name": slug, "slug": slug })),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{answer}");
    sqlx::query("UPDATE plans SET max_units = 100 WHERE id = $1")
        .bind(plan)
        .execute(&stack.state.db)
        .await
        .unwrap();
    let (status, answer) = stack
        .create_service(
            Auth::Cookie(&cookie),
            environment,
            json!({ "memory_mb": 128 }),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{answer}");
    assert!(answer["error"].as_str().unwrap().contains("3 services"));

    // A customer of a reseller without a plan can reserve nothing.
    let (_, planless) = stack.customer(&reseller, None).await;
    let slug = unique("p");
    let (status, answer) = call(
        &stack.router,
        Auth::Cookie(&planless),
        Method::POST,
        "/api/projects",
        Some(json!({ "name": slug, "slug": slug })),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{answer}");
}

#[tokio::test]
async fn placement_follows_capacity_and_pool_access() {
    let stack = stack().await;
    // Two servers in the pool: 1024 MiB and 2048 MiB.
    let small = stack.server(Some(1024)).await;
    let big = stack.server(Some(2048)).await;
    let outside = stack.server(Some(65536)).await;
    let pool = stack.pool(&[small, big]).await;
    let other_pool = stack.pool(&[outside]).await;
    let (_, reseller) = stack.reseller(&[pool], 0).await;
    let plan = stack.plan(&reseller, &[pool], 1000, 0).await;
    let (_, cookie) = stack.customer(&reseller, Some(plan)).await;
    let (_, environment) = stack.project(&cookie).await;
    let server_of = |created: &Value| -> Uuid {
        created["project"]["server_id"]
            .as_str()
            .unwrap()
            .parse()
            .unwrap()
    };
    let place = |extra: Value| stack.create_service(Auth::Cookie(&cookie), environment, extra);

    // What the customer is shown: both servers with their free units.
    let available = stack
        .ok(&cookie, Method::GET, "/api/pools/available", None)
        .await;
    let free: Vec<i64> = available["pools"][0]["servers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["free_units"].as_i64().unwrap())
        .collect();
    assert_eq!(free.iter().sum::<i64>(), 8 + 16, "{available}");

    // Never this host or a server outside the pool, however empty.
    let (status, first) = place(json!({ "memory_mb": 1024 })).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{first}");
    assert_eq!(
        server_of(&first),
        big,
        "the emptier server by share is the bigger one on a tie of zero"
    );
    // Now big is at 50 %, small at 0 %: the next goes to small.
    let (_, second) = place(json!({ "memory_mb": 512 })).await;
    assert_eq!(server_of(&second), small);
    // 768 MiB fits only on big (small has 512 left).
    let (_, third) = place(json!({ "memory_mb": 768 })).await;
    assert_eq!(server_of(&third), big);
    // Asking for the full server is a clear 409; so is no room anywhere.
    let (status, answer) = place(json!({ "memory_mb": 512, "server_id": big })).await;
    assert_eq!(status, StatusCode::CONFLICT, "{answer}");
    assert!(answer["error"]
        .as_str()
        .unwrap()
        .contains("not enough free memory"));
    let (status, answer) = place(json!({ "memory_mb": 1024 })).await;
    assert_eq!(status, StatusCode::CONFLICT, "{answer}");
    assert!(
        answer["error"].as_str().unwrap().contains("8 free units"),
        "{answer}"
    );
    // A server or pool outside the account's pools does not exist for it.
    for extra in [
        json!({ "memory_mb": 128, "server_id": outside }),
        json!({ "memory_mb": 128, "pool_id": other_pool }),
        json!({ "memory_mb": 128, "server_id": db::servers::LOCAL_SERVER_ID }),
    ] {
        let (status, answer) = place(extra).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{answer}");
    }
    // Draining and offline servers take nothing.
    sqlx::query("UPDATE servers SET draining = TRUE WHERE id = $1")
        .bind(small)
        .execute(&stack.state.db)
        .await
        .unwrap();
    let (status, _) = place(json!({ "memory_mb": 512 })).await;
    assert_eq!(status, StatusCode::CONFLICT);
    sqlx::query("UPDATE servers SET draining = FALSE, overcommit_percent = 200 WHERE id = $1")
        .bind(small)
        .execute(&stack.state.db)
        .await
        .unwrap();
    // With overcommit the same server has room again.
    let (status, placed) = place(json!({ "memory_mb": 1024, "pool_id": pool })).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{placed}");
    assert_eq!(server_of(&placed), small);

    // Existing services never move, whatever happens to pools.
    stack
        .ok(
            &stack.admin,
            Method::PUT,
            &format!("/api/pools/{pool}/servers"),
            Some(json!({ "server_ids": [] })),
        )
        .await;
    let still: Uuid = sqlx::query_scalar("SELECT server_id FROM compose_projects WHERE id = $1")
        .bind(id_of(&first["project"]))
        .fetch_one(&stack.state.db)
        .await
        .unwrap();
    assert_eq!(still, big);
    let (status, answer) = place(json!({ "memory_mb": 128 })).await;
    assert_eq!(status, StatusCode::CONFLICT, "{answer}");

    // Capacity is enforced under a lock for everyone, the admin included:
    // twelve concurrent 512 MiB services on a 2048 MiB server.
    let tight = stack.server(Some(2048)).await;
    let admin_env = stack.project(&stack.admin).await.1;
    let mut tasks = Vec::new();
    for _ in 0..12 {
        let (router, cookie) = (stack.router.clone(), stack.admin.clone());
        tasks.push(tokio::spawn(async move {
            let slug = unique("s");
            call(
                &router,
                Auth::Cookie(&cookie),
                Method::POST,
                "/api/compose-projects",
                Some(json!({
                    "name": slug, "slug": slug, "environment_id": admin_env, "deploy": false,
                    "memory_mb": 512, "server_id": tight,
                    "source": { "kind": "raw", "compose_yaml": "services:\n  web:\n    image: nginx:1.27\n" },
                })),
            )
            .await
            .0
        }));
    }
    let mut accepted = 0;
    for task in tasks {
        match task.await.unwrap() {
            StatusCode::ACCEPTED => accepted += 1,
            StatusCode::CONFLICT => {}
            other => panic!("{other}"),
        }
    }
    assert_eq!(accepted, 4);
}

#[tokio::test]
async fn unmanaged_accounts_keep_the_earlier_behaviour() {
    let stack = stack().await;
    // An admin's service: this host, no limit, nothing reserved or metered.
    let (_, environment) = stack.project(&stack.admin).await;
    let (status, created) = stack
        .create_service(Auth::Cookie(&stack.admin), environment, json!({}))
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{created}");
    assert_eq!(
        created["project"]["server_id"],
        json!(db::servers::LOCAL_SERVER_ID)
    );
    assert!(created["project"]["resource_limits"].is_null());
    let service = id_of(&created["project"]);
    let spans: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM service_allocations WHERE service_id = $1")
            .bind(service)
            .fetch_one(&stack.state.db)
            .await
            .unwrap();
    assert_eq!(spans, 0);
    // Limits can still be set with a free CPU value and removed again.
    let uri = format!("/api/compose-projects/{service}/resources");
    let scaled = stack
        .ok(
            &stack.admin,
            Method::PUT,
            &uri,
            Some(json!({ "memory_mb": 256, "cpu_millis": 1500 })),
        )
        .await;
    assert_eq!(scaled["project"]["resource_limits"]["cpu_millis"], 1500);
    let cleared = stack
        .ok(&stack.admin, Method::PUT, &uri, Some(json!({})))
        .await;
    assert!(cleared["project"]["resource_limits"].is_null());
    // The history of that reservation was opened and closed.
    let spans: Vec<(i32, bool)> = sqlx::query_as(
        "SELECT units, ended_at IS NOT NULL FROM service_allocations WHERE service_id = $1",
    )
    .bind(service)
    .fetch_all(&stack.state.db)
    .await
    .unwrap();
    assert_eq!(spans, vec![(2, true)]);

    // A user from before the reseller model: a customer of the platform
    // without a plan. It holds only what its bindings give it.
    let legacy = test_support::user(&stack.state.db, false).await;
    let account = db::accounts::load(&stack.state.db, legacy.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(account.kind, db::accounts::AccountKind::Customer);
    assert!(!account.is_managed());
    let cookie = test_support::session_cookie(&stack.state, legacy.id).await;
    let me = stack.ok(&cookie, Method::GET, "/api/access/me", None).await;
    assert_eq!(me["managed"], false);
    assert_eq!(me["grants"], json!([]));
    let (status, _) = call(
        &stack.router,
        Auth::Cookie(&cookie),
        Method::GET,
        "/api/sites",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = call(
        &stack.router,
        Auth::Cookie(&cookie),
        Method::GET,
        "/api/billing/account",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    // A plan given later makes the account managed, and what it already
    // runs reserves from that moment: an unlimited service gets the default
    // units, a limited one the CPU share of its units, a static site nothing.
    grant_everything(&stack, legacy.id).await;
    let (_, environment) = stack.project(&cookie).await;
    let unlimited = stack
        .create_service(Auth::Cookie(&cookie), environment, json!({}))
        .await;
    assert_eq!(unlimited.0, StatusCode::ACCEPTED, "{}", unlimited.1);
    assert!(unlimited.1["project"]["resource_limits"].is_null());
    let unlimited = id_of(&unlimited.1["project"]);
    let limited = stack.service(&cookie, environment, 384).await;
    stack
        .ok(
            &cookie,
            Method::PUT,
            &format!("/api/compose-projects/{limited}/resources"),
            Some(json!({ "memory_mb": 384, "cpu_millis": 2500 })),
        )
        .await;
    let static_site = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO compose_projects (id, name, slug, owner_user_id, source, environment_id)
         VALUES ($1, $2, $2, $3, '{\"kind\":\"static\",\"repository_url\":\"https://git.example.com/a/site.git\",\"branch\":\"main\",\"publish_path\":\".\",\"spa\":false}', $4)",
    )
    .bind(static_site)
    .bind(unique("st"))
    .bind(legacy.id)
    .bind(environment)
    .execute(&stack.state.db)
    .await
    .unwrap();
    let limits = |id: Uuid| {
        let pool = stack.state.db.clone();
        async move {
            sqlx::query_as::<_, (Option<i32>, Option<i32>)>(
                "SELECT memory_mb, cpu_millis FROM compose_projects WHERE id = $1",
            )
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap()
        }
    };
    let uri = format!("/api/customers/{}", legacy.id);
    // A plan too small for 2 + 3 units refuses the whole change.
    let small = stack.plan(&stack.admin, &[], 4, 0).await;
    let (status, answer) = call(
        &stack.router,
        Auth::Cookie(&stack.admin),
        Method::PATCH,
        &uri,
        Some(json!({ "plan_id": small })),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{answer}");
    assert!(answer["error"]
        .as_str()
        .unwrap()
        .contains("plan allows 4 units"));
    assert_eq!(limits(unlimited).await, (None, None));
    assert_eq!(limits(limited).await, (Some(384), Some(2500)));
    let account = db::accounts::load(&stack.state.db, legacy.id)
        .await
        .unwrap()
        .unwrap();
    assert!(account.plan_id.is_none() && !account.is_managed());
    // A plan with room: everything it runs is reserved, counted and metered.
    let plan = stack.plan(&stack.admin, &[], 8, 1000).await;
    let updated = stack
        .ok(
            &stack.admin,
            Method::PATCH,
            &uri,
            Some(json!({ "plan_id": plan })),
        )
        .await;
    assert_eq!(updated["units"], 5);
    assert_eq!(limits(unlimited).await, (Some(256), Some(200)));
    assert_eq!(limits(limited).await, (Some(384), Some(300)));
    assert_eq!(limits(static_site).await, (None, None));
    let open: Vec<(Uuid, i32)> = sqlx::query_as(
        "SELECT service_id, units FROM service_allocations
         WHERE owner_user_id = $1 AND ended_at IS NULL ORDER BY units",
    )
    .bind(legacy.id)
    .fetch_all(&stack.state.db)
    .await
    .unwrap();
    assert_eq!(open, vec![(unlimited, 2), (limited, 3)]);
    // From now on its limits cannot be removed, and the quota binds it.
    let cookie = test_support::session_cookie(&stack.state, legacy.id).await;
    let (status, _) = call(
        &stack.router,
        Auth::Cookie(&cookie),
        Method::PUT,
        &format!("/api/compose-projects/{unlimited}/resources"),
        Some(json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, answer) = call(
        &stack.router,
        Auth::Cookie(&cookie),
        Method::PUT,
        &format!("/api/compose-projects/{unlimited}/resources"),
        Some(json!({ "memory_mb": 1024 })),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{answer}");
    // A reseller gets no credit limit: nothing would ever trigger it.
    let (_, reseller_cookie) = stack.reseller(&[], 0).await;
    let me = stack
        .ok(&reseller_cookie, Method::GET, "/api/access/me", None)
        .await;
    let (status, _) = call(
        &stack.router,
        Auth::Cookie(&stack.admin),
        Method::PATCH,
        &format!("/api/customers/{}", me["user_id"].as_str().unwrap()),
        Some(json!({ "credit_limit_minor": 1000 })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // `is_admin` and the account kind cannot disagree.
    let kind: String = sqlx::query_scalar(
        "UPDATE users SET account_kind = 'admin' WHERE id = $1 RETURNING account_kind",
    )
    .bind(legacy.id)
    .fetch_one(&stack.state.db)
    .await
    .unwrap();
    assert_eq!(kind, "customer");
}

/// Moves the allocation history of `service` so it began `hours` ago.
async fn backdate(stack: &Stack, service: Uuid, started: chrono::DateTime<Utc>) {
    sqlx::query("UPDATE service_allocations SET started_at = $2 WHERE service_id = $1")
        .bind(service)
        .bind(started)
        .execute(&stack.state.db)
        .await
        .unwrap();
}

async fn set_cursor(stack: &Stack, at: chrono::DateTime<Utc>) {
    sqlx::query("UPDATE billing_settings SET metered_through = $1")
        .bind(at)
        .execute(&stack.state.db)
        .await
        .unwrap();
}

#[tokio::test]
async fn metering_is_idempotent_survives_restarts_and_prices_both_sides() {
    let _guard = BILLING.lock().await;
    let stack = stack().await;
    let t = tenant(&stack).await; // 2 units, retail 4000, wholesale 1000
    let now = Utc::now();
    let this_hour = hour_floor(now);
    let start = this_hour - Duration::hours(3) + Duration::minutes(30);
    backdate(&stack, t.service, start).await;
    // The reseller's own service: wholesale only.
    let (_, own_env) = stack.project(&t.reseller_cookie).await;
    let own = stack.service(&t.reseller_cookie, own_env, 128).await;
    backdate(&stack, own, this_hour - Duration::hours(2)).await;

    // The panel "was down" for three hours.
    set_cursor(&stack, this_hour - Duration::hours(3)).await;
    let metered = crate::services::billing::meter_due(&stack.state.db, now)
        .await
        .unwrap();
    assert_eq!(metered, 3);
    let rows = |service: Uuid| {
        let pool = stack.state.db.clone();
        async move {
            sqlx::query_as::<_, (i64, i64, i64)>(
                "SELECT unit_seconds, retail_micros, wholesale_micros FROM usage_records
                 WHERE service_id = $1 ORDER BY hour",
            )
            .bind(service)
            .fetch_all(&pool)
            .await
            .unwrap()
        }
    };
    // Half an hour, then two full hours, of 2 units.
    assert_eq!(
        rows(t.service).await,
        vec![(3600, 4000, 1000), (7200, 8000, 2000), (7200, 8000, 2000)]
    );
    assert_eq!(rows(own).await, vec![(3600, 0, 1000), (3600, 0, 1000)]);

    // Running again, or again from an earlier cursor after a crash, writes
    // nothing twice and changes nothing.
    assert_eq!(
        crate::services::billing::meter_due(&stack.state.db, now)
            .await
            .unwrap(),
        0
    );
    set_cursor(&stack, this_hour - Duration::hours(3)).await;
    // A price change in between does not rewrite recorded hours.
    sqlx::query("UPDATE plans SET unit_price_micros = 999999 WHERE id = $1")
        .bind(t.plan)
        .execute(&stack.state.db)
        .await
        .unwrap();
    let (first, second) = tokio::join!(
        crate::services::billing::meter_due(&stack.state.db, now),
        crate::services::billing::meter_due(&stack.state.db, now),
    );
    assert_eq!(first.unwrap() + second.unwrap(), 3);
    assert_eq!(
        rows(t.service).await,
        vec![(3600, 4000, 1000), (7200, 8000, 2000), (7200, 8000, 2000)]
    );

    // Scaling within an hour and deleting: the spans add up exactly.
    sqlx::query("UPDATE plans SET unit_price_micros = 4000 WHERE id = $1")
        .bind(t.plan)
        .execute(&stack.state.db)
        .await
        .unwrap();
    let scaled = stack.service(&t.customer_cookie, t.environment, 128).await;
    let hour = this_hour - Duration::hours(1);
    sqlx::query("DELETE FROM service_allocations WHERE service_id = $1")
        .bind(scaled)
        .execute(&stack.state.db)
        .await
        .unwrap();
    for (units, from, to) in [(1, 0, 20), (4, 20, 50)] {
        sqlx::query(
            "INSERT INTO service_allocations
                 (service_id, service_slug, owner_user_id, server_id, units, started_at, ended_at,
                  pool_id)
             VALUES ($1, 'scaled', $2, $3, $4, $5, $6, $7)",
        )
        .bind(scaled)
        .bind(t.customer)
        .bind(t.server)
        .bind(units)
        .bind(hour + Duration::minutes(from))
        .bind(hour + Duration::minutes(to))
        .bind(t.pool)
        .execute(&stack.state.db)
        .await
        .unwrap();
    }
    sqlx::query("DELETE FROM usage_records WHERE service_id = $1")
        .bind(scaled)
        .execute(&stack.state.db)
        .await
        .unwrap();
    set_cursor(&stack, hour).await;
    crate::services::billing::meter_due(&stack.state.db, now)
        .await
        .unwrap();
    // 1 unit x 20 min + 4 units x 30 min = 8400 unit-seconds = 2.333.. unit-hours.
    assert_eq!(rows(scaled).await, vec![(8400, 9333, 2333)]);

    // Closing the pool to the reseller, and then taking the server out of
    // the pool, stops new placements but not the wholesale charge for what
    // already runs there.
    stack
        .ok(
            &stack.admin,
            Method::DELETE,
            &format!("/api/pools/{}/resellers/{}", t.pool, t.reseller),
            None,
        )
        .await;
    stack
        .ok(
            &stack.admin,
            Method::PUT,
            &format!("/api/pools/{}/servers", t.pool),
            Some(json!({ "server_ids": [] })),
        )
        .await;
    let (status, answer) = stack
        .create_service(
            Auth::Cookie(&t.customer_cookie),
            t.environment,
            json!({ "memory_mb": 128 }),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{answer}");
    // The pool cannot be deleted from under what is billed through it.
    let (status, answer) = call(
        &stack.router,
        Auth::Cookie(&stack.admin),
        Method::DELETE,
        &format!("/api/pools/{}", t.pool),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{answer}");
    sqlx::query("DELETE FROM usage_records WHERE service_id = ANY($1) AND hour = $2")
        .bind(vec![t.service, own])
        .bind(hour)
        .execute(&stack.state.db)
        .await
        .unwrap();
    set_cursor(&stack, hour).await;
    crate::services::billing::meter_due(&stack.state.db, now)
        .await
        .unwrap();
    let closed_hour: Vec<(Uuid, i64, i64, Option<Uuid>)> = sqlx::query_as(
        "SELECT service_id, retail_micros, wholesale_micros, pool_id FROM usage_records
         WHERE service_id = ANY($1) AND hour = $2 ORDER BY retail_micros DESC",
    )
    .bind(vec![t.service, own])
    .bind(hour)
    .fetch_all(&stack.state.db)
    .await
    .unwrap();
    assert_eq!(
        closed_hour,
        vec![
            (t.service, 8000, 2000, Some(t.pool)),
            (own, 0, 1000, Some(t.pool)),
        ]
    );
    // Scaling keeps the reservation in the pool it was made in.
    stack
        .ok(
            &t.customer_cookie,
            Method::PUT,
            &format!("/api/compose-projects/{}/resources", t.service),
            Some(json!({ "memory_mb": 128 })),
        )
        .await;
    let span_pool: Option<Uuid> = sqlx::query_scalar(
        "SELECT pool_id FROM service_allocations WHERE service_id = $1 AND ended_at IS NULL",
    )
    .bind(t.service)
    .fetch_one(&stack.state.db)
    .await
    .unwrap();
    assert_eq!(span_pool, Some(t.pool));

    // Statement of the customer for this month: every line and one rounding.
    let month = Month::of(this_hour - Duration::hours(3));
    let statement = stack
        .ok(
            &t.customer_cookie,
            Method::GET,
            &format!("/api/billing/statement?month={month}"),
            None,
        )
        .await;
    if Month::of(this_hour) == month {
        assert_eq!(statement["usage_micros"], 20_000 + 9333);
        // 0.029333 currency units = 2.93 cents -> 3.
        assert_eq!(statement["total_minor"], 3);
        assert_eq!(statement["lines"].as_array().unwrap().len(), 2);
        // The reseller's month: its customer's total, its wholesale cost
        // (customer 5000 + 2333, own 2000 micros = 0.93 cents -> 1).
        let summary = stack
            .ok(
                &t.reseller_cookie,
                Method::GET,
                &format!("/api/billing/summary?month={month}"),
                None,
            )
            .await;
        assert_eq!(summary["revenue_minor"], 3);
        assert_eq!(summary["cost_minor"], 1);
        assert_eq!(summary["margin_minor"], 2);
        assert_eq!(summary["customers"].as_array().unwrap().len(), 1);
        assert_eq!(summary["pools"][0]["pool_id"], json!(t.pool));
        // The admin sees what the reseller owes the platform.
        let owed = stack
            .ok(
                &stack.admin,
                Method::GET,
                &format!("/api/billing/resellers?month={month}"),
                None,
            )
            .await;
        let mine = owed
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["reseller_id"] == json!(t.reseller))
            .unwrap();
        assert_eq!(mine["cost_minor"], 1);
    }
    set_cursor(&stack, hour_floor(Utc::now())).await;
}

#[tokio::test]
async fn usage_is_split_at_the_month_boundary_and_fees_are_charged_once() {
    let _guard = BILLING.lock().await;
    let stack = stack().await;
    let t = tenant(&stack).await;
    sqlx::query("UPDATE plans SET monthly_fee_minor = 500, unit_price_micros = 3600 WHERE id = $1")
        .bind(t.plan)
        .execute(&stack.state.db)
        .await
        .unwrap();
    // A span from 22:30 on the last day of last month to 01:30 on the 1st.
    let this_month = Month::of(Utc::now());
    let boundary = this_month.start();
    let last_month = Month::of(boundary - Duration::hours(1));
    sqlx::query(
        "UPDATE service_allocations SET started_at = $2, ended_at = $3 WHERE service_id = $1",
    )
    .bind(t.service)
    .bind(boundary - Duration::minutes(90))
    .bind(boundary + Duration::minutes(90))
    .execute(&stack.state.db)
    .await
    .unwrap();
    sqlx::query("DELETE FROM monthly_charges WHERE user_id = $1")
        .bind(t.customer)
        .execute(&stack.state.db)
        .await
        .unwrap();
    set_cursor(&stack, boundary - Duration::hours(2)).await;
    // Meter exactly the four hours around the boundary, in two passes as
    // after a restart.
    for until in [boundary, boundary + Duration::hours(2)] {
        crate::services::billing::meter_due(&stack.state.db, until)
            .await
            .unwrap();
    }
    crate::services::billing::meter_due(&stack.state.db, boundary + Duration::hours(2))
        .await
        .unwrap();
    let statement = |month: Month| {
        let uri = format!("/api/billing/statement?month={month}");
        let (stack, cookie) = (&stack, t.customer_cookie.clone());
        async move { stack.ok(&cookie, Method::GET, &uri, None).await }
    };
    // 2 units: 90 minutes on each side of midnight = 10800 unit-seconds
    // = 3 unit-hours x 3600 micros.
    let before = statement(last_month).await;
    assert_eq!(before["usage_micros"], 10_800, "{before}");
    assert_eq!(before["monthly_fee_minor"], 0);
    assert_eq!(before["total_minor"], 1); // 1.08 cents
    assert_eq!(before["closed"], true);
    let after = statement(this_month).await;
    assert_eq!(after["usage_micros"], 10_800, "{after}");
    // The fee of the new month, charged once by the first hour of the month.
    assert_eq!(after["monthly_fee_minor"], 500);
    assert_eq!(after["total_minor"], 501);
    let fees: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM monthly_charges WHERE user_id = $1")
        .bind(t.customer)
        .fetch_one(&stack.state.db)
        .await
        .unwrap();
    assert_eq!(fees, 1);
    set_cursor(&stack, hour_floor(Utc::now())).await;
}

#[tokio::test]
async fn the_credit_limit_blocks_new_reservations_until_a_credit_arrives() {
    let _guard = BILLING.lock().await;
    let stack = stack().await;
    let t = tenant(&stack).await;
    let uri = format!("/api/customers/{}", t.customer);
    // The customer owes 12.34 (recorded usage) with a limit of 10.00.
    sqlx::query(
        "INSERT INTO usage_records (service_id, hour, service_slug, owner_user_id, tenant_id,
             server_id, unit_seconds, retail_price_micros, wholesale_price_micros,
             retail_micros, wholesale_micros)
         VALUES ($1, '2020-01-01T00:00:00Z', 'old', $2, $3, $4, 3600, 0, 0, 12340000, 0)",
    )
    .bind(t.service)
    .bind(t.customer)
    .bind(t.reseller)
    .bind(t.server)
    .execute(&stack.state.db)
    .await
    .unwrap();
    let updated = stack
        .ok(
            &t.reseller_cookie,
            Method::PATCH,
            &uri,
            Some(json!({ "credit_limit_minor": 1000 })),
        )
        .await;
    assert_eq!(updated["allocation_blocked"], true);
    let (status, answer) = stack
        .create_service(
            Auth::Cookie(&t.customer_cookie),
            t.environment,
            json!({ "memory_mb": 128 }),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{answer}");
    assert!(answer["error"].as_str().unwrap().contains("credit limit"));
    // Scaling up is refused (by the database rule), scaling down is not.
    let resources = format!("/api/compose-projects/{}/resources", t.service);
    let (status, answer) = call(
        &stack.router,
        Auth::Cookie(&t.customer_cookie),
        Method::PUT,
        &resources,
        Some(json!({ "memory_mb": 512 })),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{answer}");
    stack
        .ok(
            &t.customer_cookie,
            Method::PUT,
            &resources,
            Some(json!({ "memory_mb": 128 })),
        )
        .await;
    let overview = stack
        .ok(
            &t.customer_cookie,
            Method::GET,
            "/api/billing/account",
            None,
        )
        .await;
    assert_eq!(overview["balance"]["outstanding_minor"], 1234);
    assert_eq!(overview["balance"]["blocked"], true);
    assert_eq!(overview["usage"]["units"], 1);
    assert_eq!(overview["plan"]["max_units"], 16);

    // A payment of 5.00 brings it to 7.34: unblocked at once.
    stack
        .ok(
            &t.reseller_cookie,
            Method::POST,
            &format!("{uri}/credits"),
            Some(json!({ "amount_minor": 500, "note": "bank transfer" })),
        )
        .await;
    let (status, answer) = stack
        .create_service(
            Auth::Cookie(&t.customer_cookie),
            t.environment,
            json!({ "memory_mb": 128 }),
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{answer}");

    // Price, plan, quota and credit changes are all audited, with numbers.
    let actions: Vec<String> = sqlx::query_scalar(
        "SELECT action FROM audit_log WHERE actor_user_id = $1 OR metadata ->> 'reseller_id' = $2",
    )
    .bind(t.reseller)
    .bind(t.reseller.to_string())
    .fetch_all(&stack.state.db)
    .await
    .unwrap();
    for action in [
        "set_wholesale_price",
        "create_plan",
        "create_account",
        "update_account",
        "add_account_credit",
    ] {
        assert!(
            actions.iter().any(|a| a == action),
            "{action} missing in {actions:?}"
        );
    }
    stack
        .ok(
            &t.reseller_cookie,
            Method::PUT,
            &format!("/api/plans/{}", t.plan),
            Some(json!({ "name": unique("plan "), "max_units": 32, "max_services": 50, "max_projects": 5, "unit_price_micros": 5000, "pool_ids": [t.pool] })),
        )
        .await;
    let change: Value = sqlx::query_scalar(
        "SELECT metadata FROM audit_log WHERE action = 'update_plan' AND actor_user_id = $1",
    )
    .bind(t.reseller)
    .fetch_one(&stack.state.db)
    .await
    .unwrap();
    assert_eq!(change["before"]["unit_price_micros"], 4000);
    assert_eq!(change["after"]["unit_price_micros"], 5000);
    assert_eq!(change["after"]["max_units"], 32);
}

#[tokio::test]
async fn openapi_lists_the_reseller_endpoints() {
    let stack = stack().await;
    let document = stack
        .ok(&stack.admin, Method::GET, "/api/openapi.json", None)
        .await;
    for path in [
        "/api/pools",
        "/api/pools/available",
        "/api/pools/{id}/servers",
        "/api/pools/{id}/resellers/{reseller_id}",
        "/api/plans",
        "/api/plans/{id}",
        "/api/customers",
        "/api/customers/{id}",
        "/api/customers/{id}/credits",
        "/api/billing/account",
        "/api/billing/statement",
        "/api/billing/summary",
        "/api/billing/resellers",
    ] {
        assert!(document["paths"][path].is_object(), "{path} missing");
    }
    let create = &document["paths"]["/api/compose-projects"]["post"];
    assert!(create.to_string().contains("CreateProjectBody"));
    let body = &document["components"]["schemas"]["CreateProjectBody"]["properties"];
    assert!(body["memory_mb"].is_object() && body["pool_id"].is_object());
}

/// Applies the migrations up to 25 to an empty database, loads data the way
/// an installation from before this change holds it, applies 0026, and
/// checks that nothing was lost or changed in meaning.
#[tokio::test]
async fn the_migration_keeps_existing_data() {
    use sqlx::Connection;
    let base = std::env::var("DATABASE_URL")
        .unwrap_or_else(|_| "postgres://scontrol:scontrol@localhost:55432/scontrol".to_string());
    let name = format!("mig_{}", Uuid::new_v4().simple());
    let mut admin_connection = sqlx::PgConnection::connect(&base).await.unwrap();
    sqlx::query(&format!("CREATE DATABASE {name}"))
        .execute(&mut admin_connection)
        .await
        .unwrap();
    let url = match base.rsplit_once('/') {
        Some((server, _)) => format!("{server}/{name}"),
        None => panic!("DATABASE_URL has no database name"),
    };
    let pool = sqlx::PgPool::connect(&url).await.unwrap();
    let migrator = sqlx::migrate!("./migrations");
    let apply = |range: std::ops::RangeInclusive<i64>| {
        let pool = pool.clone();
        let migrations: Vec<String> = migrator
            .iter()
            .filter(|m| range.contains(&m.version))
            .map(|m| m.sql.to_string())
            .collect();
        async move {
            for sql in migrations {
                sqlx::raw_sql(&sql).execute(&pool).await.unwrap();
            }
        }
    };
    apply(1..=25).await;

    let (admin, second_admin, user, project, environment, limited, unlimited, helped) = (
        Uuid::new_v4(),
        Uuid::new_v4(),
        Uuid::new_v4(),
        Uuid::new_v4(),
        Uuid::new_v4(),
        Uuid::new_v4(),
        Uuid::new_v4(),
        Uuid::new_v4(),
    );
    sqlx::raw_sql(&format!(
        "INSERT INTO users (id, username, email, password_hash, is_admin, created_at) VALUES
           ('{admin}', 'root', 'root@example.com', 'h', TRUE, now() - interval '2 days'),
           ('{second_admin}', 'ops', 'ops@example.com', 'h', TRUE, now() - interval '1 day'),
           ('{user}', 'dev', 'dev@example.com', 'h', FALSE, now());
         INSERT INTO projects (id, name, slug, owner_user_id) VALUES ('{project}', 'Shop', 'shop', '{user}');
         INSERT INTO environments (id, project_id, name, slug) VALUES ('{environment}', '{project}', 'production', 'production');
         INSERT INTO compose_projects (id, name, slug, owner_user_id, source, environment_id, memory_mb, cpu_millis) VALUES
           ('{limited}', 'web', 'web', '{user}', '{{\"kind\":\"raw\",\"compose_yaml\":\"services: {{}}\"}}', '{environment}', 384, 750),
           ('{unlimited}', 'api', 'api', '{user}', '{{\"kind\":\"raw\",\"compose_yaml\":\"services: {{}}\"}}', '{environment}', NULL, NULL),
           ('{helped}', 'cron', 'cron', '{second_admin}', '{{\"kind\":\"raw\",\"compose_yaml\":\"services: {{}}\"}}', '{environment}', NULL, NULL);
         INSERT INTO role_bindings (id, user_id, role_id, project_id)
           SELECT gen_random_uuid(), '{user}', id, '{project}' FROM roles LIMIT 1;"
    ))
    .execute(&pool)
    .await
    .unwrap();

    apply(26..=27).await;

    // A service an admin created in the user's project (as every create
    // path did before GENE-271) now belongs to the project's owner, and so
    // does a new one whoever the row names.
    let owners: Vec<(String, Uuid)> =
        sqlx::query_as("SELECT slug, owner_user_id FROM compose_projects ORDER BY slug")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(
        owners,
        vec![
            ("api".into(), user),
            ("cron".into(), user),
            ("web".into(), user)
        ]
    );
    sqlx::query("DELETE FROM compose_projects WHERE id = $1")
        .bind(helped)
        .execute(&pool)
        .await
        .unwrap();

    // Admins are `admin`; everyone else is a customer of the oldest admin,
    // without a plan: unmanaged, so nothing they do is limited or billed.
    type AccountRow = (String, String, Option<Uuid>, Option<Uuid>, bool);
    let accounts: Vec<AccountRow> = sqlx::query_as(
        "SELECT username, account_kind, parent_user_id, plan_id, suspended_at IS NULL
         FROM users ORDER BY username",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(
        accounts,
        vec![
            ("dev".into(), "customer".into(), Some(admin), None, true),
            ("ops".into(), "admin".into(), None, None, true),
            ("root".into(), "admin".into(), None, None, true),
        ]
    );
    let account = db::accounts::load(&pool, user).await.unwrap().unwrap();
    assert!(!account.is_managed() && account.tenant_id.is_none());
    // Services keep their limits, CPU values and server exactly.
    let services: Vec<(String, Option<i32>, Option<i32>, Uuid)> = sqlx::query_as(
        "SELECT slug, memory_mb, cpu_millis, server_id FROM compose_projects ORDER BY slug",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(
        services,
        vec![
            ("api".into(), None, None, Uuid::nil()),
            ("web".into(), Some(384), Some(750), Uuid::nil()),
        ]
    );
    // The limited one starts its history; the local server is unbounded
    // and in no pool; billing starts with the current hour.
    let spans: Vec<(Uuid, Uuid, i32, bool)> = sqlx::query_as(
        "SELECT service_id, owner_user_id, units, ended_at IS NULL FROM service_allocations
         WHERE service_id <> $1",
    )
    .bind(helped)
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(spans, vec![(limited, user, 3, true)]);
    let server: (Option<Uuid>, Option<i32>, i32) = sqlx::query_as(
        "SELECT pool_id, capacity_memory_mb, overcommit_percent FROM servers WHERE id = $1",
    )
    .bind(Uuid::nil())
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(server, (None, None, 100));
    let bindings: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM role_bindings")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(
        bindings,
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM roles")
            .fetch_one(&pool)
            .await
            .unwrap()
            .min(1)
    );

    // And they keep working as before: a new unlimited service, any CPU
    // value, more projects, and deleting an admin who is someone's parent.
    sqlx::raw_sql(&format!(
        "INSERT INTO compose_projects (id, name, slug, owner_user_id, source, environment_id) VALUES
           (gen_random_uuid(), 'new', 'new', '{second_admin}', '{{\"kind\":\"raw\",\"compose_yaml\":\"services: {{}}\"}}', '{environment}');
         UPDATE compose_projects SET memory_mb = 1024, cpu_millis = 4000 WHERE id = '{unlimited}';
         INSERT INTO projects (id, name, slug, owner_user_id) VALUES (gen_random_uuid(), 'Two', 'two', '{user}');
         DELETE FROM users WHERE id = '{admin}';"
    ))
    .execute(&pool)
    .await
    .unwrap();
    let parent: Option<Uuid> = sqlx::query_scalar("SELECT parent_user_id FROM users WHERE id = $1")
        .bind(user)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(parent, None);
    assert_eq!(
        sqlx::query_scalar::<_, Option<i32>>(
            "SELECT cpu_millis FROM compose_projects WHERE id = $1"
        )
        .bind(unlimited)
        .fetch_one(&pool)
        .await
        .unwrap(),
        Some(4000)
    );
    assert_eq!(
        sqlx::query_scalar::<_, Uuid>(
            "SELECT owner_user_id FROM compose_projects WHERE slug = 'new'"
        )
        .fetch_one(&pool)
        .await
        .unwrap(),
        user
    );

    pool.close().await;
    sqlx::query(&format!("DROP DATABASE {name} WITH (FORCE)"))
        .execute(&mut admin_connection)
        .await
        .unwrap();
}

// ------------------------------------------------------------ GENE-271
// Regressions of the audit of stages 1–3 (GENE-270).

/// BULGU-01: a service belongs to the account that pays for it (the owner
/// of its project), whoever creates it. An admin or helper acting in a
/// customer's project does not become the owner of the row, so deleting
/// the helper never takes the customer's services down, and the helper is
/// not reported as holding them.
#[tokio::test]
async fn services_belong_to_the_project_owner_whoever_creates_them() {
    let stack = stack().await;
    let t = tenant(&stack).await;
    let helper = test_support::user(&stack.state.db, true).await;
    let helper_cookie = test_support::session_cookie(&stack.state, helper.id).await;
    let owner_of = |service: Uuid| {
        let db = stack.state.db.clone();
        async move {
            sqlx::query_scalar::<_, Uuid>(
                "SELECT owner_user_id FROM compose_projects WHERE id = $1",
            )
            .bind(service)
            .fetch_one(&db)
            .await
            .unwrap()
        }
    };

    // Every create path, driven by the helper in the customer's environment.
    let (status, created) = stack
        .create_service(
            Auth::Cookie(&helper_cookie),
            t.environment,
            json!({ "memory_mb": 128 }),
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{created}");
    assert_eq!(created["project"]["owner_user_id"], json!(t.customer));
    let raw = id_of(&created["project"]);

    let installed = stack
        .ok(
            &helper_cookie,
            Method::POST,
            "/api/templates/uptime-kuma/install",
            Some(json!({
                "name": "Status", "slug": unique("kuma"), "environment_id": t.environment,
                "deploy": false, "memory_mb": 256,
            })),
        )
        .await;
    let template = id_of(&installed["project"]);
    assert_eq!(owner_of(template).await, t.customer);

    let database = stack
        .ok(
            &helper_cookie,
            Method::POST,
            "/api/database-services",
            Some(json!({
                "name": "Shop DB", "slug": unique("db"), "engine": "postgres",
                "environment_id": t.environment, "deploy": false, "memory_mb": 256,
            })),
        )
        .await;
    let database = id_of(&database["service"]["project"]);
    assert_eq!(owner_of(database).await, t.customer);

    let cloned = stack
        .ok(
            &helper_cookie,
            Method::POST,
            &format!(
                "/api/projects/{}/environments/{}/clone",
                t.project, t.environment
            ),
            Some(json!({ "name": "staging", "deploy": false })),
        )
        .await;
    let copies = cloned["services"].as_array().unwrap();
    assert_eq!(copies.len(), 4, "{cloned}");
    for copy in copies {
        assert_eq!(owner_of(id_of(copy)).await, t.customer);
    }

    // The quota counted all of it against the customer, and the helper
    // holds nothing.
    let usage = db::accounts::quota_use(&stack.state.db, t.customer)
        .await
        .unwrap();
    assert_eq!((usage.services, usage.units), (8, 14));
    assert_eq!(
        db::accounts::holdings(&stack.state.db, helper.id)
            .await
            .unwrap()
            .services,
        0
    );
    let customer_row = stack
        .ok(&t.reseller_cookie, Method::GET, "/api/customers", None)
        .await;
    let customer_row = customer_row
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["id"] == json!(t.customer))
        .unwrap()
        .clone();
    assert_eq!(customer_row["services"], 8);

    // The summary of the environment says the limits are the service's,
    // shared by its containers (BULGU-03); an admin's own are per container.
    let summary = stack
        .ok(
            &t.customer_cookie,
            Method::GET,
            &format!(
                "/api/projects/{}/environments/{}/summary",
                t.project, t.environment
            ),
            None,
        )
        .await;
    assert_eq!(summary["limits_shared"], true);
    let (admin_project, admin_environment) = stack.project(&stack.admin).await;
    let summary = stack
        .ok(
            &stack.admin,
            Method::GET,
            &format!("/api/projects/{admin_project}/environments/{admin_environment}/summary"),
            None,
        )
        .await;
    assert_eq!(summary["limits_shared"], false);

    // Deleting the helper (with its resources) removes nothing of the
    // customer's: the services are still there, untouched.
    let before = stack.adapter.calls.lock().unwrap().len();
    let (status, answer) = call(
        &stack.router,
        Auth::Cookie(&stack.admin),
        Method::DELETE,
        &format!("/api/admin/users/{}?delete_resources=true", helper.id),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert_eq!(answer["removed"], Value::Null);
    assert_eq!(stack.adapter.calls.lock().unwrap().len(), before);
    for service in [raw, template, database, t.service] {
        assert_eq!(owner_of(service).await, t.customer);
    }
    assert_eq!(
        db::accounts::quota_use(&stack.state.db, t.customer)
            .await
            .unwrap()
            .services,
        8
    );
}

/// B/3: a form opened in a customer's project asks placement for the
/// customer, not for whoever is signed in; the answer carries the plan
/// and what it uses. Without read access to the environment, nothing.
#[tokio::test]
async fn placement_follows_the_owner_of_the_environment() {
    let stack = stack().await;
    let t = tenant(&stack).await;
    let own = stack
        .ok(&stack.admin, Method::GET, "/api/pools/available", None)
        .await;
    assert_eq!(own["managed"], false);
    assert_eq!(own["plan"], Value::Null);
    let theirs = stack
        .ok(
            &stack.admin,
            Method::GET,
            &format!("/api/pools/available?environment_id={}", t.environment),
            None,
        )
        .await;
    assert_eq!(theirs["managed"], true, "{theirs}");
    assert_eq!(theirs["owner_user_id"], json!(t.customer));
    assert_eq!(theirs["account_kind"], "customer");
    assert_eq!(theirs["plan"]["max_units"], 16);
    assert_eq!(theirs["plan"]["units_used"], 2);
    assert_eq!(theirs["plan"]["services_used"], 1);
    assert_eq!(theirs["blocked"], false);
    let pools: Vec<Uuid> = theirs["pools"]
        .as_array()
        .unwrap()
        .iter()
        .map(id_of)
        .collect();
    assert_eq!(pools, vec![t.pool]);
    // The customer's own answer is the same account.
    let mine = stack
        .ok(
            &t.customer_cookie,
            Method::GET,
            &format!("/api/pools/available?environment_id={}", t.environment),
            None,
        )
        .await;
    assert_eq!(mine["owner_user_id"], json!(t.customer));
    assert_eq!(mine["plan"]["name"], theirs["plan"]["name"]);
    // Another tenant's customer cannot ask about this environment.
    let (stranger, stranger_cookie) = stack.customer(&t.reseller_cookie, Some(t.plan)).await;
    let (status, _) = call(
        &stack.router,
        Auth::Cookie(&stranger_cookie),
        Method::GET,
        &format!("/api/pools/available?environment_id={}", t.environment),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_ne!(stranger, t.customer);
    let (status, _) = call(
        &stack.router,
        Auth::Cookie(&stack.admin),
        Method::GET,
        &format!("/api/pools/available?environment_id={}", Uuid::new_v4()),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

/// BULGU-05: once an amount is recorded, the currency and its decimals are
/// fixed, because stored amounts are not rescaled. The other settings
/// still change.
#[tokio::test]
async fn the_currency_scale_is_fixed_once_amounts_are_recorded() {
    let stack = stack().await;
    let _t = tenant(&stack).await; // a plan exists, so amounts are recorded
    let current = stack
        .ok(&stack.admin, Method::GET, "/api/billing/settings", None)
        .await;
    let same = json!({
        "currency": current["currency"],
        "minor_decimals": current["minor_decimals"],
        "cpu_millis_per_unit": current["cpu_millis_per_unit"],
        "default_units": current["default_units"],
    });
    for (field, value) in [
        ("currency", json!("EUR")),
        (
            "minor_decimals",
            json!(current["minor_decimals"].as_i64().unwrap() + 1),
        ),
    ] {
        let mut body = same.clone();
        body[field] = value;
        let (status, answer) = call(
            &stack.router,
            Auth::Cookie(&stack.admin),
            Method::PUT,
            "/api/billing/settings",
            Some(body),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{field}: {answer}");
        assert!(answer["error"]
            .as_str()
            .unwrap()
            .contains("cannot change once"));
    }
    let after = stack
        .ok(
            &stack.admin,
            Method::PUT,
            "/api/billing/settings",
            Some(same),
        )
        .await;
    assert_eq!(after["currency"], current["currency"]);
    assert_eq!(after["minor_decimals"], current["minor_decimals"]);
}

/// BULGU-06: a reseller's customer that runs services keeps a plan: with
/// none, the hourly collector would bill the customer nothing while the
/// reseller keeps paying wholesale.
#[tokio::test]
async fn a_customer_with_services_keeps_a_plan() {
    let stack = stack().await;
    let t = tenant(&stack).await;
    let uri = format!("/api/customers/{}", t.customer);
    let (status, answer) = call(
        &stack.router,
        Auth::Cookie(&t.reseller_cookie),
        Method::PATCH,
        &uri,
        Some(json!({ "plan_id": null })),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{answer}");
    assert!(answer["error"].as_str().unwrap().contains("1 service(s)"));
    let still = stack
        .ok(&t.reseller_cookie, Method::GET, "/api/customers", None)
        .await;
    assert!(still
        .as_array()
        .unwrap()
        .iter()
        .any(|a| a["id"] == json!(t.customer) && a["plan_id"] == json!(t.plan)));
    // Another plan is fine; without services the plan can go.
    let other = stack.plan(&t.reseller_cookie, &[t.pool], 16, 4000).await;
    let changed = stack
        .ok(
            &t.reseller_cookie,
            Method::PATCH,
            &uri,
            Some(json!({ "plan_id": other })),
        )
        .await;
    assert_eq!(changed["plan_id"], json!(other));
    sqlx::query("DELETE FROM compose_projects WHERE id = $1")
        .bind(t.service)
        .execute(&stack.state.db)
        .await
        .unwrap();
    let cleared = stack
        .ok(
            &t.reseller_cookie,
            Method::PATCH,
            &uri,
            Some(json!({ "plan_id": null })),
        )
        .await;
    assert_eq!(cleared["plan_id"], Value::Null);
}

/// BULGU-08: assigning a plan takes the account's allocation lock, so a
/// service created meanwhile is judged under the plan; a resize keeps the
/// pool of its reservation; and more CPU is growth that the server's CPU
/// capacity judges even when memory shrinks.
#[tokio::test]
async fn plan_assignment_locks_resizes_keep_the_pool_and_cpu_growth_is_judged() {
    let stack = stack().await;
    let t = tenant(&stack).await;

    // 1. The lock: while a transaction holds the customer's allocation
    //    lock (as every service insert does), `set_plan` waits for it.
    let other = stack.plan(&t.reseller_cookie, &[t.pool], 16, 4000).await;
    let mut holder = stack.state.db.begin().await.unwrap();
    sqlx::query("SELECT lock_allocation('account', $1)")
        .bind(t.customer)
        .execute(&mut *holder)
        .await
        .unwrap();
    let db = stack.state.db.clone();
    let assigning =
        tokio::spawn(async move { db::accounts::set_plan(&db, t.customer, Some(other)).await });
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert!(
        !assigning.is_finished(),
        "set_plan did not wait for the allocation lock"
    );
    holder.commit().await.unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(5), assigning)
        .await
        .expect("set_plan finished once the lock was released")
        .unwrap()
        .unwrap();

    // 2. Scaling the service closes one span and opens the next in the
    //    same pool, through the closed row (no history scan).
    stack
        .ok(
            &t.customer_cookie,
            Method::PUT,
            &format!("/api/compose-projects/{}/resources", t.service),
            Some(json!({ "memory_mb": 512, "redeploy": false })),
        )
        .await;
    let spans: Vec<(Option<Uuid>, i32, bool)> = sqlx::query_as(
        "SELECT pool_id, units, ended_at IS NULL FROM service_allocations
         WHERE service_id = $1 ORDER BY id",
    )
    .bind(t.service)
    .fetch_all(&stack.state.db)
    .await
    .unwrap();
    assert_eq!(
        spans,
        vec![(Some(t.pool), 2, false), (Some(t.pool), 4, true)]
    );

    // 3. CPU growth on a server with a CPU capacity: a service that shrinks
    //    its memory but asks for more CPU than it held must fit.
    let server = stack.server(Some(8192)).await;
    sqlx::query("UPDATE servers SET capacity_cpu_millis = 300 WHERE id = $1")
        .bind(server)
        .execute(&stack.state.db)
        .await
        .unwrap();
    let plain = test_support::user(&stack.state.db, false).await;
    grant_everything(&stack, plain.id).await;
    let plain_cookie = test_support::session_cookie(&stack.state, plain.id).await;
    let (_, environment) = stack.project(&plain_cookie).await;
    let (status, created) = stack
        .create_service(
            Auth::Cookie(&plain_cookie),
            environment,
            json!({ "memory_mb": 256, "server_id": server }),
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{created}");
    let service = id_of(&created["project"]);
    assert_eq!(created["project"]["resource_limits"]["cpu_millis"], 200);
    let refused =
        sqlx::query("UPDATE compose_projects SET memory_mb = 128, cpu_millis = 400 WHERE id = $1")
            .bind(service)
            .execute(&stack.state.db)
            .await
            .unwrap_err();
    assert_eq!(
        crate::error::allocation_refusal(&refused).as_deref(),
        Some("the server has not enough free CPU")
    );
    sqlx::query("UPDATE compose_projects SET memory_mb = 128, cpu_millis = 250 WHERE id = $1")
        .bind(service)
        .execute(&stack.state.db)
        .await
        .unwrap();
}

/// BULGU-09/3: an admin asking for the month of a reseller that does not
/// exist (or is not a reseller) gets `404`, not an empty summary.
#[tokio::test]
async fn the_billing_summary_names_an_unknown_reseller() {
    let stack = stack().await;
    let t = tenant(&stack).await;
    for id in [Uuid::new_v4(), t.customer] {
        let (status, answer) = call(
            &stack.router,
            Auth::Cookie(&stack.admin),
            Method::GET,
            &format!("/api/billing/summary?reseller_id={id}"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{answer}");
    }
    let summary = stack
        .ok(
            &stack.admin,
            Method::GET,
            &format!("/api/billing/summary?reseller_id={}", t.reseller),
            None,
        )
        .await;
    assert_eq!(summary["tenant_id"], json!(t.reseller));
}

/// C/3: a reseller closes a customer with everything it runs in one step:
/// the services are torn down on their servers, the projects deleted, the
/// account gone. A reseller with customers is still refused.
#[tokio::test]
async fn a_manager_can_close_an_account_with_everything_it_runs() {
    let stack = stack().await;
    let t = tenant(&stack).await;
    let agent = Arc::new(MockAdapter::new());
    stack.state.agents.set_override(t.server, agent.clone());
    let uri = format!("/api/customers/{}", t.customer);
    // Without the flag: refused, as before.
    let (status, _) = call(
        &stack.router,
        Auth::Cookie(&t.reseller_cookie),
        Method::DELETE,
        &uri,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    // A reseller with customers: refused even with the flag.
    let (status, _) = call(
        &stack.router,
        Auth::Cookie(&stack.admin),
        Method::DELETE,
        &format!("/api/customers/{}?delete_resources=true", t.reseller),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    // Another tenant's reseller cannot close it at all.
    let b = tenant(&stack).await;
    let (status, _) = call(
        &stack.router,
        Auth::Cookie(&b.reseller_cookie),
        Method::DELETE,
        &format!("{uri}?delete_resources=true"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let (status, closed) = call(
        &stack.router,
        Auth::Cookie(&t.reseller_cookie),
        Method::DELETE,
        &format!("{uri}?delete_resources=true"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{closed}");
    assert_eq!(closed["services"].as_array().unwrap().len(), 1);
    assert_eq!(closed["projects"], 1);
    assert!(agent
        .calls
        .lock()
        .unwrap()
        .iter()
        .any(|c| c.contains("remove_compose_project")));
    let listed = stack
        .ok(&t.reseller_cookie, Method::GET, "/api/customers", None)
        .await;
    assert!(!listed
        .as_array()
        .unwrap()
        .iter()
        .any(|a| a["id"] == json!(t.customer)));
    assert!(db::accounts::load(&stack.state.db, t.customer)
        .await
        .unwrap()
        .is_none());
    let left: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM projects WHERE owner_user_id = $1")
        .bind(t.customer)
        .fetch_one(&stack.state.db)
        .await
        .unwrap();
    assert_eq!(left, 0);
}

/// B/1: the catalogue says how many containers a template runs and what
/// it needs, so a plan customer is not surprised by an out-of-memory kill.
#[tokio::test]
async fn templates_name_their_containers_and_recommended_units() {
    let stack = stack().await;
    let catalogue = stack
        .ok(&stack.admin, Method::GET, "/api/templates", None)
        .await;
    let n8n = catalogue
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["id"] == "n8n")
        .unwrap();
    assert_eq!(n8n["containers"], 2);
    assert_eq!(n8n["recommended_units"], 8);
    for template in catalogue.as_array().unwrap() {
        assert!(template["containers"].as_u64().unwrap() >= 1, "{template}");
        assert!(
            template["recommended_units"].as_u64().unwrap()
                >= template["containers"].as_u64().unwrap(),
            "{template}"
        );
    }
}
