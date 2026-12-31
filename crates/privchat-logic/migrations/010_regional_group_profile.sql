-- Preserve the version from the group profile command during projection.
CREATE OR REPLACE FUNCTION public.assign_privchat_group_sync_version()
RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF NEW.sync_version IS NULL OR NEW.sync_version <= OLD.sync_version THEN
        NEW.sync_version := nextval('privchat_group_sync_version_seq');
    END IF;
    RETURN NEW;
END;
$$;
