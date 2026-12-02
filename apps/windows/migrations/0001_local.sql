CREATE TABLE catalog (
  kind TEXT NOT NULL, id TEXT NOT NULL, revision INTEGER NOT NULL,
  payload TEXT, search TEXT NOT NULL DEFAULT '', deleted INTEGER NOT NULL DEFAULT 0,
  slot TEXT NOT NULL DEFAULT 'live', PRIMARY KEY(kind,id,slot)
);
CREATE TABLE sync_state (
  id INTEGER PRIMARY KEY CHECK(id=1), generation TEXT NOT NULL, cursor TEXT NOT NULL
);
CREATE TABLE local_media (
  track TEXT PRIMARY KEY, revision INTEGER NOT NULL, quality TEXT NOT NULL,
  sha TEXT NOT NULL, bytes INTEGER NOT NULL, name TEXT NOT NULL
);
CREATE TABLE selections (
  id TEXT PRIMARY KEY, label TEXT NOT NULL, request TEXT
);
CREATE TABLE pins (
  selection TEXT NOT NULL REFERENCES selections(id) ON DELETE CASCADE,
  position INTEGER NOT NULL, track TEXT NOT NULL,
  PRIMARY KEY(selection,position)
);
CREATE INDEX track_pins ON pins(track);
CREATE TABLE transfers (
  selection TEXT PRIMARY KEY, operation TEXT NOT NULL, manifest TEXT, request TEXT NOT NULL,
  label TEXT NOT NULL, mode INTEGER NOT NULL
);
CREATE TABLE garbage (name TEXT PRIMARY KEY);
