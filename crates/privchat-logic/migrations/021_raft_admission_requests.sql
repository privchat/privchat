-- Immutable control records. Never grant this table to Msg or File.
CREATE TABLE public.privchat_raft_admission_requests (
    request_id uuid PRIMARY KEY CHECK (request_id <> '00000000-0000-0000-0000-000000000000'),
    gid text UNIQUE NOT NULL CHECK (octet_length(gid) BETWEEN 1 AND 199),
    role_name name NOT NULL DEFAULT current_user,
    fingerprint bytea NOT NULL CHECK (octet_length(fingerprint) = 32),
    channel_id bigint NOT NULL CHECK (channel_id > 0),
    message_ids bigint[] NOT NULL CHECK (
        cardinality(message_ids) BETWEEN 1 AND 2 AND array_ndims(message_ids) = 1
        AND array_position(message_ids, NULL) IS NULL AND 0 < ALL(message_ids)
    ),
    registered_at timestamptz NOT NULL DEFAULT clock_timestamp()
);
