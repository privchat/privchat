-- Only new winning receipts enqueue a push. Existing receipts stay terminal.
ALTER TABLE public.privchat_message_delivery_receipts
    ADD COLUMN notify_pts bigint,
    ADD COLUMN notify_due bigint,
    ADD COLUMN notify_batch uuid,
    ADD COLUMN notify_owner uuid,
    ADD COLUMN notify_attempts integer NOT NULL DEFAULT 0,
    ADD COLUMN notify_sent bigint;

CREATE INDEX delivery_notification_due
    ON public.privchat_message_delivery_receipts (notify_due, server_message_id)
    WHERE receipt_type = 'delivered' AND notify_due IS NOT NULL;

CREATE INDEX delivery_notification_batch
    ON public.privchat_message_delivery_receipts (notify_batch)
    WHERE notify_batch IS NOT NULL;
