-- Reseller accounts, sub-users, server pools, unit quotas, pricing and
-- metering (Jelastic cloudlets / billing / reseller model, GENE-267).
--
-- Rules that must hold on every path that reserves resources (create,
-- scale, clone, template install, preview, database service) live in the
-- triggers at the end of this file, so no code path can skip them. They
-- raise SQLSTATE `SC4xx`, which panel-api answers as `409` with the message.

-- ---------------------------------------------------------------------
-- Account hierarchy: admin (platform owner) -> reseller -> customer.
-- ---------------------------------------------------------------------
ALTER TABLE users
    ADD COLUMN account_kind TEXT NOT NULL DEFAULT 'customer'
        CHECK (account_kind IN ('admin', 'reseller', 'customer')),
    -- A customer's reseller (or an admin, for the platform's own customers);
    -- a reseller's admin. A deleted admin leaves its accounts with the
    -- platform (NULL); a reseller with customers cannot be deleted (below).
    ADD COLUMN parent_user_id UUID REFERENCES users(id) ON DELETE SET NULL,
    ADD COLUMN suspended_at TIMESTAMPTZ,
    ADD COLUMN plan_id UUID,
    -- Optional credit limit in minor currency units. When what the account
    -- owes exceeds it, `allocation_blocked` is set and new resources are
    -- refused.
    ADD COLUMN credit_limit_minor BIGINT
        CHECK (credit_limit_minor IS NULL OR credit_limit_minor >= 0),
    ADD COLUMN allocation_blocked BOOLEAN NOT NULL DEFAULT FALSE;

-- Existing users: installation admins are `admin`; everyone else becomes a
-- customer of the platform (parent = the oldest admin). They keep no plan,
-- so nothing they can do today is limited or billed.
UPDATE users SET account_kind = 'admin' WHERE is_admin;
UPDATE users SET parent_user_id =
    (SELECT id FROM users WHERE is_admin ORDER BY created_at, id LIMIT 1)
WHERE NOT is_admin;

CREATE INDEX idx_users_parent_user_id ON users(parent_user_id);

-- `is_admin` and `account_kind` always agree, and the hierarchy has exactly
-- the allowed shapes.
CREATE FUNCTION users_account_rules() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE
    parent_kind TEXT;
BEGIN
    IF NEW.is_admin THEN
        NEW.account_kind := 'admin';
        NEW.parent_user_id := NULL;
        NEW.plan_id := NULL;
    ELSIF NEW.account_kind = 'admin' THEN
        NEW.account_kind := 'customer';
    END IF;
    IF NEW.parent_user_id IS NOT NULL THEN
        IF NEW.parent_user_id = NEW.id THEN
            RAISE EXCEPTION 'an account cannot be its own parent' USING ERRCODE = 'SC400';
        END IF;
        SELECT account_kind INTO parent_kind FROM users WHERE id = NEW.parent_user_id;
        IF NEW.account_kind = 'reseller' AND parent_kind IS DISTINCT FROM 'admin' THEN
            RAISE EXCEPTION 'a reseller belongs to the platform' USING ERRCODE = 'SC400';
        END IF;
        IF NEW.account_kind = 'customer' AND parent_kind NOT IN ('admin', 'reseller') THEN
            RAISE EXCEPTION 'a customer belongs to a reseller or the platform' USING ERRCODE = 'SC400';
        END IF;
    END IF;
    IF TG_OP = 'UPDATE' AND OLD.account_kind = 'reseller' AND NEW.account_kind <> 'reseller'
        AND EXISTS (SELECT 1 FROM users WHERE parent_user_id = NEW.id) THEN
        RAISE EXCEPTION 'a reseller with customers cannot change kind' USING ERRCODE = 'SC400';
    END IF;
    RETURN NEW;
END $$;

CREATE TRIGGER trg_users_account_rules
    BEFORE INSERT OR UPDATE OF is_admin, account_kind, parent_user_id ON users
    FOR EACH ROW EXECUTE FUNCTION users_account_rules();

-- Deleting a reseller must never turn its customers into unlimited
-- platform accounts.
CREATE FUNCTION users_reseller_delete_guard() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF OLD.account_kind = 'reseller'
        AND EXISTS (SELECT 1 FROM users WHERE parent_user_id = OLD.id) THEN
        RAISE EXCEPTION 'this reseller still has customers' USING ERRCODE = 'SC400';
    END IF;
    RETURN OLD;
END $$;

CREATE TRIGGER trg_users_reseller_delete_guard
    BEFORE DELETE ON users
    FOR EACH ROW EXECUTE FUNCTION users_reseller_delete_guard();

