# Maintaining DBFinch

DBFinch is a native Windows SQL client built with Rust and egui/eframe. It supports SQL Server, PostgreSQL, and MySQL. Use the MSVC Rust toolchain and Visual Studio Build Tools with the C++ workload and Windows SDK. OpenGL (`glow`) is the default renderer. To check the alternate renderer, run `cargo check --locked --no-default-features --features wgpu`.

## Build and test

```powershell
cargo fmt --all -- --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked --lib
cargo build --locked --release
```

CI (`.github/workflows/ci.yml`) runs the format, lint, library test and driver test commands, and checks the `wgpu` build, on every pull request and on `main`. It does not run the live engine tests, so run those locally.

`.cargo/config.toml` links the C runtime into the program, so users need no Visual C++ runtime. `CARGO_ENCODED_RUSTFLAGS` and `RUSTFLAGS` replace the flags in that file, so any script that sets them must repeat `target-feature=+crt-static`.

`vendor/tiberius` is a patched copy of the SQL Server driver, used through `[patch.crates-io]`. That does not reach `cargo install dbfinch`, so `src/db/mssql.rs` must keep working with the original driver: it reconnects when a stop cannot be confirmed. Keep changes to the copy small, list them in `DBFINCH.md`, and test them with:

```powershell
cargo test --locked --manifest-path vendor/tiberius/Cargo.toml --lib tds::
```

The normal release binary is `target\release\dbfinch.exe`. The Credential Manager tests use the Windows vault and need an interactive Windows logon. Error `0x80070520` in those tests indicates the session has no usable logon for Credential Manager.

`cargo test --locked --test engines -- --nocapture` exercises live servers through `JBDB_TEST_MSSQL`, `JBDB_TEST_PG`, and `JBDB_TEST_MYSQL`. An unset variable makes the corresponding test return early, so check the output before reporting engine coverage. Set these URL variables only for disposable local fixtures. The tests create and drop the `jbdb_scratch` database on SQL Server and MySQL and the `jbdb_scratch` schema with `CASCADE` on PostgreSQL, and `jbdb_scratch_2` on the last two. SQL Server also gets `jbdb_scratch.dot`. PostgreSQL also gets `jbdb_scratch_3`. On MySQL they also create and drop the user `jbdb_scratch`, which has no password. Run one suite at a time against a given fixture. Start MySQL 9.5 with `--gtid-mode=OFF --enforce-gtid-consistency=OFF`, because the tests write to a MyISAM table in a transaction. Keep fixture URLs, credentials, real connection details, and query data out of commits and test logs.

## Where to work

| Area | Entry points |
| --- | --- |
| App startup, window, and UI state | `src/main.rs`, `src/ui/mod.rs`, `src/ui/app.rs`, `src/ui/window_place.rs` |
| Connections, settings, and migration | `src/ui/connections.rs`, `src/config.rs`, `src/secrets.rs` |
| Sessions, cancellation, and transactions | `src/worker.rs`, `src/db/mod.rs`, `src/db/{mssql,pg,mysql}.rs` |
| Statement selection, completion, and history | `src/sqltext.rs`, `src/ui/editor.rs`, `src/history.rs` |
| Find and replace | `src/find.rs`, `src/ui/find_bar.rs` |
| Opening and saving `.sql` files | `src/sqlfile.rs`, `src/ui/files.rs` |
| Schema browsing, results, and table edits | `src/ui/tree.rs`, `src/ui/grid.rs`, `src/result.rs`, `src/export.rs`, `src/csv_file.rs`, `src/editsql.rs` |
| Indexes, foreign keys and the jump to a row | `table_detail` in `src/db/`, `src/ui/tree.rs`, `open_table_where` in `src/ui/app.rs`, `tests/schema` |
| Procedures, functions and `CREATE` scripts | `list_routines` and `create_script` in `src/db/`, `src/db/script.rs` (tables of SQL Server and PostgreSQL), `src/ui/tree.rs`, `request_script` in `src/ui/app.rs`, `tests/schema` |
| Saving every row to a file | `CsvOut` in `src/csv_file.rs`, `export` in `src/db/`, `run_export` in `src/worker.rs`, `tests/exports` |
| Estimated query plans | `check_plan` in `src/guard.rs`, `explain` in `src/db/`, `src/plan.rs` (reads the answers), `run_explain` in `src/worker.rs`, `src/ui/plan.rs`, `tests/plans` |
| SQL Server driver | `vendor/tiberius`, changes listed in its `DBFINCH.md` |
| Updates | `src/update.rs`, `src/main.rs` (restart) |
| Theme and shared controls | `src/theme.rs`, `src/ui/widgets.rs`, `src/ui/titlebar.rs` |
| Logo and homepage | `assets/logo.svg`, `site/` |

