# DBFinch

DBFinch is a Windows desktop client for SQL Server, PostgreSQL, and MySQL. Browse database objects, run SQL in tabs, and inspect or edit table data in a grid.

## Download for Windows x64

[Download DBFinch](https://github.com/risan/dbfinch/releases/latest/download/dbfinch.exe) and run the portable `dbfinch.exe`. You’ll need a database server your PC can reach and an account with permission to connect. If Windows reports that `VCRUNTIME140.dll` is missing, install the [Microsoft Visual C++ x64 Redistributable](https://aka.ms/vc14/vc_redist.x64.exe).

To verify the download, run the command below in the folder containing `dbfinch.exe` and compare the hash with the entry in [SHA256SUMS.txt](https://github.com/risan/dbfinch/releases/latest/download/SHA256SUMS.txt).

```powershell
Get-FileHash .\dbfinch.exe -Algorithm SHA256
```

## Get started

1. Open the connection picker and choose **Add connection…**. Enter your server details, or paste a PostgreSQL or MySQL connection URL and click **Fill**.
2. Select **Test connection**, then **Save**. Select the saved connection if needed, then expand the schema tree to browse tables, views, and columns. Press **Ctrl+P** to find a table by name.
3. Press **Ctrl+T** to open a query tab. Use **Ctrl+Enter** to run the selected SQL or the statement under the cursor, **Ctrl+Shift+Enter** to run the whole tab, and **Esc** to cancel a running query.

If a connection depends on a local database or a tunnel, save setup instructions in **Recovery hint** when editing the connection. DBFinch stores hints as plain text, so keep passwords and tokens out of this field. When DBFinch reports that it can't reach the server, the failure panel shows the hint beside **Reconnect**. **Copy hint** copies the full text to the clipboard. For unreachable loopback connections without a saved hint, DBFinch reminds you to check the local database or tunnel.

The SQL editor highlights syntax and offers schema-aware completion with **Ctrl+Space**. Press **Ctrl+H** to search query history. In the results grid, right-click a selection to copy it as TSV, CSV, JSON, or SQL `INSERT` statements.

On writable connections, open a table with a primary key to edit its cells and review changes before applying them. Choose **Manual** transaction mode to use the **Commit** and **Rollback** controls.

In a SQL Server manual transaction, DBFinch’s row cap can temporarily override a lower session `SET ROWCOUNT` for some `SELECT` statements. If DBFinch can’t confirm that SQL Server canceled a query, it may drop the connection, rolling back any open transaction.

## Connection safety and local data

- TLS uses **Encrypt and verify** by default. The connection form accepts a custom CA certificate for servers that need one.
- **Read-only** restricts the SQL that DBFinch runs. New **Prod** connections start in read-only mode and require you to type the connection name to turn it off. Use a read-only database account to enforce permissions on the server.
- DBFinch keeps saved connections, settings, query history, and open tab contents in `%APPDATA%\dbfinch`. Windows Credential Manager stores saved passwords. Keep sensitive values in mind when writing SQL that will be saved in a tab or history.

Set `DBFINCH_CONFIG_DIR` to use a different settings directory. An optional `presets.toml` can seed connections on first launch using the same `[[connections]]` records as `connections.toml`. Enter passwords through the connection form.

When upgrading from SqlDesk (`sqldesk`) or `jb-db-browser`, launch DBFinch to migrate settings from the default configuration directory and move saved passwords to their new Windows Credential Manager entries. If `DBFINCH_CONFIG_DIR` is unset, DBFinch still accepts `SQLDESK_CONFIG_DIR` or `JBDB_CONFIG_DIR` for a custom directory.

## Build from source

On Windows x64, install stable Rust with the x64 MSVC toolchain and Visual Studio Build Tools with the **Desktop development with C++** workload and Windows SDK. From the repository root, run the following command.

```powershell
cargo build --release --locked
```

Run `target\release\dbfinch.exe`. See the [repository guide](AGENTS.md) for development and testing and the [changelog](CHANGELOG.md) for release notes.

## License

DBFinch is licensed under the [MIT License](LICENSE).
