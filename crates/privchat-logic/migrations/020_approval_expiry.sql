-- Match Logic's bounded expiry scan without sorting historical requests.
CREATE INDEX idx_pgjr_pending_expiry
    ON public.privchat_group_join_requests (expires_at, request_id)
    WHERE status = 0 AND expires_at IS NOT NULL;
