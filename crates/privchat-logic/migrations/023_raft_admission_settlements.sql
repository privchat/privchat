-- Immutable result of an authenticated all-group WAL scan. Unmatched
-- suffixes were fenced off by takeover, never report them as applied.
CREATE TABLE public.privchat_raft_admission_settlements (
    request_id uuid PRIMARY KEY REFERENCES public.privchat_raft_admission_payloads(request_id),
    recovery_term bigint NOT NULL CHECK (recovery_term > 0),
    applied_count smallint NOT NULL CHECK (applied_count BETWEEN 0 AND 2),
    group_id smallint NOT NULL CHECK (group_id BETWEEN 0 AND 15),
    first_index bigint NOT NULL,
    log_term bigint NOT NULL,
    first_pts bigint NOT NULL,
    CHECK ((applied_count = 0 AND group_id = 0 AND first_index = 0 AND log_term = 0 AND first_pts = 0)
        OR (applied_count > 0 AND first_index > 0 AND log_term > 0 AND first_pts > 0))
);
