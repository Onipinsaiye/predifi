-- Least-privilege PostgreSQL role separation for PrediFi (#498).
-- Run as the RDS master/superuser during initial database bootstrap.

DO $$
BEGIN
  IF NOT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'predifi_migrator') THEN
    CREATE ROLE predifi_migrator NOLOGIN NOSUPERUSER NOCREATEDB NOCREATEROLE;
  END IF;
  IF NOT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'predifi_runtime') THEN
    CREATE ROLE predifi_runtime NOLOGIN NOSUPERUSER NOCREATEDB NOCREATEROLE;
  END IF;
  IF NOT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'predifi_reporting') THEN
    CREATE ROLE predifi_reporting NOLOGIN NOSUPERUSER NOCREATEDB NOCREATEROLE;
  END IF;
END
$$;

-- Migrator role: full schema management on public schema
GRANT USAGE, CREATE ON SCHEMA public TO predifi_migrator;
GRANT ALL PRIVILEGES ON ALL TABLES IN SCHEMA public TO predifi_migrator;
GRANT ALL PRIVILEGES ON ALL SEQUENCES IN SCHEMA public TO predifi_migrator;

-- Runtime role: DML only (no DDL)
GRANT USAGE ON SCHEMA public TO predifi_runtime;
GRANT SELECT, INSERT, UPDATE, DELETE ON ALL TABLES IN SCHEMA public TO predifi_runtime;
GRANT USAGE, SELECT ON ALL SEQUENCES IN SCHEMA public TO predifi_runtime;

ALTER DEFAULT PRIVILEGES FOR ROLE predifi_migrator IN SCHEMA public
  GRANT SELECT, INSERT, UPDATE, DELETE ON TABLES TO predifi_runtime;
ALTER DEFAULT PRIVILEGES FOR ROLE predifi_migrator IN SCHEMA public
  GRANT USAGE, SELECT ON SEQUENCES TO predifi_runtime;

-- Reporting role: read-only SELECT access
GRANT USAGE ON SCHEMA public TO predifi_reporting;
GRANT SELECT ON ALL TABLES IN SCHEMA public TO predifi_reporting;

ALTER DEFAULT PRIVILEGES FOR ROLE predifi_migrator IN SCHEMA public
  GRANT SELECT ON TABLES TO predifi_reporting;
