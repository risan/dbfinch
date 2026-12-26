# Changelog

## 0.4.1 (2026-12-26)

**New**

- Stop **Apply** with **Cancel** or **Esc**, for example while another session has locked the table. None of the changes are saved then, and they stay in the grid.
- Open `.sql` files of up to 8 MB. The limit was 2 MB. Text above 500 KB has no colors, which also makes typing in it several times faster.

**Fixed**

- MySQL: **Cancel** stops a script of many statements. It used to be ignored after the first statement if the ones that followed returned no rows, and the server went on with the script even after its connection was closed. If only the end of the connection stops a script, DBFinch opens a new one and says so.
- MySQL: a script with more than 10,000 statements is followed to its end. It used to be shown as done after 10,000 results, and errors after that were lost.
- When the connection breaks at the moment your changes are being saved, DBFinch says that they may be saved. It used to say that nothing was changed, so applying them again could add rows twice.
- MySQL: on a connection tagged Prod, a write can no longer skip the question when `sql_mode` changes how the server reads a backslash. DBFinch checks that before it runs text that seems to only read.
- Changing or deleting a connection asks before it loses edits that you have not applied. Making it read-only used to drop them without a word, and other changes left them on the screen but impossible to apply.
- A new name, color, environment or recovery hint for a connection no longer closes what you have open on it.
- When one question opens over another window, such as the connection form, the two no longer flicker.
- The list of messages stays fast after a script with many thousand statements.

[Release notes and downloads](https://github.com/risan/dbfinch/releases/tag/v0.4.1)

## 0.4.0 (2026-12-26)

**New**

- **Export every row** of a query to a CSV file, with no row or memory limit. Right-click a result and choose **Export all rows to CSV…**, or press **Run to CSV…** to skip loading the rows first. You can cancel at any time, and the file appears only when it is complete. An export runs the query again, so it accepts only a single query that reads.
- **See the plan** of a statement without running it: press **Ctrl+L** or **Plan**. The steps show as a tree with estimated rows and costs, warnings, and the indexes that SQL Server suggests.
- **Find and replace** in the editor with **Ctrl+F** and **Ctrl+R**, with options for case and whole words. One **Ctrl+Z** takes back **Replace all**.
- **Open and save `.sql` files** with **Ctrl+O** and **Ctrl+S**, or drop them on the window. A file keeps its line endings and encoding, except that an old Windows encoding becomes UTF-8. DBFinch asks before it writes over a file that another program changed, and tabs come back with their unsaved text.
- **Indexes and foreign keys** show under each open table in the tree. Right-click a cell of a foreign key and choose **Go to customers where id = 5** to open the row it points to in its own tab.
- **Procedures and functions** are in the tree, with their arguments.
- **Copy or open the `CREATE` script** of a table, view, procedure or function. A comment names what the script lacks, such as triggers. PostgreSQL needs version 12 for this.
- The app needs no Visual C++ runtime any more, so "VCRUNTIME140.dll is missing" is gone.

**Fixed: edits**

- Changes can no longer go to another server. **Apply** could send them there after you pointed the connection at a new one and asked for a plan or an export. A tab that was busy at that moment also stayed on the old server; its next run now uses the new settings.
- Changes can no longer go to a table of the same name somewhere else. After you change the text of a table tab to read `users` without its schema, or run `USE` there, the rows are read-only, and a note says why.
- Text in a cell that you are still editing is no longer lost when you run a query, switch tabs or close the window. **Apply** sends exactly what its preview shows.
- Rows cannot be edited while changes are being applied. What you typed then used to be lost.
- A cell of a new row that you open and leave alone keeps the default of its column. It used to become `NULL`.
- SQL Server: with a login whose language writes the day first, such as British, a date in a `datetime` or `smalldatetime` column could swap its day and month when you saved, filtered, or ran copied `INSERT` statements.

**Fixed: running SQL**

- A write can no longer pass as a read in text that the server splits in another way than DBFinch did, such as `SELECT $1DELETE FROM users` on SQL Server, or a comment right after an operator on PostgreSQL. Such a write could run on a read-only connection of any engine, and without a question on one tagged Prod.
- SQL Server: stopping a query, or reaching the row limit, keeps your temp tables and your open transaction, unless `XACT_ABORT` is on. It is also much faster when the query returns many rows.
- SQL Server: `money` and `smallmoney` values are exact and show four decimals, such as `12.3400`. Large amounts used to be rounded.
- SQL Server: **Ctrl+Enter** on `CREATE PROCEDURE`, `FUNCTION` or `TRIGGER` runs all of it, up to the next `GO`. It used to stop at the first `;`, which could save half a procedure over the whole one. The first statement after a `GO` no longer runs the end of the batch before it too.
- SQL Server: DBFinch no longer closes without a word when you ran `SET SHOWPLAN_XML ON` and then a transaction command.
- SQL Server: a query with a hint at its end, such as `OPTION (MAXRECURSION 0)`, runs on a read-only connection and no longer counts as a write on one tagged Prod.
- PostgreSQL: a write with `RETURNING` always runs to its end when it returns more rows than the limit. It used to be stopped, which could undo it.
- PostgreSQL: cancelling a query that waits for a locked table stops it on the server. The next statement no longer fails with "canceling statement due to user request".
- PostgreSQL: text that is not UTF-8 shows an error, and a statement shows at most 1,000 notices. Both could close DBFinch.
- PostgreSQL: DBFinch notices a transaction that starts with a comment between the words, such as `START /* note */ TRANSACTION`.
- PostgreSQL: a function with a `BEGIN ATOMIC` body is one statement, and **Show only rows with** finds the rows of a `real` column.
- MySQL: a connection without a database can open tables. That used to fail with "No database selected".

**Fixed: the app**

- A click on the arrow in a column header sorts by that column, and column borders are easy to drag. Both often did nothing. Selecting cells starts at the cell you pressed.
- With many tabs open, the tab bar shows the tab you are on, and the mouse wheel moves it.
- Saving a CSV file can no longer damage the file it replaces, and DBFinch says first what would be missing: rows past a limit, or long values it shortened.
- Windows Credential Manager can lose a change without an error, for example a deleted password. DBFinch now checks each change, tries again, and tells you if that did not work.
- Closing DBFinch from the taskbar while it is minimized asks about unsaved edits and open transactions, and the window later opens where it was, and as large.
- **Refresh** keeps the tables open that you had open in the tree.

[Release notes and downloads](https://github.com/risan/dbfinch/releases/tag/v0.4.0)

## 0.3.0 (2026-12-23)

**New**

- DBFinch can update itself. It asks GitHub for a new version once a day and shows a button when there is one. Press **Update and restart** and it downloads the new version, checks its signature and reopens with your tabs in place.
- Nothing installs unless you say so. Unsaved edits and open transactions are asked about first.
- **Settings** has a switch for the daily check and a **Check now** button.

Versions before 0.3.0 can't update themselves, so download this one by hand.

[Release notes and downloads](https://github.com/risan/dbfinch/releases/tag/v0.3.0)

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
