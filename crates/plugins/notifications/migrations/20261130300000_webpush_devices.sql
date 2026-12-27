-- Spec 038 / H17 decision 39. A person's browser is a personal channel of kind
-- `webpush`; one channel per push service endpoint, so subscribing a browser again updates it.
-- (The plan's `webpush_subscriptions` table stays empty: a device as a channel has the delivery
-- log, rate limits, bursts and replay every channel has.)
CREATE UNIQUE INDEX IF NOT EXISTS channels_webpush_endpoint
    ON p_notifications.channels ((config->>'endpoint')) WHERE kind = 'webpush';