- The worker owns database clients and serializes commands per session. Keep database work off the UI thread. Match results to their session and run IDs, and check transaction state after cancellation, timeouts, and reconnects. An interrupted write may have reached the server. Reconnecting must never replay it automatically. MySQL runs the rest of a script after its connection is closed, and it forgets a `KILL QUERY` that comes while a statement commits or sleeps. So `spawn_kill` in `src/db/mysql.rs` repeats it, and then ends the connection with `KILL CONNECTION`. Never report a run as stopped before one of them has worked.
- Keep the client read-only guard in `src/guard.rs` fail-closed, also for text that the tokenizer and the server split in different ways (`check_ends`, `check_code`, `check_readable`), and preserve the server-side read-only handling for PostgreSQL and MySQL. A `COMMIT` would end the transaction that it depends on, so `execute` there also sends only statements that start like a read (`check_starts`). PostgreSQL prepares each statement first, so a second one cannot ride along, but that finds nothing hidden inside one statement. MySQL gets the whole text at once, so `check_modes` refuses a backslash while `sql_mode` changes its meaning, also for exports and plans. On Prod, a run that nobody was asked about has `check_modes` set, so the session refuses such text and the app asks (`is_unsure`). Database permissions are the enforcement boundary. Keep table edits parameterized and scoped by primary key, with the existing affected-row checks. A cancel undoes the whole set, and one that comes after `COMMIT` was sent only ends the wait: then say that the edits may be saved (`save_edits` in `src/db/mod.rs`), never that nothing was changed.
- Keep row and byte budgets in the streaming path and keep the grid virtualized. Preserve NULL, empty text, and truncated previews as distinct states. SQL text ranges use UTF-8 byte offsets and egui editor cursors use character indices. Exercise non-ASCII text when changing editor or result handling.
- An export runs a query a second time, so `guard::check_export` must accept it first: one statement that only reads. Each engine undoes what the query may have changed, asks the server and not our own flag whether a transaction is open, and never ends the user's transaction. The file appears only after that cleanup. `tests/exports` checks this on live servers.
- Asking for a plan never runs the statement. Every engine asks the server whether a transaction is open and refuses if so, because a plan that fails can end it. SQL Server gets the text only after a check has shown that SHOWPLAN is on, and the connection is closed unless a check shows that it is off again. PostgreSQL and MySQL get it as a prepared statement, because the server prepares only one: with a simple query, the second statement of `EXPLAIN SELECT 1; DELETE …` runs. PostgreSQL always plans in a read-only transaction, because it calls some functions while it plans, and MySQL does so for queries. `check_plan` refuses what takes effect while the servers read or plan: `SET` options on SQL Server, and functions such as `GET_LOCK` on MySQL. MySQL also runs stored and loadable functions while it plans, and `ROLLBACK` does not undo all that they do, so `check_plan` lets only the names in `MYSQL_FUNCTIONS` and `MYSQL_WORDS` through. Do not look functions up instead: the server hides some from users who may run them. Two limits: a function inside a view is not found, so a write can run it, and a lock or variable that it sets stays even after a query; and a plan uses up a `SET TRANSACTION` that was meant for the next statement. `tests/plans` checks all this on live servers.
- MySQL queries and edits name a table without its database, so a table tab must be connected to the database that has the table (`show_table` in `src/ui/app.rs`). Otherwise an edit can reach a table of the same name. `tests/schema` checks this. Rows can be edited only if `shows_rows_of` in `src/export.rs` finds the table of the tab in the SQL, with its schema on SQL Server and PostgreSQL, and `may_move_names` in `src/guard.rs` found no `USE` or temporary table in what the tab ran in that session.
- A table script must make the same table. `src/db/script.rs` takes what it writes out of whole catalog rows, names every other value that is not NULL, 0, false or empty in a comment, and refuses a kind of table it cannot write. Handle a setting whose 0 or false is unusual before that. Do not hide a value from the comment unless it means nothing for the new table. `tests/schema/scripts.rs` makes tables again from their scripts and compares the catalog.
- Read catalog values only in ways that return an error (`read` in `src/db/`). A panic ends the app, and any catalog column can be NULL.
- Never write over a `.sql` file whose fingerprint is not the one DBFinch last read or wrote, unless the user chose to. Keep file work off the UI thread, and write through `csv_file::replace`, so the old file stays until the new one is complete.
- Store passwords in Windows Credential Manager. Keep legacy config and credential migration compatible and preserve existing destination data if both old and new settings are present.

