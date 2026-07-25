-- Guard APNs Unregistered responses against token-rotation races.
ALTER TABLE devices ADD COLUMN binding_generation INTEGER NOT NULL DEFAULT 0;
