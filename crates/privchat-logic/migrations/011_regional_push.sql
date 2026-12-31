-- Connection updates have an independent lifecycle. Only durable device
-- registration or push configuration writes advance this revision.
ALTER TABLE public.privchat_user_devices
    ADD COLUMN push_revision bigint NOT NULL DEFAULT 1 CHECK (push_revision > 0);
