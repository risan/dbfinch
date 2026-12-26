# Changelog

## Unreleased

**New**

- Save every row of a result as a CSV file, with no row or memory limit and no shortened values. Right-click a result and choose **Export all rows to CSV…**. DBFinch runs the query again and writes the rows as they arrive, while your loaded rows and edits stay.
- **Run to CSV…** in the toolbar runs the current query straight to a file, without loading the rows first.
- You can cancel an export at any time and work in other tabs meanwhile. The file appears only when it is complete.
- Only a single query that reads can be exported. It runs a second time, and what its functions change in a transaction is undone. Your open transaction, temp tables and settings stay as they are, except that on SQL Server with `XACT_ABORT ON` a cancel rolls the transaction back, as it does for every query.
- Find text in the editor with **Ctrl+F**, and replace it with **Ctrl+R**. Every match is marked and counted, with options for case and whole words. **F3** goes to the next one, and one **Ctrl+Z** takes back **Replace all**.
- Open `.sql` files with **Ctrl+O**, or drop them on the window, and save with **Ctrl+S** or **Ctrl+Shift+S**. A file keeps its line endings and its encoding, except that one in an old Windows encoding becomes UTF-8. A dot marks a tab whose text is not in its file yet.
- DBFinch never writes over a file that another program changed without asking. When you come back to the window it tells you about such a change, and you can reload the file or keep your text.
- An open table in the tree also shows its indexes and foreign keys. Click a foreign key to open the table it points to, and hover for its rules, the included columns or the filter.
- Right-click a cell of a foreign key and choose **Go to customers where id = 5** to open the row it points to. It opens in a tab of its own, so your filters, order and edits stay where they are.
- The tree lists procedures and functions with their arguments, and its filter finds them. Click one to open its `CREATE` script in a new tab. Nothing runs by itself.
- Right-click a table, view, procedure or function and choose **Copy CREATE script** or **Open CREATE script**. A comment names what the script lacks, such as triggers, and says so when SQL Server still has the name from before a rename. For MySQL it does not mention permissions. PostgreSQL needs version 11 for the lists and 12 for the scripts.
- See how the server would run a statement, without running it: press **Ctrl+L** or **Plan**. The steps show as a tree with estimated rows and costs, warnings, and the indexes that SQL Server suggests. **Copy plan** copies the server's own answer.
- **Refresh** keeps the tables open that you had open in the tree.
- Closing a tab asks about unsaved changes in its file. Quitting does not have to: tabs come back with their files and unsaved text.

**Fixed**

- Text in a cell that you are still editing is no longer lost when you click **Run**, a filter or **Show more rows**, switch tabs, or close the tab or the window. **Apply** sends exactly what its preview shows: text of an open cell, or keys pressed behind the preview, could be sent without being shown.
- After you point a connection at another server, **Apply** no longer sends the changes of the rows you still see to the new one. It could, if you had asked for a plan or an export in between.
- Edits in a table tab can no longer go to a table of the same name somewhere else. When you change the text to read `users` without its schema, or after `USE`, the rows are read-only, and a note says why. Generated queries name the schema, so they are not affected.
- A connection that you edit while one of its tabs runs a query or has an open transaction is used by the next run after that. The tab used to stay on the old server.
- While changes are being applied, or a table waits for its connection, its rows cannot be edited. What you typed then used to be lost.
- A cell of a new row that you open and leave alone keeps the default of its column. It used to become `NULL`.
- A click on the arrow in a column header sorts by that column. It used to do nothing until the column was already sorted.
- Dragging the border of a column changes its width at once. It mostly did nothing unless you held the button still first. Selecting cells with the mouse starts at the cell you pressed.
- With many tabs open, the tab bar shows the tab you are on, and its two buttons stay in sight. The mouse wheel moves the bar.
- Windows Credential Manager can lose a change without an error, for example a deleted password. DBFinch now checks each change, tries again, and tells you if that did not work.
- Closing DBFinch from the taskbar while it is minimized asks about unsaved edits and open transactions, as it does when the window is open. It used to close at once.
- The window opens where it was, and as large, when DBFinch was closed while minimized. It used to come back small, in a corner of the screen.
- SQL Server: with a login whose language writes the day first, such as British, a date in a `datetime` or `smalldatetime` column could swap its day and month: when you saved an edited cell, filtered by a cell, or ran rows copied as `INSERT`. Dates are now sent in a form that every login reads the same.
- Editing a connection while one of its tabs is still connecting takes effect in that tab at once. Its query used to run with the old settings.
- SQL Server: **Ctrl+Enter** on `CREATE PROCEDURE`, `FUNCTION` or `TRIGGER` runs all of it, up to the next `GO`, and says so. It used to run only up to the first `;`, which could save half a procedure over the whole one.
- SQL Server: **Ctrl+Enter** on the first statement after a `GO` no longer runs the end of the batch before it too.
- PostgreSQL: a function with a `BEGIN ATOMIC` body is one statement. It used to be cut at its first `;`.
- PostgreSQL: **Show only rows with** finds the rows of a `real` column. It used to find none for a number such as `1.1`.
- MySQL: a connection without a database can open tables and select their first rows. Both used to fail with "No database selected". The database list has **All databases** to go back.
- Saving a CSV file can no longer damage the file it replaces. The old file stays until the new one is complete, also when the disk is full or the file is open in Excel. The new file keeps the permissions of the old one, and closing the window waits for it.
- DBFinch says what is missing before it saves a CSV file that would be incomplete: rows past a limit, rows of a query that was stopped, or long values it shortened.
- SQL Server: DBFinch no longer closes without a word when you ran `SET SHOWPLAN_XML ON` and then a transaction command.
- SQL Server: stopping a query, or reaching the row limit, no longer loses your temp tables. Cancelling keeps an open transaction open, unless `XACT_ABORT` is on.
- SQL Server: cancelling a query that returns many rows is much faster.
- SQL Server: `money` and `smallmoney` values are exact. Large amounts used to be rounded. They now show four decimals, such as `12.3400`.
- SQL Server: cancelling keeps the session and its open transaction in three more cases: while a large value arrives over a slow connection, in a batch that runs many statements, and when the query has returned some rows and is still looking for more.
- SQL Server: a query with a hint at its end, such as `OPTION (MAXRECURSION 0)`, runs on a read-only connection and no longer counts as a write on one tagged Prod.
- PostgreSQL: cancelling a query that waits for a locked table stops it on the server, so the next statement runs right away.
- PostgreSQL: after a result reached the row limit, or a query was cancelled, the next statement could fail with "canceling statement due to user request". It no longer does.
- PostgreSQL: a write with `RETURNING` always runs to its end when it returns more rows than the limit. It used to be stopped, which could undo it.
- PostgreSQL: text that is not UTF-8 shows an error. It used to close DBFinch.
- PostgreSQL: DBFinch notices a transaction that starts with a comment between the words, such as `START /* note */ TRANSACTION`.
- PostgreSQL: a statement shows at most 1,000 notices, so one that sends millions cannot use up the memory.
- DBFinch no longer needs the Visual C++ runtime, so it opens on a clean copy of Windows.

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
