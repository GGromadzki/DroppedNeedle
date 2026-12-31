-- DN 4.0 entity layer: declarative intent over the file-based library.
-- A desired release group exists whether or not any file fulfils it yet;
-- physical files stay in local_tracks as locations (evidence), never as
-- the identity of the album. Policies resolve pin > release_group >
-- artist > global at read time; this migration only stores the rows.

CREATE TABLE dn4_desired_release_groups (
    rg_mbid TEXT PRIMARY KEY,
    pinned_release_mbid TEXT,
    mode TEXT NOT NULL DEFAULT 'offline'
        CHECK (mode IN ('offline', 'link', 'either')),
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
) STRICT;

CREATE TABLE dn4_policies (
    scope_kind TEXT NOT NULL
        CHECK (scope_kind IN ('global', 'artist', 'release_group')),
    scope_id TEXT NOT NULL DEFAULT '',
    level INTEGER NOT NULL DEFAULT 2
        CHECK (level BETWEEN 1 AND 4),
    mode TEXT CHECK (mode IN ('offline', 'link', 'either')),
    quality_cap TEXT,
    updated_at INTEGER NOT NULL,
    PRIMARY KEY (scope_kind, scope_id)
) STRICT;

INSERT INTO dn4_policies (scope_kind, scope_id, level, updated_at)
VALUES ('global', '', 2, 0);

PRAGMA user_version = 251;
