-- Decorations are repo-scoped, so keep them on log_pages instead of shared
-- commits rows and clear legacy refs from upgraded databases. The empty-string
-- default marks pre-0012 rows so callers refresh decorations once (store_log_page
-- always writes non-empty JSON `{}` or `{...}`).
ALTER TABLE log_pages ADD COLUMN commit_refs TEXT NOT NULL DEFAULT '';
UPDATE commits SET refs = '[]' WHERE refs != '[]';
