//! Environment lifecycle, summary, clone, and vertical scaling (GENE-266)
//! through the real router: each service on its own server's agent,
//! permissions for users and API keys, and secrets that never surface.

use super::*;
use crate::db::projects::EnvScope;
use crate::services::env_layers;
use panel_core::rbac::Permission as P;

/// A remote server with its own mock agent (status left as created).
async fn remote_server(w: &World, cookie: &str) -> (Uuid, Arc<MockAdapter>) {
    let name = format!("g266-{}", &Uuid::new_v4().simple().to_string()[..10]);
    let (status, created) = call(
        &w.router,
        Auth::Cookie(cookie),
        Method::POST,
        "/api/servers",
        Some(json!({ "name": name, "transport": "ssh_socket", "address": format!("/run/scontrol/remote/{name}.sock") })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let id: Uuid = created["server"]["id"].as_str().unwrap().parse().unwrap();
    let agent = Arc::new(MockAdapter::new());
    w.state.agents.set_override(id, agent.clone());
    (id, agent)
}

async fn place(w: &World, service: Uuid, server: Uuid) {
    sqlx::query("UPDATE compose_projects SET server_id = $1 WHERE id = $2")
        .bind(server)
        .bind(service)
        .execute(&w.state.db)
        .await
        .unwrap();
}

async fn scoped(w: &World, permissions: &[P]) -> String {
    let user = test_support::user(&w.state.db, false).await;
    bind_custom(&w.state, user.id, w.p, permissions).await;
    test_support::session_cookie(&w.state, user.id).await
}

fn calls(agent: &MockAdapter) -> Vec<String> {
    agent.calls.lock().unwrap().clone()
}

async fn status_of(w: &World, service: Uuid) -> String {
    sqlx::query_scalar("SELECT status FROM compose_projects WHERE id = $1")
        .bind(service)
        .fetch_one(&w.state.db)
        .await
        .unwrap()
}

#[tokio::test]
async fn environment_lifecycle_runs_each_service_on_its_own_server() {
    let w = world().await;
    let admin = test_support::user(&w.state.db, true).await;
    let cookie = test_support::session_cookie(&w.state, admin.id).await;
    let (server, remote) = remote_server(&w, &cookie).await;
    place(&w, w.svc_prod, server).await;
    // A second service on this host, one on a server whose agent cannot be
    // reached (no tunnel), and a static site.
    let local_svc = service(&w.state.db, admin.id, w.p_prod).await;
    let unreachable_name = format!("g266-down-{}", &Uuid::new_v4().simple().to_string()[..8]);
    let (status, down) = call(
        &w.router,
        Auth::Cookie(&cookie),
        Method::POST,
        "/api/servers",
        Some(json!({ "name": unreachable_name, "transport": "ssh_socket", "address": format!("/run/scontrol/remote/{unreachable_name}.sock") })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let down_server: Uuid = down["server"]["id"].as_str().unwrap().parse().unwrap();
    let down_svc = service(&w.state.db, admin.id, w.p_prod).await;
    place(&w, down_svc, down_server).await;
    let static_svc = service(&w.state.db, admin.id, w.p_prod).await;
    sqlx::query(
        r#"UPDATE compose_projects SET source = '{"kind":"static","repository_url":"https://example.com/site.git","branch":"main","publish_path":"."}' WHERE id = $1"#,
    )
    .bind(static_svc)
    .execute(&w.state.db)
    .await
    .unwrap();

    let base = format!("/api/projects/{}/environments/{}", w.p, w.p_prod);
    for (action, agent_call) in [
        ("stop", "stop_compose_project"),
        ("start", "start_compose_project"),
        ("restart", "restart_compose_project"),
    ] {
        w.local.calls.lock().unwrap().clear();
        remote.calls.lock().unwrap().clear();
        let (status, report) = call(
            &w.router,
            Auth::Cookie(&cookie),
            Method::POST,
            &format!("{base}/{action}"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{report}");
        assert_eq!(report["action"], action);
        let outcome = |id: Uuid| {
            report["services"]
                .as_array()
                .unwrap()
                .iter()
                .find(|s| s["service_id"] == id.to_string())
                .unwrap_or_else(|| panic!("{id} missing from {report}"))
                .clone()
        };
        assert_eq!(outcome(w.svc_prod)["outcome"], "succeeded");
        assert_eq!(outcome(local_svc)["outcome"], "succeeded");
        assert_eq!(outcome(down_svc)["outcome"], "failed", "{report}");
        assert_eq!(outcome(static_svc)["outcome"], "skipped");
        // The staging service is another environment.
        assert!(!report.to_string().contains(&w.svc_staging.to_string()));
        assert_eq!(report["succeeded"], 2);
        assert_eq!(report["failed"], 1);
        assert_eq!(report["skipped"], 1);
        // The remote service went to its own agent, and only the local
        // service reached this host's agent: nothing falls back to it.
        assert_eq!(calls(&remote), vec![agent_call.to_string()]);
        assert_eq!(calls(&w.local), vec![agent_call.to_string()]);
        if action == "stop" {
            assert_eq!(status_of(&w, w.svc_prod).await, "stopped");
        } else {
            assert_eq!(status_of(&w, w.svc_prod).await, "succeeded");
        }
    }
    let audited: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM audit_log WHERE action LIKE 'environment_%' AND metadata->>'environment_id' = $1",
    )
    .bind(w.p_prod.to_string())
    .fetch_one(&w.state.db)
    .await
    .unwrap();
    assert_eq!(audited, 3);

    // A failing agent fails only its own service.
    remote.fail_next.lock().unwrap().replace((
        "stop_compose_project".into(),
        panel_core::error::CoreError::External("compose said: secret-output".into()),
    ));
    let (status, report) = call(
        &w.router,
        Auth::Cookie(&cookie),
        Method::POST,
        &format!("{base}/stop"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(report["failed"], 2, "{report}");
    assert!(
        !report.to_string().contains("secret-output"),
        "agent output never reaches the answer"
    );

    // The summary reads the same environment in one answer.
    let (status, summary) = call(
        &w.router,
        Auth::Cookie(&cookie),
        Method::GET,
        &format!("{base}/summary"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{summary}");
    assert_eq!(summary["environment"]["id"], w.p_prod.to_string());
    assert_eq!(summary["totals"]["services"], 4);
    let remote_row = summary["services"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["id"] == w.svc_prod.to_string())
        .unwrap();
    assert_eq!(remote_row["server_id"], server.to_string());
    assert!(remote_row["server_name"]
        .as_str()
        .unwrap()
        .starts_with("g266-"));
}

#[tokio::test]
async fn environment_endpoints_enforce_permissions_for_users_and_keys() {
    let w = world().await;
    let base = format!("/api/projects/{}/environments/{}", w.p, w.p_prod);
    let environments = || async {
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM environments WHERE project_id = $1")
            .bind(w.p)
            .fetch_one(&w.state.db)
            .await
            .unwrap()
    };
    let before = environments().await;

    // Nothing granted: everything refused.
    let nobody = scoped(&w, &[]).await;
    for (method, uri) in [
        (Method::POST, format!("{base}/start")),
        (Method::POST, format!("{base}/stop")),
        (Method::POST, format!("{base}/restart")),
        (Method::GET, format!("{base}/summary")),
        (Method::POST, format!("{base}/clone")),
    ] {
        let (status, _) = call(
            &w.router,
            Auth::Cookie(&nobody),
            method.clone(),
            &uri,
            Some(json!({ "name": "copy" })),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{method} {uri}");
    }

    // Read-only: the summary, not the lifecycle.
    let reader = scoped(&w, &[P::ProjectsRead, P::ServicesRead]).await;
    let (status, summary) = call(
        &w.router,
        Auth::Cookie(&reader),
        Method::GET,
        &format!("{base}/summary"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    // Created without a deployment: `queued` with no job is not deploying.
    assert_eq!(summary["totals"]["deploying"], 0, "{summary}");
    assert_eq!(summary["totals"]["not_deployed"], 1, "{summary}");
    for action in ["start", "stop", "restart"] {
        let (status, _) = call(
            &w.router,
            Auth::Cookie(&reader),
            Method::POST,
            &format!("{base}/{action}"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{action}");
    }
    assert!(
        calls(&w.local).is_empty(),
        "a refused request reaches no agent"
    );

    // An environment binding does not reach the sibling environment.
    let staging_only = test_support::user(&w.state.db, false).await;
    bind(
        &w.state,
        staging_only.id,
        "project-admin",
        panel_core::rbac::Scope::Environment {
            project_id: w.p,
            environment_id: w.p_staging,
        },
    )
    .await;
    let staging_cookie = test_support::session_cookie(&w.state, staging_only.id).await;
    let (status, _) = call(
        &w.router,
        Auth::Cookie(&staging_cookie),
        Method::POST,
        &format!("{base}/stop"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = call(
        &w.router,
        Auth::Cookie(&staging_cookie),
        Method::POST,
        &format!("/api/projects/{}/environments/{}/stop", w.p, w.p_staging),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    // ... and cannot clone it into the project (needs project grants).
    let (status, _) = call(
        &w.router,
        Auth::Cookie(&staging_cookie),
        Method::POST,
        &format!("/api/projects/{}/environments/{}/clone", w.p, w.p_staging),
        Some(json!({ "name": "copy" })),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // Clone needs every permission it uses, before anything changes.
    let partial = scoped(
        &w,
        &[
            P::ProjectsRead,
            P::ServicesRead,
            P::VariablesRead,
            P::ProjectsUpdate,
            P::ServicesCreate,
        ],
    )
    .await;
    let (status, _) = call(
        &w.router,
        Auth::Cookie(&partial),
        Method::POST,
        &format!("{base}/clone"),
        Some(json!({ "name": "copy" })),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "variables:update missing");
    let cloner = scoped(
        &w,
        &[
            P::ProjectsRead,
            P::ServicesRead,
            P::VariablesRead,
            P::ProjectsUpdate,
            P::ServicesCreate,
            P::VariablesUpdate,
        ],
    )
    .await;
    let (status, _) = call(
        &w.router,
        Auth::Cookie(&cloner),
        Method::POST,
        &format!("{base}/clone"),
        Some(json!({ "name": "copy", "deploy": true })),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "deploy needs services:deploy"
    );
    assert_eq!(
        environments().await,
        before,
        "a refused clone changes nothing"
    );
    let (status, cloned) = call(
        &w.router,
        Auth::Cookie(&cloner),
        Method::POST,
        &format!("{base}/clone"),
        Some(json!({ "name": "Copy One" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{cloned}");
    assert_eq!(cloned["environment"]["slug"], "copy-one");
    assert_eq!(environments().await, before + 1);

    // API keys: checked against the key's grants and its owner's.
    let admin = test_support::user(&w.state.db, true).await;
    let admin_cookie = test_support::session_cookie(&w.state, admin.id).await;
    let (status, created) = call(&w.router, Auth::Cookie(&admin_cookie), Method::POST, "/api/api-keys", Some(json!({
        "name": "env-reader",
        "grants": [{ "permission": "services:read", "scope": { "kind": "project", "project_id": w.p } }],
    }))).await;
    assert_eq!(status, StatusCode::CREATED);
    let reader_key = created["token"].as_str().unwrap().to_string();
    let (status, _) = call(
        &w.router,
        Auth::Bearer(&reader_key),
        Method::GET,
        &format!("{base}/summary"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = call(
        &w.router,
        Auth::Bearer(&reader_key),
        Method::POST,
        &format!("{base}/stop"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = call(
        &w.router,
        Auth::Bearer(&reader_key),
        Method::POST,
        &format!("{base}/clone"),
        Some(json!({ "name": "by-key" })),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (_, q_env) = call(
        &w.router,
        Auth::Cookie(&admin_cookie),
        Method::GET,
        &format!("/api/projects/{}", w.q),
        None,
    )
    .await;
    let q_prod = q_env["environments"][0]["id"].as_str().unwrap();
    let (status, _) = call(
        &w.router,
        Auth::Bearer(&reader_key),
        Method::GET,
        &format!("/api/projects/{}/environments/{q_prod}/summary", w.q),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "another project");

    let (status, created) = call(&w.router, Auth::Cookie(&admin_cookie), Method::POST, "/api/api-keys", Some(json!({
        "name": "env-operator",
        "grants": [{ "permission": "services:deploy", "scope": { "kind": "environment", "project_id": w.p, "environment_id": w.p_prod } }],
    }))).await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let operator_key = created["token"].as_str().unwrap().to_string();
    let (status, _) = call(
        &w.router,
        Auth::Bearer(&operator_key),
        Method::POST,
        &format!("{base}/restart"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    // A key never exceeds its owner: an owner who lost the grant takes the
    // key's power with it.
    let owner = test_support::user(&w.state.db, false).await;
    bind_custom(&w.state, owner.id, w.p, &[P::ServicesDeploy]).await;
    let owner_cookie = test_support::session_cookie(&w.state, owner.id).await;
    let (status, created) = call(&w.router, Auth::Cookie(&owner_cookie), Method::POST, "/api/api-keys", Some(json!({
        "name": "owner-key",
        "grants": [{ "permission": "services:deploy", "scope": { "kind": "project", "project_id": w.p } }],
    }))).await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let owner_key = created["token"].as_str().unwrap().to_string();
    let (status, _) = call(
        &w.router,
        Auth::Bearer(&owner_key),
        Method::POST,
        &format!("{base}/stop"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    sqlx::query("DELETE FROM role_bindings WHERE user_id = $1")
        .bind(owner.id)
        .execute(&w.state.db)
        .await
        .unwrap();
    let (status, _) = call(
        &w.router,
        Auth::Bearer(&owner_key),
        Method::POST,
        &format!("{base}/stop"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn mcp_environment_tools_check_the_same_permissions() {
    let w = world().await;
    let admin = test_support::user(&w.state.db, true).await;
    let admin_cookie = test_support::session_cookie(&w.state, admin.id).await;
    let (status, created) = call(&w.router, Auth::Cookie(&admin_cookie), Method::POST, "/api/api-keys", Some(json!({
        "name": "mcp-env",
        "grants": [{ "permission": "services:read", "scope": { "kind": "project", "project_id": w.p } }],
    }))).await;
    assert_eq!(status, StatusCode::CREATED);
    let token = created["token"].as_str().unwrap().to_string();
    let tool = |name: &str, environment: Uuid| {
        json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": { "name": name, "arguments": { "environment_id": environment } },
        })
    };
    let is_error = |response: &Value| response["result"]["isError"].as_bool().unwrap();
    let (_, response) = call(
        &w.router,
        Auth::Bearer(&token),
        Method::POST,
        "/api/mcp",
        Some(tool("environment_summary", w.p_prod)),
    )
    .await;
    assert!(!is_error(&response), "{response}");
    assert!(response.to_string().contains(&w.svc_prod.to_string()));
    for name in [
        "start_environment",
        "stop_environment",
        "restart_environment",
    ] {
        let (_, response) = call(
            &w.router,
            Auth::Bearer(&token),
            Method::POST,
            "/api/mcp",
            Some(tool(name, w.p_prod)),
        )
        .await;
        assert!(is_error(&response), "{name}: {response}");
        assert!(response.to_string().contains("permission denied"));
    }
    assert!(calls(&w.local).is_empty());
    let (_, response) = call(
        &w.router,
        Auth::Cookie(&admin_cookie),
        Method::POST,
        "/api/mcp",
        Some(tool("stop_environment", w.p_prod)),
    )
    .await;
    assert!(!is_error(&response), "{response}");
    assert_eq!(calls(&w.local), vec!["stop_compose_project".to_string()]);
}

#[tokio::test]
async fn cloning_copies_sealed_variables_and_never_returns_them() {
    let _guard = test_support::QUEUE_TESTS.lock().await;
    let w = world().await;
    let admin = test_support::user(&w.state.db, true).await;
    let cookie = test_support::session_cookie(&w.state, admin.id).await;
    let secrets = [
        format!("envsecret-{}", Uuid::new_v4()),
        format!("svcsecret-{}", Uuid::new_v4()),
    ];
    let base = format!("/api/projects/{}/environments/{}", w.p, w.p_prod);
    let mut bodies = Vec::new();
    let (status, body) = call(&w.router, Auth::Cookie(&cookie), Method::PUT, &format!("{base}/variables"),
        Some(json!({ "variables": [{ "key": "DB_URL", "value": secrets[0] }, { "key": "REGION", "value": "eu" }] }))).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = call(
        &w.router,
        Auth::Cookie(&cookie),
        Method::PUT,
        &format!("/api/compose-projects/{}/variables", w.svc_prod),
        Some(json!({ "variables": [{ "key": "API_TOKEN", "value": secrets[1] }] })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    // Limits, a domain, and a deploy key on the original.
    sqlx::query("UPDATE compose_projects SET memory_mb = 256, cpu_millis = 500, deploy_public_key = 'ssh-ed25519 AAAA', tags = '{web}' WHERE id = $1")
        .bind(w.svc_prod)
        .execute(&w.state.db)
        .await
        .unwrap();
    let host_port: i32 = sqlx::query_scalar(
        "SELECT p FROM generate_series(40000, 49999) p
         WHERE NOT EXISTS (SELECT 1 FROM compose_project_domains WHERE host_port = p) LIMIT 1",
    )
    .fetch_one(&w.state.db)
    .await
    .unwrap();
    sqlx::query("INSERT INTO compose_project_domains (id, project_id, domain, service_name, container_port, host_port) VALUES ($1, $2, $3, 'web', 80, $4)")
        .bind(Uuid::new_v4())
        .bind(w.svc_prod)
        .bind(format!("{}.example.com", Uuid::new_v4().simple()))
        .bind(host_port)
        .execute(&w.state.db)
        .await
        .unwrap();
    // A database service in the same environment.
    let db_slug = format!("db{}", &Uuid::new_v4().simple().to_string()[..10]);
    let (status, database) = call(&w.router, Auth::Cookie(&cookie), Method::POST, "/api/database-services",
        Some(json!({ "name": "Main DB", "slug": db_slug, "engine": "postgres", "environment_id": w.p_prod, "deploy": false }))).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{database}");
    let db_id: Uuid = database["service"]["project"]["id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();

    let (status, cloned) = call(
        &w.router,
        Auth::Cookie(&cookie),
        Method::POST,
        &format!("{base}/clone"),
        Some(json!({ "name": "Clone Test", "deploy": true })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{cloned}");
    bodies.push(cloned.to_string());
    let new_env: Uuid = cloned["environment"]["id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let copies = cloned["services"].as_array().unwrap();
    assert_eq!(copies.len(), 2, "{cloned}");
    assert_eq!(cloned["deployments"].as_array().unwrap().len(), 2);
    let copy_of = |source: Uuid| -> Uuid {
        copies
            .iter()
            .find(|c| c["source_id"] == source.to_string())
            .unwrap()["id"]
            .as_str()
            .unwrap()
            .parse()
            .unwrap()
    };
    let web_copy = copy_of(w.svc_prod);
    let db_copy = copy_of(db_id);
    assert!(copies.iter().any(|c| c["needs_git_credentials"] == true));

    // The values arrive intact, sealed under the new scopes.
    let original = env_layers::merged_for_service(&w.state.db, &w.state.secret_box, w.svc_prod)
        .await
        .unwrap();
    let copied = env_layers::merged_for_service(&w.state.db, &w.state.secret_box, web_copy)
        .await
        .unwrap();
    assert_eq!(original.0, copied.0);
    assert!(copied
        .0
        .contains(&("API_TOKEN".to_string(), secrets[1].clone())));
    assert!(copied
        .0
        .contains(&("DB_URL".to_string(), secrets[0].clone())));
    let pool = w.state.db.clone();
    let sealed = |scope: EnvScope| {
        let pool = pool.clone();
        async move {
            db::projects::layer_variables(&pool, scope)
                .await
                .unwrap()
                .into_iter()
                .map(|v| v.value_sealed)
                .collect::<Vec<_>>()
        }
    };
    let old_env = sealed(EnvScope::Environment(w.p_prod)).await;
    let new_env_sealed = sealed(EnvScope::Environment(new_env)).await;
    assert_eq!(old_env.len(), new_env_sealed.len());
    assert!(
        old_env.iter().all(|c| !new_env_sealed.contains(c)),
        "re-sealed, not copied"
    );
    for text in new_env_sealed.iter().chain(&old_env) {
        for secret in &secrets {
            assert!(!String::from_utf8_lossy(text).contains(secret.as_str()));
        }
    }

    // Definitions copied; domains, keys, and history not.
    let web = db::compose_projects::find_by_id(&w.state.db, web_copy)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(web.environment_id, new_env);
    assert_eq!(web.tags, vec!["web".to_string()]);
    assert_eq!(
        web.resource_limits.map(|l| (l.memory_mb, l.cpu_millis)),
        Some((256, 500))
    );
    assert!(db::compose_projects::list_domains(&w.state.db, web_copy)
        .await
        .unwrap()
        .is_empty());
    let key: Option<String> =
        sqlx::query_scalar("SELECT deploy_public_key FROM compose_projects WHERE id = $1")
            .bind(web_copy)
            .fetch_one(&w.state.db)
            .await
            .unwrap();
    assert!(key.is_none());

    // The database copy has its own port and credentials.
    let old_row = db::database_services::find(&w.state.db, db_id)
        .await
        .unwrap()
        .unwrap();
    let new_row = db::database_services::find(&w.state.db, db_copy)
        .await
        .unwrap()
        .unwrap();
    assert_ne!(old_row.loopback_port, new_row.loopback_port);
    let old_creds =
        crate::services::database_services::open(&w.state.secret_box, &old_row).unwrap();
    let new_creds =
        crate::services::database_services::open(&w.state.secret_box, &new_row).unwrap();
    assert_ne!(old_creds.password, new_creds.password);

    // Nothing the clone answered, audited, or summarizes holds a value.
    let (_, summary) = call(
        &w.router,
        Auth::Cookie(&cookie),
        Method::GET,
        &format!("/api/projects/{}/environments/{new_env}/summary", w.p),
        None,
    )
    .await;
    bodies.push(summary.to_string());
    assert_eq!(
        summary["totals"]["deploying"], 2,
        "both copies have a queued job: {summary}"
    );
    assert_eq!(summary["totals"]["not_deployed"], 0);
    assert_eq!(cloned["deploy_failures"], json!([]));
    let audit: Vec<String> = sqlx::query_scalar("SELECT metadata::text FROM audit_log WHERE action = 'clone_environment' AND metadata->>'new_environment_id' = $1")
        .bind(new_env.to_string())
        .fetch_all(&w.state.db)
        .await
        .unwrap();
    assert_eq!(audit.len(), 1);
    for text in bodies.iter().chain(&audit) {
        for secret in secrets
            .iter()
            .chain([&old_creds.password, &new_creds.password])
        {
            assert!(
                !text.contains(secret.as_str()),
                "a value leaked into {text}"
            );
        }
    }

    // Cloning again under the same slug is refused, and changes nothing.
    let (status, _) = call(
        &w.router,
        Auth::Cookie(&cookie),
        Method::POST,
        &format!("{base}/clone"),
        Some(json!({ "name": "Clone Test" })),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    sqlx::query("DELETE FROM compose_deployments WHERE project_id = ANY($1)")
        .bind(vec![web_copy, db_copy])
        .execute(&w.state.db)
        .await
        .unwrap();
}

#[tokio::test]
async fn cloning_refuses_a_server_that_cannot_take_the_copies() {
    let w = world().await;
    let admin = test_support::user(&w.state.db, true).await;
    let cookie = test_support::session_cookie(&w.state, admin.id).await;
    // Created offline (no tunnel): copies must not go there, nor anywhere else.
    let (server, _) = remote_server(&w, &cookie).await;
    place(&w, w.svc_prod, server).await;
    let before: i64 = sqlx::query_scalar("SELECT count(*) FROM environments WHERE project_id = $1")
        .bind(w.p)
        .fetch_one(&w.state.db)
        .await
        .unwrap();
    let (status, body) = call(
        &w.router,
        Auth::Cookie(&cookie),
        Method::POST,
        &format!("/api/projects/{}/environments/{}/clone", w.p, w.p_prod),
        Some(json!({ "name": "copy" })),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    let after: i64 = sqlx::query_scalar("SELECT count(*) FROM environments WHERE project_id = $1")
        .bind(w.p)
        .fetch_one(&w.state.db)
        .await
        .unwrap();
    assert_eq!(before, after);
}

#[tokio::test]
async fn resources_are_set_in_whole_units_with_their_own_permissions() {
    let _guard = test_support::QUEUE_TESTS.lock().await;
    let w = world().await;
    let uri = format!("/api/compose-projects/{}/resources", w.svc_prod);
    let reader = scoped(&w, &[P::ServicesRead]).await;
    let (status, _) = call(
        &w.router,
        Auth::Cookie(&reader),
        Method::PUT,
        &uri,
        Some(json!({ "memory_mb": 256, "cpu_millis": 500 })),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let updater = scoped(&w, &[P::ServicesRead, P::ServicesUpdate]).await;
    for bad in [
        json!({ "memory_mb": 200, "cpu_millis": 500 }),
        json!({ "memory_mb": 0, "cpu_millis": 500 }),
        // (Memory alone is valid since GENE-267: it gets the CPU share of
        // its units. CPU alone is not.)
        json!({ "cpu_millis": 500 }),
        json!({ "memory_mb": 256, "cpu_millis": 10 }),
        json!({ "memory_mb": 256, "cpu_millis": 500, "replicas": 2 }),
    ] {
        let (status, body) = call(
            &w.router,
            Auth::Cookie(&updater),
            Method::PUT,
            &uri,
            Some(bad.clone()),
        )
        .await;
        assert!(
            status == StatusCode::BAD_REQUEST || status == StatusCode::UNPROCESSABLE_ENTITY,
            "{bad}: {status} {body}"
        );
    }
    let (status, _) = call(
        &w.router,
        Auth::Cookie(&updater),
        Method::PUT,
        &uri,
        Some(json!({ "memory_mb": 384, "cpu_millis": 750, "redeploy": true })),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "redeploy needs services:deploy"
    );
    let (status, body) = call(
        &w.router,
        Auth::Cookie(&updater),
        Method::PUT,
        &uri,
        Some(json!({ "memory_mb": 384, "cpu_millis": 750 })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body["project"]["resource_limits"],
        json!({ "memory_mb": 384, "cpu_millis": 750 })
    );
    assert!(body["deployment"].is_null());

    let deployer = scoped(&w, &[P::ServicesRead, P::ServicesUpdate, P::ServicesDeploy]).await;
    let (status, body) = call(
        &w.router,
        Auth::Cookie(&deployer),
        Method::PUT,
        &uri,
        Some(json!({ "memory_mb": 512, "cpu_millis": 1000, "redeploy": true })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["deployment"]["status"], "queued");
    let (status, body) = call(
        &w.router,
        Auth::Cookie(&deployer),
        Method::PUT,
        &uri,
        Some(json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body["project"]["resource_limits"].is_null());
    sqlx::query("DELETE FROM compose_deployments WHERE project_id = $1")
        .bind(w.svc_prod)
        .execute(&w.state.db)
        .await
        .unwrap();
}
