-- Each claim delegates a bounded state/history delivery to one Msg boot.
-- next_attempt_at is also the lease deadline. Older workers skip leased rows.
ALTER TABLE public.privchat_call_effects
    ADD COLUMN lease_id uuid,
    ADD COLUMN lease_boot uuid,
    ADD CONSTRAINT privchat_call_effects_lease_pair CHECK ((lease_id IS NULL) = (lease_boot IS NULL));
