CREATE TABLE playback (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    state_json TEXT NOT NULL,
    handoff_json TEXT
);
CREATE UNIQUE INDEX playback_operation_id ON idempotency(key) WHERE route = 'playback';
