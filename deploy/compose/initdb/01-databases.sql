-- One database and owner per service (database-per-service), matching
-- services/*/config/local.yaml. Runs once, on an empty data volume.
CREATE ROLE "user" LOGIN PASSWORD 'user';
CREATE DATABASE "user" OWNER "user";
CREATE ROLE board LOGIN PASSWORD 'board';
CREATE DATABASE board OWNER board;
-- new-service: databases
