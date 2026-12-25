# Changes to tiberius

This is [tiberius](https://github.com/prisma/tiberius) 0.13.0 from [crates.io](https://crates.io/crates/tiberius/0.13.0), with fixes for `Client::cancel_query` and for `money`. Remove this copy, and `[patch.crates-io]` in the main `Cargo.toml`, once a release of tiberius has the same fixes.

## Cancelling a query

SQL Server can confirm a cancel in a message of its own, after the message that holds the cancelled rows. tiberius 0.13.0 stops at the end of the first message and returns an error. The confirmation stays unread, so every later request on that connection gets the previous reply.

It also starts reading in the wrong place if the result stream was dropped in the middle of a row.

The fix:

- `src/tds/stream/token.rs`: `flush_done_attention` reads on into the next message until it finds the confirmation. It still decodes everything on the way, because a transaction can begin or end there.
- `src/client/connection.rs`: `cancel_request` returns an error if the result stream was dropped in the middle of a token.
- `src/tds/stream/query.rs`: the new `QueryStream::finish_token` reads to the end of a token that has partly arrived, so that a cancel can follow right away. The connection and the stream share the `mid_token` flag for this.
- `src/tds/stream/query.rs` and `src/client/connection.rs`: after the new `QueryStream::cancel_while_waiting`, the connection sends the cancel before it waits for the rest of a token. The server holds back the end of a row while it looks for the next one, so waiting first could take as long as the query. If the server cuts the token off instead, `cancel_request` goes on with the next message.
- `src/client.rs`: `query` and `simple_query` return as soon as the request is sent, not at the first result. Errors come from the stream instead. Without this, a batch that has not returned any columns yet could not call `finish_token`.
- Tests in `src/tds/stream/token.rs`.

## Exact `money`

tiberius 0.13.0 reads `money` and `smallmoney` as `f64`, which cannot hold all 19 digits: `922337203685477.5807` becomes `922337203685477.6`. `src/tds/codec/column_data/money.rs` now returns `ColumnData::Numeric` with a scale of 4. The tests that expected `ColumnData::F64` are updated.

## Packaging

- Left out: examples, integration tests, their dependencies, and the files under `docker`. A few certificate tests need those files and fail here.
- `Cargo.toml` allows unused code, because DBFinch turns off some features.
