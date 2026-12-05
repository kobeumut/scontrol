//! Vertical scaling of a service (Jelastic `SetCloudletsCount`).
//!
//! A service's memory is chosen in whole resource units of
//! [`RESOURCE_UNIT_MB`] (128 MiB), the same unit the reseller and pricing
//! model counts in. The limits travel to the agent as
//! [`ResourceLimits`] and are applied to **every container** of the service
//! through the generated Compose override (memory with no swap, and CPU),
//! like preview limits; a service with two containers and a 512 MiB limit
//! may use 512 MiB in each. Unlike previews, no PID cap is set.

use crate::previews::ResourceLimits;

/// Size of one resource unit in MiB. The only place this number lives.
pub const RESOURCE_UNIT_MB: u32 = 128;
/// Largest memory limit a service may ask for (512 units, 64 GiB).
pub const MAX_SERVICE_MEMORY_MB: u32 = 65_536;

/// Checks limits a user asks for: memory a whole number of units within
/// 1..=512 units, CPU within the override's range. Messages are safe to
/// show.
pub fn validate_service_resources(limits: &ResourceLimits) -> Result<(), String> {
    if limits.memory_mb == 0
        || !limits.memory_mb.is_multiple_of(RESOURCE_UNIT_MB)
        || limits.memory_mb > MAX_SERVICE_MEMORY_MB
    {
        return Err(format!(
            "memory must be a multiple of {RESOURCE_UNIT_MB} MiB, at most {MAX_SERVICE_MEMORY_MB} MiB"
        ));
    }
    limits.validate()
}

/// Resource units a memory limit takes, rounded up (a 64 MiB preview
/// still takes one unit).
pub fn memory_units(memory_mb: u32) -> u32 {
    memory_mb.div_ceil(RESOURCE_UNIT_MB)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn limits(memory_mb: u32, cpu_millis: u32) -> ResourceLimits {
        ResourceLimits {
            memory_mb,
            cpu_millis,
        }
    }

    #[test]
    fn memory_is_chosen_in_whole_units() {
        for mb in [128, 256, 384, 1024, MAX_SERVICE_MEMORY_MB] {
            validate_service_resources(&limits(mb, 500)).unwrap();
        }
        for mb in [0, 64, 100, 129, 200, MAX_SERVICE_MEMORY_MB + 128] {
            assert!(
                validate_service_resources(&limits(mb, 500)).is_err(),
                "{mb}"
            );
        }
    }

    #[test]
    fn cpu_range_is_the_override_range() {
        validate_service_resources(&limits(128, 100)).unwrap();
        validate_service_resources(&limits(128, 64_000)).unwrap();
        assert!(validate_service_resources(&limits(128, 99)).is_err());
        assert!(validate_service_resources(&limits(128, 64_001)).is_err());
    }

    #[test]
    fn units_round_up() {
        assert_eq!(memory_units(128), 1);
        assert_eq!(memory_units(384), 3);
        assert_eq!(memory_units(64), 1);
        assert_eq!(memory_units(0), 0);
    }
}
