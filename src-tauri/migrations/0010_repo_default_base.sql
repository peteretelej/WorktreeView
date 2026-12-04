CREATE TABLE repo_default_base (
  repo_path TEXT PRIMARY KEY REFERENCES repos(path) ON DELETE CASCADE,
  branch TEXT NOT NULL
);
