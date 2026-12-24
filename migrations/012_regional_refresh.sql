-- A per-user predecessor prevents a retried bulk revocation from matching
-- credentials issued later. No credential material belongs in this table.
CREATE TABLE public.privchat_refresh_heads (
    user_id bigint PRIMARY KEY REFERENCES public.privchat_users(user_id) ON DELETE CASCADE,
    operation_id uuid NOT NULL
);
