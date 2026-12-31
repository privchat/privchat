-- Service registration is separate from Raft membership and user sessions.
-- A cluster row serializes directory revisions, including concurrent Logic replicas.
CREATE TABLE public.privchat_service_directory (
    cluster text PRIMARY KEY CHECK (octet_length(cluster) BETWEEN 1 AND 128),
    epoch uuid NOT NULL,
    revision bigint NOT NULL DEFAULT 0 CHECK (revision >= 0)
);

-- Keep registration identities after retirement. No secrets or endpoints in history.
CREATE TABLE public.privchat_service_registrations (
    cluster text NOT NULL REFERENCES public.privchat_service_directory(cluster),
    role smallint NOT NULL CHECK (role BETWEEN 1 AND 4),
    node text NOT NULL CHECK (octet_length(node) BETWEEN 1 AND 128),
    generation bigint NOT NULL CHECK (generation > 0),
    boot_id uuid NOT NULL,
    request_id uuid NOT NULL,
    PRIMARY KEY (cluster, role, node, generation),
    UNIQUE (cluster, role, node, request_id)
);
CREATE INDEX privchat_service_boot_history
    ON public.privchat_service_registrations(cluster, role, node, boot_id);

-- A tombstone is also a coalesced deletion for every watcher whose revision
-- predates the change. Never discard a row without changing the directory epoch.
CREATE TABLE public.privchat_service_slots (
    cluster text NOT NULL,
    role smallint NOT NULL,
    node text NOT NULL,
    generation bigint NOT NULL,
    lease_id uuid NOT NULL,
    endpoint text NOT NULL CHECK (octet_length(endpoint) BETWEEN 1 AND 128),
    capabilities bigint NOT NULL CHECK (capabilities >= 0),
    seq bigint NOT NULL DEFAULT 0 CHECK (seq >= 0),
    ready bigint NOT NULL DEFAULT 0 CHECK (ready >= 0 AND (ready & capabilities) = ready),
    draining boolean NOT NULL DEFAULT false,
    retired boolean NOT NULL DEFAULT false,
    expires_at timestamptz NOT NULL,
    revision bigint NOT NULL CHECK (revision > 0),
    PRIMARY KEY (cluster, role, node),
    FOREIGN KEY (cluster, role, node, generation)
        REFERENCES public.privchat_service_registrations(cluster, role, node, generation)
);
CREATE INDEX privchat_service_updates ON public.privchat_service_slots(cluster, role, revision);
