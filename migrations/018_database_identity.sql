-- One non-secret logical database identifier, preserved by physical replication.
CREATE TABLE public.privchat_database_identity (
    singleton boolean PRIMARY KEY DEFAULT true CHECK (singleton),
    database_id uuid NOT NULL DEFAULT pg_catalog.gen_random_uuid()
);
INSERT INTO public.privchat_database_identity DEFAULT VALUES;
-- Every restricted Logic pool needs to read the identifier on reconnect.
GRANT SELECT (database_id) ON public.privchat_database_identity TO PUBLIC;
