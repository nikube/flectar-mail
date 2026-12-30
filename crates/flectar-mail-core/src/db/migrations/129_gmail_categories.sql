-- Whether the mail that was here before the app knew of Gmail's categories is
-- filed in this one. New mail brings its categories along, and a listing of the
-- Inbox, once for each category, tells of the rest.
ALTER TABLE gmail_labels ADD COLUMN mail_listed INTEGER NOT NULL DEFAULT 0;
