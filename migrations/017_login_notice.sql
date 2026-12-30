-- now() is stable within a transaction, never across executions of a cached plan.
-- An immutable wrapper can freeze both insert defaults and queue cutoffs.
ALTER FUNCTION public.now_millis() STABLE;

-- Only new, explicitly queued standalone logins produce notices.
CREATE TABLE public.privchat_login_notices (
    log_id bigint PRIMARY KEY REFERENCES public.privchat_login_logs(log_id) ON DELETE CASCADE,
    due_at bigint NOT NULL DEFAULT public.now_millis()
);
CREATE INDEX privchat_login_notices_due ON public.privchat_login_notices(due_at, log_id);
