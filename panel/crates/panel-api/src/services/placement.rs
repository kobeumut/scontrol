//! Placing a new service on a server: scontrol's own placement instead of a
//! Swarm scheduler. A service stays on its server for its whole life; the
//! agent there owns its files, containers, and Nginx vhost.
//!
//! Servers are compared by reserved capacity: the memory (in 128 MiB
//! resource units) and CPU their services' limits add up to, against what
//! the server offers with its overcommit ratio. A server without a set
//! capacity is not bounded and is compared by its number of services, as
//! before capacities existed.

use crate::db::servers::Server;

/// What a new service needs from its server.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Demand {
    /// False for a static site: files and a host Nginx vhost only.
    pub needs_docker: bool,
    /// Memory to reserve in MiB; `None` reserves nothing.
    pub memory_mb: Option<u32>,
    pub cpu_millis: Option<u32>,
}

impl Demand {
    pub fn docker(needs_docker: bool) -> Self {
        Self {
            needs_docker,
            ..Self::default()
        }
    }
}

/// Why a server cannot take a service, or `None` when it can.
pub fn ineligible_reason(server: &Server, demand: &Demand) -> Option<String> {
    if server.status != "online" {
        return Some(format!("server {} is {}", server.name, server.status));
    }
    if server.draining {
        return Some(format!("server {} is draining", server.name));
    }
    if demand.needs_docker && !server.docker {
        return Some(format!("server {} has no Docker", server.name));
    }
    if let Some(max) = server.max_services {
        if server.service_count >= i64::from(max) {
            return Some(format!("server {} is full ({max} services)", server.name));
        }
    }
    if let (Some(memory), Some(total)) = (demand.memory_mb, server.reservable_memory_mb()) {
        if server.reserved_memory_mb + i64::from(memory) > total {
            return Some(format!(
                "server {} has not enough free memory ({} of {} MiB reserved, {memory} MiB asked for)",
                server.name, server.reserved_memory_mb, total
            ));
        }
    }
    if let (Some(cpu), Some(total)) = (demand.cpu_millis, server.reservable_cpu_millis()) {
        if server.reserved_cpu_millis + i64::from(cpu) > total {
            return Some(format!("server {} has not enough free CPU", server.name));
        }
    }
    None
}

/// Picks the eligible server with the most free capacity: the lowest share
/// of its reservable memory in use, or for a server without a capacity the
/// lowest share of `max_services` (an unbounded server counts by service
/// count against a nominal 100). Ties go to more free units, then fewer
/// services, then the name, so placement is deterministic.
pub fn choose<'a>(servers: &'a [Server], demand: &Demand) -> Option<&'a Server> {
    servers
        .iter()
        .filter(|s| ineligible_reason(s, demand).is_none())
        .min_by(|a, b| {
            load(a)
                .total_cmp(&load(b))
                .then(b.free_units().cmp(&a.free_units()))
                .then(a.service_count.cmp(&b.service_count))
                .then(a.name.cmp(&b.name))
        })
}

