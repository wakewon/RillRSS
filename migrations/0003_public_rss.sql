-- NULL keeps new and existing subscriptions private until the admin shares one.
ALTER TABLE feeds ADD COLUMN public_rss_token TEXT;
CREATE UNIQUE INDEX feeds_public_rss_token ON feeds(public_rss_token) WHERE public_rss_token IS NOT NULL;

CREATE INDEX items_public_rss ON items(feed_id, published_at DESC, id DESC)
    WHERE hidden = 0 AND superseded_by IS NULL;
