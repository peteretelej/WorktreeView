-- Decorations are repo-scoped, so keep them on log_pages instead of shared
-- commits rows and clear legacy refs from upgraded databases.
ALTER TABLE log_pages ADD COLUMN commit_refs TEXT NOT NULL DEFAULT '{}';
UPDATE commits SET refs = '[]' WHERE refs != '[]';
