//! Role-based access control: the permission catalog, scopes, built-in
//! roles, and the pure checks panel-api's extractors run.
//!
//! Every check is fail-closed: a permission is held only through an explicit
//! grant whose scope covers the target. A principal with no grant, an unknown
//! permission string, or a grant at a narrower scope is refused. Nothing is
//! paywalled; every permission can be granted to anyone.

use serde::{Deserialize, Serialize};
use std::fmt;
use std::str::FromStr;
use uuid::Uuid;

/// One `resource:action` pair. The string form is what the database and the
/// API carry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Permission {
    ProjectsRead,
    ProjectsCreate,
    ProjectsUpdate,
    ProjectsDelete,
    ServicesRead,
    ServicesCreate,
    ServicesUpdate,
    ServicesDelete,
    ServicesDeploy,
    ServicesTerminal,
    TemplatesInstall,
    VariablesRead,
    VariablesUpdate,
    ServersRead,
    ServersManage,
    AccessManage,
    SystemAdmin,
    CustomersManage,
    PlansManage,
    BillingRead,
    PoolsManage,
}

impl Permission {
    pub const ALL: [Permission; 21] = [
        Permission::ProjectsRead,
        Permission::ProjectsCreate,
        Permission::ProjectsUpdate,
        Permission::ProjectsDelete,
        Permission::ServicesRead,
        Permission::ServicesCreate,
        Permission::ServicesUpdate,
        Permission::ServicesDelete,
        Permission::ServicesDeploy,
        Permission::ServicesTerminal,
        Permission::TemplatesInstall,
        Permission::VariablesRead,
        Permission::VariablesUpdate,
        Permission::ServersRead,
        Permission::ServersManage,
        Permission::AccessManage,
        Permission::SystemAdmin,
        Permission::CustomersManage,
        Permission::PlansManage,
        Permission::BillingRead,
        Permission::PoolsManage,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Permission::ProjectsRead => "projects:read",
            Permission::ProjectsCreate => "projects:create",
            Permission::ProjectsUpdate => "projects:update",
            Permission::ProjectsDelete => "projects:delete",
            Permission::ServicesRead => "services:read",
            Permission::ServicesCreate => "services:create",
            Permission::ServicesUpdate => "services:update",
            Permission::ServicesDelete => "services:delete",
            Permission::ServicesDeploy => "services:deploy",
            Permission::ServicesTerminal => "services:terminal",
            Permission::TemplatesInstall => "templates:install",
            Permission::VariablesRead => "variables:read",
            Permission::VariablesUpdate => "variables:update",
            Permission::ServersRead => "servers:read",
            Permission::ServersManage => "servers:manage",
            Permission::AccessManage => "access:manage",
            Permission::SystemAdmin => "system:admin",
            Permission::CustomersManage => "customers:manage",
            Permission::PlansManage => "plans:manage",
            Permission::BillingRead => "billing:read",
            Permission::PoolsManage => "pools:manage",
        }
    }

    pub fn description(self) -> &'static str {
        match self {
            Permission::ProjectsRead => "See projects and their environments",
            Permission::ProjectsCreate => "Create projects",
            Permission::ProjectsUpdate => {
                "Rename projects, add environments, edit shared variables"
            }
            Permission::ProjectsDelete => "Delete projects and environments",
            Permission::ServicesRead => "See services, deployments, logs, and domains",
            Permission::ServicesCreate => "Create services",
            Permission::ServicesUpdate => {
                "Change domains, Git access, registries, webhooks, and a service's description and tags"
            }
            Permission::ServicesDelete => "Delete services",
            Permission::ServicesDeploy => "Deploy, stop, cancel, and roll back services",
            Permission::ServicesTerminal => "Open an interactive shell inside a service container",
            Permission::TemplatesInstall => "Install vetted templates in an environment",
            Permission::VariablesRead => "See variable names (values are never returned)",
            Permission::VariablesUpdate => "Write service variables",
            Permission::ServersRead => "See servers and their status",
            Permission::ServersManage => "Add, rotate, drain, and remove servers",
            Permission::AccessManage => "Manage roles and role bindings",
            Permission::SystemAdmin => "Server-wide settings (registries, backups, alerts, ...)",
            Permission::CustomersManage => {
                "Create, suspend, and delete the accounts of one's own customers; assign plans and credit"
            }
            Permission::PlansManage => "Define plans: quotas, pools, and retail prices",
            Permission::BillingRead => "See usage, statements, and prices of one's own account and customers",
            Permission::PoolsManage => {
                "Manage server pools, server capacity, reseller pool access, and wholesale prices"
            }
        }
    }

    /// Whether a project or environment binding can carry this permission.
    /// The rest exist only at global scope; a narrower grant of one of them
    /// grants nothing.
    pub fn is_scopable(self) -> bool {
        matches!(
            self,
            Permission::ProjectsRead
                | Permission::ProjectsUpdate
                | Permission::ProjectsDelete
                | Permission::ServicesRead
                | Permission::ServicesCreate
                | Permission::ServicesUpdate
                | Permission::ServicesDelete
                | Permission::ServicesDeploy
                | Permission::ServicesTerminal
                | Permission::TemplatesInstall
                | Permission::VariablesRead
                | Permission::VariablesUpdate
        )
    }

    /// Whether an API key may carry this permission. Role and binding
    /// management and server-wide administration need an interactive session
    /// (and its 2FA).
    pub fn allowed_for_api_keys(self) -> bool {
        !matches!(self, Permission::AccessManage | Permission::SystemAdmin)
    }

    /// Whether a member of a reseller's tenant may hold this permission at
    /// global scope. These act only inside the caller's own tenant (every
    /// endpoint behind them filters by it); the other global permissions
    /// reach servers, roles, and settings shared by all tenants.
    pub fn is_tenant_safe(self) -> bool {
        matches!(
            self,
            Permission::ProjectsCreate
                | Permission::CustomersManage
                | Permission::PlansManage
                | Permission::BillingRead
        )
    }
}

