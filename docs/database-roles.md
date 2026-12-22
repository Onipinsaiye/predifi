# Database Role Separation

PrediFi separates PostgreSQL database privileges into three least-privilege roles provisioned by `scripts/init-db-roles.sql`:

| Role | Purpose | Privileges |
| ---- | ------- | ---------- |
| `predifi_migrator` | Schema migrations (`sqlx migrate`) | `USAGE, CREATE` on `public`, `ALL` on tables & sequences |
| `predifi_runtime` | Backend API & workers | `SELECT, INSERT, UPDATE, DELETE` on tables, `USAGE, SELECT` on sequences (no DDL) |
| `predifi_reporting` | Analytics & read-only exports | `SELECT` only on tables |

## Operational Rules

1. Never use the master/superuser credentials for application runtime connections.
2. Run migrations exclusively with `predifi_migrator` in CI/CD or controlled maintenance windows.
3. Point BI/reporting queries exclusively at `predifi_reporting` (preferably against a read replica).
