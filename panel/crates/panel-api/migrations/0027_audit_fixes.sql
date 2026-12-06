-- Audit fixes of the reseller model (GENE-271).
--
-- 1. `compose_projects.owner_user_id` is the account that pays for the
--    service: the owner of its project. The create paths wrote whoever made
--    the request (an admin or helper acting in a customer's project), so
--    deleting that helper tore the customer's services down and the helper
--    looked like it held services. Existing rows are corrected and a trigger
--    keeps the column equal to the project's owner from now on.
-- 2. `track_service_allocation` closes the open reservation and takes its
--    pool from the row it closed, instead of scanning the service's history
--    (which only had a partial index for open rows).
-- 3. `enforce_service_allocation` treats a CPU increase as growth, so it is
--    judged against the server's CPU capacity like a memory increase.

UPDATE compose_projects c
SET owner_user_id = p.owner_user_id
FROM environments e
JOIN projects p ON p.id = e.project_id
WHERE e.id = c.environment_id AND c.owner_user_id <> p.owner_user_id;

CREATE FUNCTION sync_compose_project_owner() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE
    v_owner UUID;
BEGIN
    SELECT p.owner_user_id INTO v_owner
    FROM environments e JOIN projects p ON p.id = e.project_id
    WHERE e.id = NEW.environment_id;
    IF v_owner IS NOT NULL THEN
        NEW.owner_user_id := v_owner;
    END IF;
    RETURN NEW;
END $$;

-- The allocation rules read the owner through the project, so their order
-- relative to this trigger does not matter.
CREATE TRIGGER trg_sync_compose_project_owner
    BEFORE INSERT OR UPDATE OF environment_id, owner_user_id ON compose_projects
    FOR EACH ROW EXECUTE FUNCTION sync_compose_project_owner();

CREATE OR REPLACE FUNCTION track_service_allocation() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE
    v_now TIMESTAMPTZ := clock_timestamp();
    v_owner UUID;
    v_pool UUID;
    v_closed_pool UUID;
BEGIN
    IF TG_OP = 'UPDATE'
        AND NEW.memory_mb IS NOT DISTINCT FROM OLD.memory_mb
        AND NEW.server_id = OLD.server_id
        AND NEW.environment_id = OLD.environment_id THEN
        RETURN NULL;
    END IF;
    IF TG_OP <> 'INSERT' THEN
        -- At most one open row per service (`uq_service_allocations_open`),
        -- so the pool it was made in comes back with the close.
        UPDATE service_allocations SET ended_at = GREATEST(v_now, started_at)
        WHERE service_id = OLD.id AND ended_at IS NULL
        RETURNING pool_id INTO v_closed_pool;
    END IF;
    IF TG_OP <> 'DELETE' AND NEW.memory_mb IS NOT NULL THEN
        SELECT p.owner_user_id INTO v_owner
        FROM environments e JOIN projects p ON p.id = e.project_id
        WHERE e.id = NEW.environment_id;
        IF v_owner IS NOT NULL THEN
            -- A change of size keeps the pool the reservation was made in;
            -- only a new server (never done to a live service) reads it anew.
            IF TG_OP = 'UPDATE' AND NEW.server_id = OLD.server_id THEN
                v_pool := v_closed_pool;
            END IF;
            IF v_pool IS NULL THEN
                SELECT pool_id INTO v_pool FROM servers WHERE id = NEW.server_id;
            END IF;
            INSERT INTO service_allocations
                (service_id, service_slug, owner_user_id, server_id, pool_id, units, started_at)
            VALUES (NEW.id, NEW.slug, v_owner, NEW.server_id, v_pool, NEW.memory_mb / 128, v_now);
        END IF;
    END IF;
    RETURN NULL;
END $$;

CREATE OR REPLACE FUNCTION enforce_service_allocation() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE
    v_owner UUID;
    v_kind TEXT;
    v_plan UUID;
    v_suspended BOOLEAN;
    v_blocked BOOLEAN;
    v_parent UUID;
    v_parent_kind TEXT;
    v_parent_suspended BOOLEAN;
    v_managed BOOLEAN;
    v_static BOOLEAN;
    v_new_server BOOLEAN;
    v_grows BOOLEAN;
    v_old_mb INTEGER := 0;
    v_old_cpu INTEGER := 0;
    v_pool UUID;
    v_cap_mb INTEGER;
    v_cap_cpu INTEGER;
    v_overcommit INTEGER;
    v_max_units INTEGER;
    v_max_services INTEGER;
    v_used BIGINT;
    v_count BIGINT;
    v_cpu_per_unit INTEGER;
    v_default_units INTEGER;
BEGIN
    IF TG_OP = 'UPDATE' THEN
        IF NEW.memory_mb IS NOT DISTINCT FROM OLD.memory_mb
            AND NEW.cpu_millis IS NOT DISTINCT FROM OLD.cpu_millis
            AND NEW.server_id = OLD.server_id
            AND NEW.environment_id = OLD.environment_id THEN
            RETURN NEW;
        END IF;
        IF NEW.server_id = OLD.server_id AND NEW.environment_id = OLD.environment_id THEN
            v_old_mb := COALESCE(OLD.memory_mb, 0);
            v_old_cpu := COALESCE(OLD.cpu_millis, 0);
        END IF;
    END IF;
    v_new_server := TG_OP = 'INSERT' OR NEW.server_id <> OLD.server_id
        OR NEW.environment_id <> OLD.environment_id;

    SELECT p.owner_user_id INTO v_owner
    FROM environments e JOIN projects p ON p.id = e.project_id
    WHERE e.id = NEW.environment_id;
    IF v_owner IS NULL THEN
        RETURN NEW;
    END IF;
    PERFORM lock_allocation('account', v_owner);

    SELECT u.account_kind, u.plan_id, u.suspended_at IS NOT NULL, u.allocation_blocked,
           pu.id, pu.account_kind, pu.suspended_at IS NOT NULL
    INTO v_kind, v_plan, v_suspended, v_blocked, v_parent, v_parent_kind, v_parent_suspended
    FROM users u LEFT JOIN users pu ON pu.id = u.parent_user_id
    WHERE u.id = v_owner;

    v_managed := v_kind = 'reseller' OR v_parent_kind IS NOT DISTINCT FROM 'reseller'
        OR v_plan IS NOT NULL;
    v_static := NEW.source ->> 'kind' = 'static';

    IF v_managed THEN
        SELECT cpu_millis_per_unit, default_units INTO v_cpu_per_unit, v_default_units
        FROM billing_settings;
        -- A static site runs no container and reserves nothing.
        IF v_static THEN
            NEW.memory_mb := NULL;
            NEW.cpu_millis := NULL;
        ELSE
            IF NEW.memory_mb IS NULL THEN
                NEW.memory_mb := v_default_units * 128;
            END IF;
            NEW.cpu_millis := LEAST(64000, GREATEST(100, (NEW.memory_mb / 128) * v_cpu_per_unit));
        END IF;
    END IF;

    -- More memory, or more CPU: after `cpu_millis_per_unit` was raised, a
    -- service that shrinks its memory can still ask the server for more CPU
    -- than it held, and that has to pass the server's CPU capacity too.
    v_grows := v_new_server OR COALESCE(NEW.memory_mb, 0) > v_old_mb
        OR COALESCE(NEW.cpu_millis, 0) > v_old_cpu;
    IF NOT v_grows THEN
        RETURN NEW;
    END IF;

    IF v_managed THEN
        IF v_suspended OR (v_parent_kind IS NOT DISTINCT FROM 'reseller' AND v_parent_suspended) THEN
            RAISE EXCEPTION 'this account is suspended' USING ERRCODE = 'SC403';
        END IF;
        IF v_blocked THEN
            RAISE EXCEPTION 'the credit limit of this account is reached; no new resources can be reserved'
                USING ERRCODE = 'SC402';
        END IF;
        IF v_kind = 'customer' AND v_parent_kind IS NOT DISTINCT FROM 'reseller' AND v_plan IS NULL THEN
            RAISE EXCEPTION 'this account has no plan yet' USING ERRCODE = 'SC404';
        END IF;

        IF v_new_server THEN
            SELECT pool_id INTO v_pool FROM servers WHERE id = NEW.server_id;
            IF v_pool IS NULL
                OR (v_plan IS NOT NULL AND NOT EXISTS (
                        SELECT 1 FROM plan_pools WHERE plan_id = v_plan AND pool_id = v_pool))
                OR (v_kind = 'reseller' AND NOT EXISTS (
                        SELECT 1 FROM pool_resellers
                        WHERE pool_id = v_pool AND reseller_id = v_owner AND closed_at IS NULL))
                OR (v_kind <> 'reseller' AND v_parent_kind IS NOT DISTINCT FROM 'reseller' AND NOT EXISTS (
                        SELECT 1 FROM pool_resellers
                        WHERE pool_id = v_pool AND reseller_id = v_parent AND closed_at IS NULL))
            THEN
                RAISE EXCEPTION 'this account cannot use that server' USING ERRCODE = 'SC405';
            END IF;
        END IF;

        IF v_plan IS NOT NULL THEN
            SELECT max_units, max_services INTO v_max_units, v_max_services
            FROM plans WHERE id = v_plan;
            SELECT COUNT(*), COALESCE(SUM(c.memory_mb), 0) / 128 INTO v_count, v_used
            FROM compose_projects c
            JOIN environments e ON e.id = c.environment_id
            JOIN projects p ON p.id = e.project_id
            WHERE p.owner_user_id = v_owner AND c.id <> NEW.id;
            IF TG_OP = 'INSERT' AND v_count >= v_max_services THEN
                RAISE EXCEPTION 'the plan allows % services and all are in use', v_max_services
                    USING ERRCODE = 'SC406';
            END IF;
            IF v_used + COALESCE(NEW.memory_mb, 0) / 128 > v_max_units THEN
                RAISE EXCEPTION 'the plan allows % units (128 MiB each); % are in use and % more were asked for',
                    v_max_units, v_used, COALESCE(NEW.memory_mb, 0) / 128
                    USING ERRCODE = 'SC407';
            END IF;
        END IF;
    END IF;

    IF NEW.memory_mb IS NOT NULL THEN
        PERFORM lock_allocation('server', NEW.server_id);
        SELECT capacity_memory_mb, capacity_cpu_millis, overcommit_percent
        INTO v_cap_mb, v_cap_cpu, v_overcommit
        FROM servers WHERE id = NEW.server_id;
        IF v_cap_mb IS NOT NULL THEN
            SELECT COALESCE(SUM(memory_mb), 0) INTO v_used
            FROM compose_projects WHERE server_id = NEW.server_id AND id <> NEW.id;
            IF v_used + NEW.memory_mb > v_cap_mb::BIGINT * v_overcommit / 100 THEN
                RAISE EXCEPTION 'the server has not enough free memory for % MiB', NEW.memory_mb
                    USING ERRCODE = 'SC408';
            END IF;
        END IF;
        IF v_cap_cpu IS NOT NULL THEN
            SELECT COALESCE(SUM(cpu_millis), 0) INTO v_used
            FROM compose_projects WHERE server_id = NEW.server_id AND id <> NEW.id;
            IF v_used + COALESCE(NEW.cpu_millis, 0) > v_cap_cpu::BIGINT * v_overcommit / 100 THEN
                RAISE EXCEPTION 'the server has not enough free CPU' USING ERRCODE = 'SC408';
            END IF;
        END IF;
    END IF;
    RETURN NEW;
END $$;