impl fmt::Display for Permission {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for Permission {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Permission::ALL
            .into_iter()
            .find(|p| p.as_str() == s)
            .ok_or_else(|| format!("unknown permission '{s}'"))
    }
}

impl Serialize for Permission {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for Permission {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let s = String::deserialize(deserializer)?;
        s.parse().map_err(serde::de::Error::custom)
    }
}

/// Where a grant applies. A project scope covers the project and all of its
/// environments; an environment scope covers that environment only.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Scope {
    Global,
    Project {
        project_id: Uuid,
    },
    Environment {
        project_id: Uuid,
        environment_id: Uuid,
    },
}

/// What a request touches, resolved from its path (a service resolves to
/// its environment).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Target {
    Global,
    Project(Uuid),
    Environment { project: Uuid, environment: Uuid },
}

impl Scope {
    pub fn covers(&self, target: Target) -> bool {
        match (self, target) {
            (Scope::Global, _) => true,
            (Scope::Project { project_id }, Target::Project(p)) => *project_id == p,
            (Scope::Project { project_id }, Target::Environment { project, .. }) => {
                *project_id == project
            }
            (
                Scope::Environment {
                    project_id,
                    environment_id,
                },
                Target::Environment {
                    project,
                    environment,
                },
            ) => *project_id == project && *environment_id == environment,
            _ => false,
        }
    }

