# Changelog

## 0.2.0 (2026-12-23)

**New**

- Sort a table from its column headers, and filter it from any cell. Load more rows with one click, or change how many load in Settings.
- Save results as a CSV file, and copy cells together with their column names.
- Comment lines with Ctrl+/, rename tabs, close other tabs, and press F1 for all shortcuts.
- Choose a text size in Settings.
- A new logo, a clearer first-run screen, and settings and connection forms grouped by topic, with rarely used options under Advanced.

**Fixed**

- Read-only connections refuse SQL Server statements disguised as column aliases, and MySQL executable comments.
- Pending edits are no longer lost or applied to other rows after a query runs again. DBFinch asks before discarding them.
- A PostgreSQL commit that the server turned into a rollback is reported as an error. A refused commit leaves the transaction open.
- SQL Server temporary tables stay available to later statements in the same session.
- SQL Server `datetime` values can be edited and copied without a conversion error.
- IPv6 addresses work in connections, and a settings file that cannot be read is backed up before it is replaced.

**Changed**

- Updated all dependencies.

[Release notes and downloads](https://github.com/risan/dbfinch/releases/tag/v0.2.0)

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
