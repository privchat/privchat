-- Preserve a committed regional version when replaying a friendship update.
CREATE OR REPLACE FUNCTION public.assign_privchat_friend_sync_version()
RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF NEW.sync_version IS NULL OR NEW.sync_version <= OLD.sync_version THEN
        NEW.sync_version := nextval('privchat_friend_sync_version_seq');
    END IF;
    RETURN NEW;
END;
$$;
