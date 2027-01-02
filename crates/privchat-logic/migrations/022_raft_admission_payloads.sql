-- One terminal choice per admission. Empty bytes permanently bar submission.
CREATE TABLE public.privchat_raft_admission_payloads (
    request_id uuid PRIMARY KEY REFERENCES public.privchat_raft_admission_requests(request_id),
    digests bytea NOT NULL CHECK (octet_length(digests) IN (0, 32, 64))
);
