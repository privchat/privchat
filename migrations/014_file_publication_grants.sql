-- App database only. Never persist the bearer secret or attachment keys.
CREATE TABLE public.privchat_file_publication_grants (
    file_id bigint PRIMARY KEY CHECK (file_id > 0),
    cluster text NOT NULL CHECK (octet_length(cluster) BETWEEN 1 AND 128),
    node text NOT NULL CHECK (octet_length(node) BETWEEN 1 AND 128),
    identity bytea NOT NULL CHECK (octet_length(identity) BETWEEN 1 AND 8192),
    expires_at timestamptz NOT NULL,
    sealed bytea CHECK (octet_length(sealed) = 32)
);
CREATE INDEX privchat_file_publication_expiry ON public.privchat_file_publication_grants(expires_at);
