# Changelog

## 0.1.1 (2026-12-21)

- Show saved recovery hints with a copy button when a database endpoint is unreachable. Local connections without a saved hint show a reminder to check the database or tunnel.
- Reduce idle memory use and the memory needed to hold query results.
- Load databases and schemas in the sidebar after reconnecting following an initial connection failure.

[Release notes and downloads](https://github.com/risan/dbfinch/releases/tag/v0.1.1)

## 0.1.0 (2026-12-20)

Initial public release for Windows x64.

- Connect to SQL Server, PostgreSQL, or MySQL. Paste a PostgreSQL or MySQL connection URL to fill in the connection form, and test connections before saving them.
- Browse databases, schemas, tables, views, and columns. Run SQL in tabs with syntax highlighting, schema-aware completion, cancellation, and searchable query history.
- Copy results as TSV, CSV, JSON, or SQL `INSERT` statements. Review pending cell edits before applying them to tables with primary keys. Use manual transactions to commit or roll back changes.
- Verify server certificates by default, store passwords in Windows Credential Manager, and use read-only mode to guard against accidental writes. New connections tagged **Prod** default to read-only.

[Release notes and downloads](https://github.com/risan/dbfinch/releases/tag/v0.1.0)
