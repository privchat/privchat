-- Null denotes a legacy reservation or an upload outside the private proxy.
ALTER TABLE public.privchat_file_publication_grants
    ADD COLUMN callback_sha256 bytea CHECK (octet_length(callback_sha256) = 32);
ALTER TABLE public.privchat_file_uploads
    ADD COLUMN callback_sha256 bytea CHECK (octet_length(callback_sha256) = 32);
