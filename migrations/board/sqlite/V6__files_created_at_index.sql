-- The administrators' file list is ordered by the time of the upload.
CREATE INDEX idx_files_created_at ON files (created_at, id);
