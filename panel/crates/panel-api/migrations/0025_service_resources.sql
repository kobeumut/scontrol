-- Vertical scaling of services (Jelastic `SetCloudletsCount`, GENE-266).
--
-- A service may carry panel-set memory and CPU limits, applied to every
-- container through the generated Compose override on its next deployment
-- (the same mechanism as preview limits). Memory is a whole number of
-- 128 MiB resource units (`panel_core::resources::RESOURCE_UNIT_MB`); both
-- columns are set together or not at all.
ALTER TABLE compose_projects
    ADD COLUMN memory_mb INTEGER CHECK (memory_mb BETWEEN 128 AND 65536 AND memory_mb % 128 = 0),
    ADD COLUMN cpu_millis INTEGER CHECK (cpu_millis BETWEEN 100 AND 64000),
    ADD CONSTRAINT compose_projects_resources_together
        CHECK ((memory_mb IS NULL) = (cpu_millis IS NULL));

-- Environment start/stop/restart and clone are audited per environment;
-- nothing else changes in the schema for them.
