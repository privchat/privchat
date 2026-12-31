-- Raft replay supplies the original version. Ordinary INSERTs omit the
-- column, and ordinary UPDATEs leave it unchanged.
CREATE OR REPLACE FUNCTION public.privchat_set_channel_read_cursor_sync_version()
RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF TG_OP = 'INSERT' THEN
        IF NEW.sync_version IS NULL THEN
            NEW.sync_version := nextval('privchat_channel_read_cursor_sync_version_seq');
        END IF;
    ELSIF NEW.sync_version IS NULL OR NEW.sync_version <= OLD.sync_version THEN
        NEW.sync_version := nextval('privchat_channel_read_cursor_sync_version_seq');
    END IF;
    RETURN NEW;
END;
$$;
