<p align="center">
  <img src="https://raw.githubusercontent.com/risan/dbfinch/main/assets/logo.svg" width="112" height="112" alt="DBFinch logo">
</p>

<h1 align="center">DBFinch</h1>

<p align="center">
  A small, quick SQL client for Windows.<br>
  Works with SQL Server, PostgreSQL and MySQL.
</p>

<p align="center">
  <a href="https://github.com/risan/dbfinch/releases/latest/download/dbfinch.exe"><b>Download for Windows</b></a> &nbsp;|&nbsp;
  <a href="https://dbfinch.risanb.com">Website</a> &nbsp;|&nbsp;
  <a href="CHANGELOG.md">Changelog</a>
</p>

![DBFinch showing a schema tree, a SQL query and its results](https://raw.githubusercontent.com/risan/dbfinch/main/docs/screenshot.webp)

## Get started

1. **[Download dbfinch.exe](https://github.com/risan/dbfinch/releases/latest/download/dbfinch.exe)** and open it. There is nothing to install.
2. **Add a connection.** Fill in the server details, or paste a `postgres://` or `mysql://` URL and press **Fill**. Press **Test connection**, then **Save**.
3. **Look around.** Click a table to see its rows, or press **Ctrl+T** to write a query and **Ctrl+Enter** to run it.

You need 64-bit Windows and a database your PC can reach.

When a new version is out, a button appears at the top of the window. Press it to update and restart. Versions before 0.3.0 don't have this, so download those one last time.

<details>
<summary>Windows shows a warning</summary>

**"Windows protected your PC"** appears because the file is not code signed yet. Choose **More info**, then **Run anyway**. To check the file first, run `Get-FileHash .\dbfinch.exe` in PowerShell and compare the result with [SHA256SUMS.txt](https://github.com/risan/dbfinch/releases/latest/download/SHA256SUMS.txt).
</details>

## What it does

- **Browse** databases, schemas, tables, views, columns, indexes, foreign keys, procedures and functions. Sort and filter a table from its header and cells, and go from a foreign key to the row it points to.
- **See how it was made.** Copy or open the `CREATE` script of a table, view, procedure or function. A comment at the top names what it leaves out, such as triggers. For MySQL it does not mention permissions.
- **Query** in tabs, with highlighting, completion, find and replace, and a searchable history.
- **See the plan first.** **Ctrl+L** shows how the server would run a statement, step by step, with estimated rows and costs, and without running it.
- **Open and save `.sql` files** of up to 8 MB, with a warning before you overwrite a change made elsewhere.
- **Edit** rows in tables that have a primary key. You see the SQL before it runs, and it runs in one transaction.
- **Export every row** of a query to a CSV file of any size, with progress and Cancel.
- **Copy or save** results as CSV, or copy them as TSV, JSON or `INSERT` statements.
- **Stay safe.** Connections tagged **Prod** start read-only, and every write asks first.

## Shortcuts

| Keys | Action |
| --- | --- |
| Ctrl+Enter | Run the selection, or the statement under the cursor |
| Ctrl+Shift+Enter | Run the whole tab |
| Ctrl+L | Show the estimated plan, without running |
| Esc | Stop the running query, or close the find bar |
| Ctrl+T | New query |
| Ctrl+P | Find a table |
| Ctrl+Space | Complete |
| Ctrl+/ | Comment or uncomment |
| Ctrl+F | Find in the tab (F3: next match) |
| Ctrl+R | Find and replace |
| Ctrl+O | Open `.sql` files |
| Ctrl+S | Save the tab to its file (with Shift: as another file) |
| Ctrl+H | Query history |
| F1 | All shortcuts |

## Good to know

- **Passwords** are kept in Windows Credential Manager. Connections, settings, history and open tabs are kept in `%APPDATA%\dbfinch` as plain text, so keep secrets out of saved SQL.
- **Read-only** limits what DBFinch will run. For a hard guarantee, connect with a database account that can only read.
- **Updates** are checked once a day by asking GitHub, and nothing else is sent. DBFinch installs one only when you say so, and only if it is signed with the DBFinch key. Turn the check off in **Settings**.
- **Encryption** is on and certificates are checked by default. You can add your own CA certificate under **Advanced**.
- **Recovery hint**, also under **Advanced**, is a note to yourself, such as how to start a tunnel. DBFinch shows it when the server can't be reached.
- **Plans** are estimates, and work only while no transaction is open. They work for statements that read or change rows, one at a time, or one batch on SQL Server. SQL Server asks for the `SHOWPLAN` permission, and MySQL needs version 8.0.18. PostgreSQL may call some functions of a statement while it plans, but only read-only. MySQL may run stored functions, so there DBFinch only plans statements that call MySQL's own functions; it does not see a call inside a view. There are no plans for MariaDB.
- **MySQL procedures and functions** contain `;`, so **Ctrl+Enter** runs only a part of one. Run its script with **Ctrl+Shift+Enter**.
- **After `USE`**, or a temporary table on MySQL, the rows in the tab of a table are read-only. Open the table again to edit it.
- **Manual** mode gives you **Commit** and **Rollback** buttons. If a SQL Server query can't be confirmed as stopped, DBFinch may drop the connection, which rolls back the open transaction.

<details>
<summary>Custom settings folder, presets and upgrades</summary>

- Set `DBFINCH_CONFIG_DIR` to keep settings in another folder.
- Put a `presets.toml` in that folder to add connections on first launch. It uses the same `[[connections]]` records as `connections.toml`.
- Coming from SqlDesk or `jb-db-browser`? Open DBFinch and your settings and passwords are moved over. `SQLDESK_CONFIG_DIR` and `JBDB_CONFIG_DIR` still work when `DBFINCH_CONFIG_DIR` is not set.

</details>

## Build from source

Install [Rust](https://rustup.rs) (MSVC toolchain) and the Visual Studio Build Tools with **Desktop development with C++**. Then run:

```powershell
cargo build --release --locked
.\target\release\dbfinch.exe
```

The SQL Server driver in [vendor/tiberius](vendor/tiberius/DBFINCH.md) is a copy of [tiberius](https://github.com/prisma/tiberius) with two small fixes: stopping a query keeps the connection, its temp tables and its open transaction, and large `money` values are exact. `cargo install dbfinch` builds with the original driver and does not have these fixes, and it stops with an error when it saves every row of a query that has a `money` value too large to be exact. Build from this repository instead.

See [AGENTS.md](AGENTS.md) for tests and how the code is laid out. Found a problem? [Open an issue](https://github.com/risan/dbfinch/issues).

## License

[MIT](LICENSE). The copy of tiberius keeps its own [MIT](vendor/tiberius/LICENSE-MIT.txt) or [Apache 2.0](vendor/tiberius/LICENSE-APACHE.txt) license.
