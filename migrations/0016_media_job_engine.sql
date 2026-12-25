-- The engine of the backend, which decides how to ask for a job. It is empty for jobs from before
-- this column, whose kind says enough.
ALTER TABLE media_job ADD COLUMN engine TEXT NOT NULL DEFAULT '';
