CREATE TABLE release_channel (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    channel TEXT NOT NULL CHECK (channel IN ('stable', 'beta'))
);