- Installed copies trust only `PUBLIC_KEY` in `src/update.rs`. Changing it, the asset names, the `v1.2.3` tag format or the `dbfinch 1.2.3` signed comment cuts them off from updates. Never install a program whose signature has not been checked against its version.

## Desktop verification

Warn the user before using `scripts\drive.ps1`. It takes foreground focus and sends real keyboard and mouse input to the desktop. Run smoke tests with a disposable `DBFINCH_CONFIG_DIR` (or `-ConfigDir` for `drive.ps1`) and local fixtures. Keep screenshots free of private data. `scripts\measure.ps1` measures startup and idle resource use and can take a screenshot.

Prefer headless tests for automated verification. Temporary Windows desktops can fail to initialize DBFinch with error `0xc0000142`. Measure startup and idle resource use in a normal interactive Windows session and warn the user before launching DBFinch there.

## Homepage

`site/public` is a static page with no build step, served at https://dbfinch.risanb.com by an assets-only Cloudflare Worker (`site/cloudflare.config.ts`). From `site`, run `npm ci`, then `npm run check` for a dry run and `npm run deploy` to publish. If the `cf` profile can reach more than one account, put `CLOUDFLARE_ACCOUNT_ID` for the account that holds the domain in `site/.env`, which Git ignores. `demo.js` plays four scenes on a drawing of the app, so update its wording and colors when the app changes. `finch.js` holds the hand-drawn bird. Show invented data only, and keep the copy true for the latest release.

## Release checklist

1. Check the version, formatting, lint, library tests, and live engine tests. Check the release build in a clean Windows profile, including connection setup, browsing, run and cancel, read-only behavior, edits, and transaction controls. Test migration with disposable legacy settings when migration changes.
2. Review `cargo package --locked --list` for source, bundled assets and licenses, and accidental private files. For a crates.io release, verify with `cargo publish --locked --dry-run` before publishing.
3. Build public executables from the repository root with remapped user and checkout paths. Use a separate target directory so regular builds retain their normal paths.

   ```powershell
   & {
       $oldRustFlags = $env:CARGO_ENCODED_RUSTFLAGS
       $oldTargetDir = $env:CARGO_TARGET_DIR
       $userPath = $HOME
       $repoPath = (Get-Location).ProviderPath
       $rustFlags = @(
           '-Ctarget-feature=+crt-static'
           "--remap-path-prefix=$userPath=/user"
           "--remap-path-prefix=$($userPath.Replace('\', '/'))=/user"
           "--remap-path-prefix=$repoPath=/dbfinch"
           "--remap-path-prefix=$($repoPath.Replace('\', '/'))=/dbfinch"
       )

       try {
           $env:CARGO_ENCODED_RUSTFLAGS = $rustFlags -join [char]0x1F
           $env:CARGO_TARGET_DIR = 'target/distribution'
           cargo build --locked --release
           if ($LASTEXITCODE -ne 0) { throw 'Distribution build failed.' }
       } finally {
           $env:CARGO_ENCODED_RUSTFLAGS = $oldRustFlags
           $env:CARGO_TARGET_DIR = $oldTargetDir
       }
   }
   ```

4. Inspect `target\distribution\release\dbfinch.exe` for local paths and verify that exact binary in a clean Windows profile before attaching it to a release. Keep the tag, package version, and release notes aligned.
5. Sign that binary with `rsign` (`cargo install rsign2 --locked`). The secret key is the maintainer's: keep it outside the repository and never print it. The script fails if the key does not match the one in the app, or if the program needs the Visual C++ runtime.

   ```powershell
   .\scripts\sign.ps1 -Key "$HOME\.dbfinch-signing\dbfinch.key"
   ```

6. Publish `dbfinch.exe`, `dbfinch.exe.minisig` and `SHA256SUMS.txt` in one `gh release create v<version>` call. The latest release must always have all three, because installed copies read the signature file to learn about updates. Then update from the previous release with **Check now**.
