# Changes to tiberius

This is [tiberius](https://github.com/prisma/tiberius) 0.13.0 from [crates.io](https://crates.io/crates/tiberius/0.13.0), with a fix for `Client::cancel_query`. Remove this copy, and `[patch.crates-io]` in the main `Cargo.toml`, once a release of tiberius has the same fix.

## The problem

SQL Server can confirm a cancel in a message of its own, after the message that holds the cancelled rows. tiberius 0.13.0 stops at the end of the first message and returns an error. The confirmation stays unread, so every later request on that connection gets the previous reply.

It also starts reading in the wrong place if the result stream was dropped in the middle of a row.

## The fix

- `src/tds/stream/token.rs`: `flush_done_attention` reads on into the next message until it finds the confirmation. It still decodes everything on the way, because a transaction can begin or end there.
- `src/client/connection.rs`: `cancel_request` returns an error if the result stream was dropped in the middle of a token.
- Tests for both in `src/tds/stream/token.rs`.

## Packaging

- Left out: examples, integration tests, their dependencies, and the files under `docker`. A few certificate tests need those files and fail here.
- `Cargo.toml` allows unused code, because DBFinch turns off some features.