fn load(server: &Server) -> f64 {
    match server.reservable_memory_mb() {
        Some(total) => server.reserved_memory_mb as f64 / total.max(1) as f64,
        None => {
            let capacity = server.max_services.map_or(100.0, |m| f64::from(m.max(1)));
            server.service_count as f64 / capacity
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::db::servers::Transport;
    use uuid::Uuid;

    pub(crate) fn server(name: &str, services: i64, max: Option<i32>) -> Server {
        Server {
            id: Uuid::new_v4(),
            name: name.into(),
            transport: Transport::Mtls,
            address: format!("{name}:7843"),
            cert_fingerprint: None,
            cert_serial: None,
            cert_expires_at: None,
            previous_fingerprint: None,
            previous_valid_until: None,
            rotation_pending: false,
            draining: false,
            max_services: max,
            status: "online".into(),
            docker: true,
            agent_version: None,
            last_seen_at: None,
            last_error: None,
            service_count: services,
            pool_id: None,
            capacity_memory_mb: None,
            capacity_cpu_millis: None,
            overcommit_percent: 100,
            reserved_memory_mb: 0,
            reserved_cpu_millis: 0,
            created_at: chrono::Utc::now(),
        }
    }

    /// A server offering `capacity_mb` with `reserved_mb` of it taken.
    fn sized(name: &str, capacity_mb: i32, reserved_mb: i64) -> Server {
        Server {
            capacity_memory_mb: Some(capacity_mb),
            reserved_memory_mb: reserved_mb,
            ..server(name, 1, None)
        }
    }

    const DOCKER: Demand = Demand {
        needs_docker: true,
        memory_mb: None,
        cpu_millis: None,
    };

    fn memory(mb: u32) -> Demand {
        Demand {
            needs_docker: true,
            memory_mb: Some(mb),
            cpu_millis: None,
        }
    }

    #[test]
    fn least_loaded_eligible_server_wins() {
        let servers = vec![
            server("a", 8, Some(10)),
            server("b", 3, Some(10)),
            server("c", 1, Some(2)),
        ];
        assert_eq!(choose(&servers, &DOCKER).unwrap().name, "b");
    }

    #[test]
    fn offline_draining_full_and_dockerless_servers_are_skipped() {
        let mut offline = server("offline", 0, None);
        offline.status = "offline".into();
        let mut draining = server("draining", 0, None);
        draining.draining = true;
        let full = server("full", 4, Some(4));
        let mut no_docker = server("no-docker", 0, None);
        no_docker.docker = false;
        let servers = vec![offline, draining, full, no_docker.clone()];
        assert!(choose(&servers, &DOCKER).is_none());
        assert_eq!(
            choose(&servers, &Demand::docker(false)).unwrap().name,
            "no-docker"
        );
        assert!(ineligible_reason(&servers[2], &DOCKER)
            .unwrap()
            .contains("full"));
    }

    #[test]
    fn ties_are_deterministic() {
        let servers = vec![server("b", 0, None), server("a", 0, None)];
        assert_eq!(choose(&servers, &DOCKER).unwrap().name, "a");
    }

    #[test]
    fn capacity_not_service_count_decides() {
        // `busy` has one big service, `many` has ten small ones: by
        // reserved share `many` is the emptier server.
        let mut busy = sized("busy", 8192, 6144);
        busy.service_count = 1;
        let mut many = sized("many", 8192, 1280);
        many.service_count = 10;
        let servers = vec![busy, many];
        assert_eq!(choose(&servers, &memory(256)).unwrap().name, "many");
    }

    #[test]
    fn a_server_without_room_for_the_units_is_skipped() {
        let servers = vec![sized("small", 1024, 896), sized("big", 4096, 3072)];
        // 128 MiB fits on both; `big` is less loaded.
        assert_eq!(choose(&servers, &memory(128)).unwrap().name, "big");
        // 256 MiB no longer fits on `small` (896 + 256 > 1024).
        let reason = ineligible_reason(&servers[0], &memory(256)).unwrap();
        assert!(reason.contains("not enough free memory"), "{reason}");
        // 2048 MiB fits nowhere.
        assert!(choose(&servers, &memory(2048)).is_none());
        // Exactly the remaining room is accepted.
        assert!(ineligible_reason(&servers[1], &memory(1024)).is_none());
    }

    #[test]
    fn overcommit_extends_what_can_be_reserved() {
        let mut server = sized("oc", 1024, 1024);
        assert!(ineligible_reason(&server, &memory(128)).is_some());
        server.overcommit_percent = 150;
        assert_eq!(server.reservable_memory_mb(), Some(1536));
        assert_eq!(server.free_units(), Some(4));
        assert!(ineligible_reason(&server, &memory(512)).is_none());
        assert!(ineligible_reason(&server, &memory(640)).is_some());
    }

    #[test]
    fn cpu_capacity_is_checked_too() {
        let mut server = sized("cpu", 8192, 0);
        server.capacity_cpu_millis = Some(2000);
        server.reserved_cpu_millis = 1800;
        let demand = Demand {
            needs_docker: true,
            memory_mb: Some(128),
            cpu_millis: Some(300),
        };
        assert!(ineligible_reason(&server, &demand).unwrap().contains("CPU"));
        let demand = Demand {
            cpu_millis: Some(200),
            ..demand
        };
        assert!(ineligible_reason(&server, &demand).is_none());
    }

    #[test]
    fn an_unbounded_server_takes_any_reservation() {
        let unbounded = server("legacy", 3, None);
        assert_eq!(unbounded.free_units(), None);
        assert!(ineligible_reason(&unbounded, &memory(65_536)).is_none());
    }
}