    fn touches_project(&self, project: Uuid) -> bool {
        match self {
            Scope::Global => true,
            Scope::Project { project_id } | Scope::Environment { project_id, .. } => {
                *project_id == project
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Grant {
    pub permission: Permission,
    pub scope: Scope,
}

impl Grant {
    fn allows(&self, permission: Permission, target: Target) -> bool {
        self.permission == permission
            && self.scope.covers(target)
            && (permission.is_scopable() || self.scope == Scope::Global)
    }
}

/// The grants one party holds. `superuser` is the installation admin
/// (`users.is_admin`), who holds every permission everywhere.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GrantSet {
    pub superuser: bool,
    pub grants: Vec<Grant>,
}

impl GrantSet {
    pub fn superuser() -> Self {
        Self {
            superuser: true,
            grants: Vec::new(),
        }
    }

    pub fn new(grants: Vec<Grant>) -> Self {
        Self {
            superuser: false,
            grants,
        }
    }

    pub fn allows(&self, permission: Permission, target: Target) -> bool {
        self.superuser || self.grants.iter().any(|g| g.allows(permission, target))
    }

    /// Whether the permission is held anywhere inside `project` (the project
    /// itself or one of its environments). Used to list projects a user can
    /// reach only through an environment binding.
    pub fn allows_within(&self, permission: Permission, project: Uuid) -> bool {
        self.superuser
            || self.grants.iter().any(|g| {
                g.permission == permission
                    && g.scope.touches_project(project)
                    && (permission.is_scopable() || g.scope == Scope::Global)
            })
    }
}

/// Narrows the grants of a member of a reseller's tenant to that tenant, so
/// no role binding, however broad, reaches another tenant's data:
///
/// - a global grant of a scopable permission becomes one grant per project
///   of the tenant;
/// - a project or environment grant survives only inside the tenant;
/// - a global-only permission survives only when it is
///   [`Permission::is_tenant_safe`].
///
/// `tenant_projects` is what the account may reach at most: for a reseller
/// the projects of its tenant, for a reseller's customer its own projects.
pub fn confine_to_tenant(grants: Vec<Grant>, tenant_projects: &[Uuid]) -> Vec<Grant> {
    let mut confined = Vec::with_capacity(grants.len());
    for grant in grants {
        match grant.scope {
            Scope::Global if grant.permission.is_scopable() => {
                confined.extend(tenant_projects.iter().map(|project_id| Grant {
                    permission: grant.permission,
                    scope: Scope::Project {
                        project_id: *project_id,
                    },
                }));
            }
            Scope::Global => {
                if grant.permission.is_tenant_safe() {
                    confined.push(grant);
                }
            }
            Scope::Project { project_id } | Scope::Environment { project_id, .. } => {
                if tenant_projects.contains(&project_id) {
                    confined.push(grant);
                }
            }
        }
    }
    confined
}

/// What the owner of a project holds on it without any binding.
pub const PROJECT_OWNER_PERMISSIONS: &[Permission] = &[
    Permission::ServicesTerminal,
    Permission::TemplatesInstall,
    Permission::ProjectsRead,
    Permission::ProjectsUpdate,
    Permission::ProjectsDelete,
    Permission::ServicesRead,
    Permission::ServicesCreate,
    Permission::ServicesUpdate,
    Permission::ServicesDelete,
    Permission::ServicesDeploy,
    Permission::VariablesRead,
    Permission::VariablesUpdate,
];

/// What a reseller holds on its customers' projects: enough to see what is
/// billed, stop it, and remove it, but not to read variables, open a shell,
/// or change what runs.
pub const RESELLER_PROJECT_PERMISSIONS: &[Permission] = &[
    Permission::ProjectsRead,
    Permission::ProjectsDelete,
    Permission::ServicesRead,
    Permission::ServicesDelete,
    Permission::ServicesDeploy,
];

/// Global permissions a reseller account holds by being one.
pub const RESELLER_PERMISSIONS: &[Permission] = &[
    Permission::ProjectsCreate,
    Permission::CustomersManage,
    Permission::PlansManage,
    Permission::BillingRead,
];

/// Global permissions a customer with a plan (or of a reseller) holds.
pub const CUSTOMER_PERMISSIONS: &[Permission] =
    &[Permission::ProjectsCreate, Permission::BillingRead];

/// The authority behind one request: the user's grants, narrowed by an API
/// key's own grants when the request carries one. A key never exceeds its
/// owner, and removing the owner's role disables the key's matching scopes
/// at once.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Authority {
    pub user: GrantSet,
    pub key: Option<GrantSet>,
}

impl Authority {
    pub fn allows(&self, permission: Permission, target: Target) -> bool {
        self.user.allows(permission, target)
            && self
                .key
                .as_ref()
                .is_none_or(|key| key.allows(permission, target))
    }

    pub fn allows_within(&self, permission: Permission, project: Uuid) -> bool {
        self.user.allows_within(permission, project)
            && self
                .key
                .as_ref()
                .is_none_or(|key| key.allows_within(permission, project))
    }
}

/// A role shipped with the panel. Built-in roles cannot be edited or
/// deleted, so a binding to one always means the same thing.
pub struct BuiltinRole {
    pub name: &'static str,
    pub description: &'static str,
    pub permissions: &'static [Permission],
}

pub const BUILTIN_ROLES: &[BuiltinRole] = &[
    BuiltinRole {
        name: "admin",
        description: "Every permission. Bind globally for a full administrator.",
        permissions: &Permission::ALL,
    },
    BuiltinRole {
        name: "reseller-staff",
        description: "Manage the platform's own customers, plans, and billing (bind globally to a platform account; a reseller's customer gains nothing from it)",
        permissions: &[
            Permission::CustomersManage,
            Permission::PlansManage,
            Permission::BillingRead,
        ],
    },
    BuiltinRole {
        name: "billing-viewer",
        description: "See usage and statements (bind globally)",
        permissions: &[Permission::BillingRead],
    },
    BuiltinRole {
        name: "project-admin",
        description: "Full control of the projects, environments, and services in scope",
        permissions: &[
            Permission::ServicesTerminal,
            Permission::TemplatesInstall,
            Permission::ProjectsRead,
            Permission::ProjectsUpdate,
            Permission::ProjectsDelete,
            Permission::ServicesRead,
            Permission::ServicesCreate,
            Permission::ServicesUpdate,
            Permission::ServicesDelete,
            Permission::ServicesDeploy,
            Permission::VariablesRead,
            Permission::VariablesUpdate,
        ],
    },
    BuiltinRole {
        name: "developer",
        description: "Create, configure, and deploy services; edit variables",
        permissions: &[
            Permission::ProjectsRead,
            Permission::ServicesRead,
            Permission::ServicesCreate,
            Permission::ServicesUpdate,
            Permission::ServicesDeploy,
            Permission::VariablesRead,
            Permission::VariablesUpdate,
        ],
    },
    BuiltinRole {
        name: "deployer",
        description: "Trigger deployments and rollbacks (for CI)",
        permissions: &[
            Permission::ProjectsRead,
            Permission::ServicesRead,
            Permission::ServicesDeploy,
        ],
    },
    BuiltinRole {
        name: "viewer",
        description: "Read-only access; variable names but never values",
        permissions: &[
            Permission::ProjectsRead,
            Permission::ServicesRead,
            Permission::VariablesRead,
        ],
    },
];

/// Most grants one API key may carry.
pub const MAX_KEY_GRANTS: usize = 64;

/// Checks the grants requested for a new API key: at least one, a bounded
/// number, only key-eligible permissions, and global-only permissions only at
/// global scope (a narrower grant of one would silently grant nothing).
pub fn validate_key_grants(grants: &[Grant]) -> Result<(), String> {
    if grants.is_empty() {
        return Err("an API key needs at least one permission".into());
    }
    if grants.len() > MAX_KEY_GRANTS {
        return Err(format!(
            "an API key holds at most {MAX_KEY_GRANTS} permissions"
        ));
    }
    for grant in grants {
        if !grant.permission.allowed_for_api_keys() {
            return Err(format!(
                "{} cannot be granted to an API key",
                grant.permission
            ));
        }
        if !grant.permission.is_scopable() && grant.scope != Scope::Global {
            return Err(format!("{} exists only at global scope", grant.permission));
        }
    }
    Ok(())
}

/// Role names: lowercase letters, digits, and dashes, 2–40 characters.
pub fn is_valid_role_name(name: &str) -> bool {
    (2..=40).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        && !name.starts_with('-')
        && !name.ends_with('-')
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids() -> (Uuid, Uuid, Uuid) {
        (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4())
    }

    #[test]
    fn permission_strings_round_trip() {
        for permission in Permission::ALL {
            assert_eq!(permission.as_str().parse::<Permission>(), Ok(permission));
        }
        assert!("services:*".parse::<Permission>().is_err());
        assert!("".parse::<Permission>().is_err());
    }

    #[test]
    fn no_grants_means_no_access() {
        let set = GrantSet::default();
        for permission in Permission::ALL {
            assert!(!set.allows(permission, Target::Global));
        }
    }

    #[test]
    fn superuser_holds_everything() {
        let (p, e, _) = ids();
        let set = GrantSet::superuser();
        assert!(set.allows(Permission::SystemAdmin, Target::Global));
        assert!(set.allows(
            Permission::ServicesDeploy,
            Target::Environment {
                project: p,
                environment: e
            }
        ));
    }

    #[test]
    fn project_scope_covers_its_environments_only() {
        let (p, e, other) = ids();
        let set = GrantSet::new(vec![Grant {
            permission: Permission::ServicesDeploy,
            scope: Scope::Project { project_id: p },
        }]);
        assert!(set.allows(Permission::ServicesDeploy, Target::Project(p)));
        assert!(set.allows(
            Permission::ServicesDeploy,
            Target::Environment {
                project: p,
                environment: e
            }
        ));
        assert!(!set.allows(Permission::ServicesDeploy, Target::Project(other)));
        assert!(!set.allows(Permission::ServicesDeploy, Target::Global));
        assert!(!set.allows(Permission::ServicesDelete, Target::Project(p)));
    }

    #[test]
    fn environment_scope_does_not_reach_siblings_or_the_project() {
        let (p, e, sibling) = ids();
        let set = GrantSet::new(vec![Grant {
            permission: Permission::ServicesRead,
            scope: Scope::Environment {
                project_id: p,
                environment_id: e,
            },
        }]);
        assert!(set.allows(
            Permission::ServicesRead,
            Target::Environment {
                project: p,
                environment: e
            }
        ));
        assert!(!set.allows(
            Permission::ServicesRead,
            Target::Environment {
                project: p,
                environment: sibling
            }
        ));
        assert!(!set.allows(Permission::ServicesRead, Target::Project(p)));
        assert!(set.allows_within(Permission::ServicesRead, p));
        assert!(!set.allows_within(Permission::ServicesRead, sibling));
    }

    #[test]
    fn global_only_permissions_need_global_grants() {
        let (p, _, _) = ids();
        let set = GrantSet::new(vec![Grant {
            permission: Permission::SystemAdmin,
            scope: Scope::Project { project_id: p },
        }]);
        assert!(!set.allows(Permission::SystemAdmin, Target::Global));
        assert!(!set.allows(Permission::SystemAdmin, Target::Project(p)));
        assert!(!set.allows_within(Permission::SystemAdmin, p));
    }

    #[test]
    fn api_keys_never_exceed_their_owner() {
        let (p, e, _) = ids();
        let target = Target::Environment {
            project: p,
            environment: e,
        };
        let owner = GrantSet::new(vec![Grant {
            permission: Permission::ServicesRead,
            scope: Scope::Global,
        }]);
        // The key asks for more than its owner holds.
        let key = GrantSet::new(vec![
            Grant {
                permission: Permission::ServicesRead,
                scope: Scope::Project { project_id: p },
            },
            Grant {
                permission: Permission::ServicesDeploy,
                scope: Scope::Global,
            },
        ]);
        let authority = Authority {
            user: owner,
            key: Some(key),
        };
        assert!(authority.allows(Permission::ServicesRead, target));
        assert!(!authority.allows(Permission::ServicesDeploy, target));
        // The owner reads globally, the key only inside `p`.
        assert!(!authority.allows(Permission::ServicesRead, Target::Project(Uuid::new_v4())));

        // A superuser's key is still limited to the key's grants.
        let authority = Authority {
            user: GrantSet::superuser(),
            key: Some(GrantSet::new(vec![Grant {
                permission: Permission::ServicesDeploy,
                scope: Scope::Project { project_id: p },
            }])),
        };
        assert!(authority.allows(Permission::ServicesDeploy, target));
        assert!(!authority.allows(Permission::SystemAdmin, Target::Global));
        assert!(!authority.allows(Permission::ServicesDelete, target));
    }

    #[test]
    fn key_grants_are_validated() {
        let (p, _, _) = ids();
        assert!(validate_key_grants(&[]).is_err());
        assert!(validate_key_grants(&[Grant {
            permission: Permission::AccessManage,
            scope: Scope::Global,
        }])
        .is_err());
        assert!(validate_key_grants(&[Grant {
            permission: Permission::ServersManage,
            scope: Scope::Project { project_id: p },
        }])
        .is_err());
        assert!(validate_key_grants(&[Grant {
            permission: Permission::ServicesDeploy,
            scope: Scope::Project { project_id: p },
        }])
        .is_ok());
    }

    #[test]
    fn builtin_roles_have_valid_names_and_scopable_permissions() {
        for role in BUILTIN_ROLES {
            assert!(is_valid_role_name(role.name), "{}", role.name);
            if !["admin", "reseller-staff", "billing-viewer"].contains(&role.name) {
                assert!(role.permissions.iter().all(|p| p.is_scopable()));
            }
        }
        assert!(!is_valid_role_name("Admin"));
        assert!(!is_valid_role_name("-x"));
        assert!(!is_valid_role_name("a"));
    }

    #[test]
    fn tenant_confinement_drops_everything_outside_the_tenant() {
        let (mine, other, environment) = ids();
        let grant = |permission, scope| Grant { permission, scope };
        let confined = confine_to_tenant(
            vec![
                grant(Permission::ServicesRead, Scope::Global),
                grant(Permission::ServersRead, Scope::Global),
                grant(Permission::ServersManage, Scope::Global),
                grant(Permission::AccessManage, Scope::Global),
                grant(Permission::SystemAdmin, Scope::Global),
                grant(Permission::PoolsManage, Scope::Global),
                grant(Permission::CustomersManage, Scope::Global),
                grant(
                    Permission::ServicesDeploy,
                    Scope::Project { project_id: other },
                ),
                grant(
                    Permission::VariablesRead,
                    Scope::Environment {
                        project_id: other,
                        environment_id: environment,
                    },
                ),
                grant(
                    Permission::ServicesDeploy,
                    Scope::Project { project_id: mine },
                ),
            ],
            &[mine],
        );
        let set = GrantSet::new(confined);
        assert!(set.allows(Permission::ServicesRead, Target::Project(mine)));
        assert!(set.allows(Permission::ServicesDeploy, Target::Project(mine)));
        assert!(set.allows(Permission::CustomersManage, Target::Global));
        // Nothing reaches the other tenant's project, by any route. (The
        // tenant-safe global permissions are only ever checked globally.)
        for permission in Permission::ALL.into_iter().filter(|p| !p.is_tenant_safe()) {
            assert!(
                !set.allows(permission, Target::Project(other)),
                "{permission}"
            );
            assert!(!set.allows_within(permission, other), "{permission}");
            assert!(
                !set.allows(
                    permission,
                    Target::Environment {
                        project: other,
                        environment
                    }
                ),
                "{permission}"
            );
        }
        // No global reach over scopable permissions, servers, roles or settings.
        for permission in [
            Permission::ServicesRead,
            Permission::ServersRead,
            Permission::ServersManage,
            Permission::AccessManage,
            Permission::SystemAdmin,
            Permission::PoolsManage,
        ] {
            assert!(!set.allows(permission, Target::Global), "{permission}");
        }
        // A tenant without projects gets nothing from a global grant.
        assert!(
            confine_to_tenant(vec![grant(Permission::ServicesRead, Scope::Global)], &[]).is_empty()
        );
    }

    #[test]
    fn a_project_owner_holds_what_project_admin_holds() {
        let role = BUILTIN_ROLES
            .iter()
            .find(|role| role.name == "project-admin")
            .unwrap();
        let sorted = |permissions: &[Permission]| {
            let mut sorted = permissions.to_vec();
            sorted.sort();
            sorted
        };
        assert_eq!(sorted(PROJECT_OWNER_PERMISSIONS), sorted(role.permissions));
    }

    #[test]
    fn implicit_account_permissions_stay_inside_the_tenant() {
        for permission in RESELLER_PERMISSIONS.iter().chain(CUSTOMER_PERMISSIONS) {
            assert!(permission.is_tenant_safe(), "{permission}");
            assert!(!permission.is_scopable(), "{permission}");
        }
        for permission in PROJECT_OWNER_PERMISSIONS
            .iter()
            .chain(RESELLER_PROJECT_PERMISSIONS)
        {
            assert!(permission.is_scopable(), "{permission}");
        }
        // A reseller never reads a customer's variables or opens a shell.
        assert!(!RESELLER_PROJECT_PERMISSIONS.contains(&Permission::VariablesRead));
        assert!(!RESELLER_PROJECT_PERMISSIONS.contains(&Permission::ServicesTerminal));
    }

    #[test]
    fn scope_json_is_tagged() {
        let p = Uuid::nil();
        let json = serde_json::to_value(Scope::Project { project_id: p }).unwrap();
        assert_eq!(json["kind"], "project");
        let grant: Grant = serde_json::from_value(serde_json::json!({
            "permission": "services:deploy",
            "scope": { "kind": "global" }
        }))
        .unwrap();
        assert_eq!(grant.permission, Permission::ServicesDeploy);
        assert!(serde_json::from_value::<Grant>(serde_json::json!({
            "permission": "services:everything",
            "scope": { "kind": "global" }
        }))
        .is_err());
    }
}
