-- Deploy tokens (CapRover "app tokens"), service descriptions and tags, and
-- the template a service was installed from.

-- A deploy token authorizes one thing for one service: queueing a deployment
-- (`POST /api/deploy-tokens/deploy`). Like an API key, only the lookup
-- prefix and an Argon2id hash of the secret are stored; the token is shown
-- once, when it is created.
CREATE TABLE deploy_tokens (
    id UUID PRIMARY KEY,
    compose_project_id UUID NOT NULL REFERENCES compose_projects(id) ON DELETE CASCADE,
    name TEXT NOT NULL CHECK (length(name) BETWEEN 1 AND 100),
    prefix TEXT NOT NULL UNIQUE CHECK (prefix ~ '^[0-9a-f]{12}$'),
    secret_hash TEXT NOT NULL,
    created_by UUID REFERENCES users(id) ON DELETE SET NULL,
    expires_at TIMESTAMPTZ,
    last_used_at TIMESTAMPTZ,
    revoked_at TIMESTAMPTZ,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE INDEX deploy_tokens_service ON deploy_tokens (compose_project_id, created_at DESC);

-- Free-text description and grouping labels (`[a-z0-9-]{1,32}`, at most 10;
-- the pattern is enforced by the API, the bounds here).
ALTER TABLE compose_projects
    ADD COLUMN description TEXT NOT NULL DEFAULT '' CHECK (char_length(description) <= 500),
    ADD COLUMN tags TEXT[] NOT NULL DEFAULT '{}' CHECK (cardinality(tags) <= 10),
    -- The catalogue template a service was installed from, if any.
    ADD COLUMN template_id TEXT CHECK (template_id IS NULL OR char_length(template_id) <= 64);

CREATE INDEX compose_projects_tags ON compose_projects USING GIN (tags);

-- Which token queued a deployment (`trigger = 'token'`), and the image a
-- token deployment of an image application used instead of the stored one
-- (an image reference only, never a credential).
ALTER TABLE compose_deployments
    ADD COLUMN deploy_token_id UUID REFERENCES deploy_tokens(id) ON DELETE SET NULL,
    ADD COLUMN image_override TEXT CHECK (image_override IS NULL OR char_length(image_override) <= 255);