-- The reseller an account belongs to: itself for a reseller, its parent for
-- a reseller's customer, NULL for the platform (admins and their customers).
CREATE FUNCTION user_tenant(account UUID) RETURNS UUID LANGUAGE sql STABLE AS $$
    SELECT CASE WHEN c.account_kind = 'reseller' THEN c.id
                WHEN p.account_kind = 'reseller' THEN p.id END
    FROM users c LEFT JOIN users p ON p.id = c.parent_user_id
    WHERE c.id = account
$$;

-- ---------------------------------------------------------------------
-- Server pools (Jelastic regions / hardware node groups) and capacity.
-- ---------------------------------------------------------------------
CREATE TABLE server_pools (
    id UUID PRIMARY KEY,
    name TEXT NOT NULL UNIQUE,
    description TEXT NOT NULL DEFAULT '',
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now()
);

ALTER TABLE servers
    -- A server is in at most one pool.
    ADD COLUMN pool_id UUID REFERENCES server_pools(id) ON DELETE SET NULL,
    -- What the server offers; NULL = not bounded (as before this migration).
    ADD COLUMN capacity_memory_mb INTEGER CHECK (capacity_memory_mb >= 128),
    ADD COLUMN capacity_cpu_millis INTEGER CHECK (capacity_cpu_millis >= 100),
    -- Reservations may add up to this share of the capacity (100 = none
    -- beyond it).
    ADD COLUMN overcommit_percent INTEGER NOT NULL DEFAULT 100
        CHECK (overcommit_percent BETWEEN 100 AND 1000);

CREATE INDEX idx_servers_pool_id ON servers(pool_id);

-- Pools an admin opened to a reseller, with the wholesale price the
-- reseller pays: millionths of one currency unit per resource unit per hour.
CREATE TABLE pool_resellers (
    pool_id UUID NOT NULL REFERENCES server_pools(id) ON DELETE CASCADE,
    reseller_id UUID NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    unit_price_micros BIGINT NOT NULL DEFAULT 0 CHECK (unit_price_micros >= 0),
    -- Closing a pool to a reseller keeps the row: nothing new is placed
    -- through it, but what already runs there is still billed at this price.
    closed_at TIMESTAMPTZ,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (pool_id, reseller_id)
);

-- ---------------------------------------------------------------------
-- Plans: what a reseller (tenant_id) or the platform (NULL) sells.
-- ---------------------------------------------------------------------
CREATE TABLE plans (
    id UUID PRIMARY KEY,
    tenant_id UUID REFERENCES users(id) ON DELETE CASCADE,
    name TEXT NOT NULL,
    max_units INTEGER NOT NULL CHECK (max_units BETWEEN 1 AND 1000000),
    max_services INTEGER NOT NULL CHECK (max_services BETWEEN 1 AND 100000),
    max_projects INTEGER NOT NULL CHECK (max_projects BETWEEN 1 AND 100000),
    -- Retail price: millionths of one currency unit per unit per hour.
    unit_price_micros BIGINT NOT NULL DEFAULT 0 CHECK (unit_price_micros >= 0),
    -- Fixed fee per calendar month (UTC), in minor currency units.
    monthly_fee_minor BIGINT NOT NULL DEFAULT 0 CHECK (monthly_fee_minor >= 0),
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE UNIQUE INDEX uq_plans_tenant_name
    ON plans (COALESCE(tenant_id, '00000000-0000-0000-0000-000000000000'), name);

-- Pools a plan's customers may place services in.
CREATE TABLE plan_pools (
    plan_id UUID NOT NULL REFERENCES plans(id) ON DELETE CASCADE,
    pool_id UUID NOT NULL REFERENCES server_pools(id) ON DELETE CASCADE,
    PRIMARY KEY (plan_id, pool_id)
);

-- A plan that accounts still hold cannot be deleted.
ALTER TABLE users
    ADD CONSTRAINT users_plan_id_fkey FOREIGN KEY (plan_id) REFERENCES plans(id) ON DELETE RESTRICT;
CREATE INDEX idx_users_plan_id ON users(plan_id);

-- ---------------------------------------------------------------------
-- Billing settings (one row), usage and money.
--
-- Money is integers only: prices in micros (1e-6 of a currency unit) per
-- unit-hour, hourly amounts in micros, statement totals and fees in minor
-- units (10^-minor_decimals of a currency unit).
-- ---------------------------------------------------------------------
CREATE TABLE billing_settings (
    id BOOLEAN PRIMARY KEY DEFAULT TRUE CHECK (id),
    currency TEXT NOT NULL DEFAULT 'USD' CHECK (currency ~ '^[A-Z]{3}$'),
    minor_decimals INTEGER NOT NULL DEFAULT 2 CHECK (minor_decimals BETWEEN 0 AND 4),
    -- CPU share that comes with one 128 MiB unit, in thousandths of a CPU.
    cpu_millis_per_unit INTEGER NOT NULL DEFAULT 100 CHECK (cpu_millis_per_unit BETWEEN 10 AND 4000),
    -- Units a managed account's new service gets when it names none.
    default_units INTEGER NOT NULL DEFAULT 2 CHECK (default_units BETWEEN 1 AND 512),
    -- Every hour before this instant has been metered.
    metered_through TIMESTAMPTZ NOT NULL DEFAULT date_trunc('hour', now()),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
INSERT INTO billing_settings (id) VALUES (TRUE);

-- When a service held how many units, maintained by a trigger. Rows are
-- history: they carry no foreign key and outlive the service and its owner.
CREATE TABLE service_allocations (
    id BIGSERIAL PRIMARY KEY,
    service_id UUID NOT NULL,
    service_slug TEXT NOT NULL,
    -- The account that pays: the owner of the service's project.
    owner_user_id UUID NOT NULL,
    server_id UUID NOT NULL,
    -- The pool the server was in when the reservation was made. Wholesale
    -- is billed by this pool for as long as the reservation lasts, even if
    -- the server later leaves the pool or the pool is closed to the reseller.
    pool_id UUID,
    units INTEGER NOT NULL CHECK (units > 0),
    started_at TIMESTAMPTZ NOT NULL,
    ended_at TIMESTAMPTZ,
    CHECK (ended_at IS NULL OR ended_at >= started_at)
);
CREATE UNIQUE INDEX uq_service_allocations_open ON service_allocations(service_id)
    WHERE ended_at IS NULL;
CREATE INDEX idx_service_allocations_span ON service_allocations(started_at, ended_at);

-- One row per service and metered hour (UTC). The primary key makes the
-- collector idempotent.
CREATE TABLE usage_records (
    service_id UUID NOT NULL,
    hour TIMESTAMPTZ NOT NULL,
    service_slug TEXT NOT NULL,
    owner_user_id UUID NOT NULL,
    -- Reseller of the owner when the hour was metered (NULL = platform).
    tenant_id UUID,
    plan_id UUID,
    pool_id UUID,
    server_id UUID NOT NULL,
    unit_seconds BIGINT NOT NULL CHECK (unit_seconds >= 0),
    retail_price_micros BIGINT NOT NULL,
    wholesale_price_micros BIGINT NOT NULL,
    retail_micros BIGINT NOT NULL,
    wholesale_micros BIGINT NOT NULL,
    PRIMARY KEY (service_id, hour)
);
CREATE INDEX idx_usage_records_owner_hour ON usage_records(owner_user_id, hour);
CREATE INDEX idx_usage_records_tenant_hour ON usage_records(tenant_id, hour);

-- A plan's fixed fee, once per account and calendar month.
CREATE TABLE monthly_charges (
    user_id UUID NOT NULL,
    month DATE NOT NULL,
    tenant_id UUID,
    plan_id UUID,
    plan_name TEXT NOT NULL,
    amount_minor BIGINT NOT NULL CHECK (amount_minor >= 0),
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (user_id, month)
);

-- Payments and adjustments recorded by the account's reseller or an admin
-- (there is no payment integration). Positive lowers what the account owes.
CREATE TABLE account_credits (
    id UUID PRIMARY KEY,
    user_id UUID NOT NULL,
    tenant_id UUID,
    amount_minor BIGINT NOT NULL CHECK (amount_minor <> 0),
    note TEXT NOT NULL DEFAULT '',
    created_by UUID,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX idx_account_credits_user_id ON account_credits(user_id);

-- Services that already carry a limit start their history now.
INSERT INTO service_allocations (service_id, service_slug, owner_user_id, server_id, pool_id, units, started_at)
SELECT c.id, c.slug, p.owner_user_id, c.server_id,
       (SELECT s.pool_id FROM servers s WHERE s.id = c.server_id), c.memory_mb / 128, now()
FROM compose_projects c
JOIN environments e ON e.id = c.environment_id
JOIN projects p ON p.id = e.project_id
WHERE c.memory_mb IS NOT NULL;

-- ---------------------------------------------------------------------
-- Enforcement.
-- ---------------------------------------------------------------------

-- Serializes reservations of one account, and of one server, for the rest
-- of the transaction. Advisory locks (not row locks) so they never meet
-- the key-share locks foreign keys take on `users`.
CREATE FUNCTION lock_allocation(scope TEXT, id UUID) RETURNS void LANGUAGE sql AS $$
    SELECT pg_advisory_xact_lock(hashtextextended('scontrol-allocation:' || scope || ':' || id::text, 0))
$$;

-- Quota, pool access and server capacity for a service row. A *managed*
-- account (a reseller, a reseller's customer, or anyone holding a plan)
-- always gets a memory reservation in whole units and the CPU share that
-- goes with it; other accounts behave as before, bounded only by a server's
-- capacity when one is set.
CREATE FUNCTION enforce_service_allocation() RETURNS trigger LANGUAGE plpgsql AS $$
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

    v_grows := v_new_server OR COALESCE(NEW.memory_mb, 0) > v_old_mb;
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

CREATE TRIGGER trg_enforce_service_allocation
    BEFORE INSERT OR UPDATE OF memory_mb, cpu_millis, server_id, environment_id ON compose_projects
    FOR EACH ROW EXECUTE FUNCTION enforce_service_allocation();

-- The plan's project quota.
CREATE FUNCTION enforce_project_quota() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE
    v_plan UUID;
    v_suspended BOOLEAN;
    v_needs_plan BOOLEAN;
    v_max INTEGER;
    v_count BIGINT;
BEGIN
    PERFORM lock_allocation('account', NEW.owner_user_id);
    SELECT u.plan_id,
           u.suspended_at IS NOT NULL
               OR COALESCE(pu.account_kind = 'reseller' AND pu.suspended_at IS NOT NULL, FALSE),
           u.account_kind = 'customer' AND COALESCE(pu.account_kind = 'reseller', FALSE)
    INTO v_plan, v_suspended, v_needs_plan
    FROM users u LEFT JOIN users pu ON pu.id = u.parent_user_id
    WHERE u.id = NEW.owner_user_id;
    IF v_plan IS NULL AND NOT COALESCE(v_needs_plan, FALSE) THEN
        RETURN NEW;
    END IF;
    IF v_suspended THEN
        RAISE EXCEPTION 'this account is suspended' USING ERRCODE = 'SC403';
    END IF;
    IF v_plan IS NULL THEN
        RAISE EXCEPTION 'this account has no plan yet' USING ERRCODE = 'SC404';
    END IF;
    SELECT max_projects INTO v_max FROM plans WHERE id = v_plan;
    SELECT COUNT(*) INTO v_count FROM projects WHERE owner_user_id = NEW.owner_user_id;
    IF v_count >= v_max THEN
        RAISE EXCEPTION 'the plan allows % projects and all are in use', v_max
            USING ERRCODE = 'SC409';
    END IF;
    RETURN NEW;
END $$;

CREATE TRIGGER trg_enforce_project_quota
    BEFORE INSERT ON projects
    FOR EACH ROW EXECUTE FUNCTION enforce_project_quota();

-- Keeps `service_allocations` in step with every change of a service's
-- reservation, whichever code path made it.
CREATE FUNCTION track_service_allocation() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE
    v_now TIMESTAMPTZ := clock_timestamp();
    v_owner UUID;
    v_pool UUID;
BEGIN
    IF TG_OP = 'UPDATE'
        AND NEW.memory_mb IS NOT DISTINCT FROM OLD.memory_mb
        AND NEW.server_id = OLD.server_id
        AND NEW.environment_id = OLD.environment_id THEN
        RETURN NULL;
    END IF;
    IF TG_OP <> 'INSERT' THEN
        UPDATE service_allocations SET ended_at = GREATEST(v_now, started_at)
        WHERE service_id = OLD.id AND ended_at IS NULL;
    END IF;
    IF TG_OP <> 'DELETE' AND NEW.memory_mb IS NOT NULL THEN
        SELECT p.owner_user_id INTO v_owner
        FROM environments e JOIN projects p ON p.id = e.project_id
        WHERE e.id = NEW.environment_id;
        IF v_owner IS NOT NULL THEN
            -- A change of size keeps the pool the reservation was made in;
            -- only a new server (never done to a live service) reads it anew.
            IF TG_OP = 'UPDATE' AND NEW.server_id = OLD.server_id THEN
                SELECT pool_id INTO v_pool FROM service_allocations
                WHERE service_id = OLD.id ORDER BY id DESC LIMIT 1;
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

CREATE TRIGGER trg_track_service_allocation
    AFTER INSERT OR UPDATE OF memory_mb, server_id, environment_id OR DELETE ON compose_projects
    FOR EACH ROW EXECUTE FUNCTION track_service_allocation();
