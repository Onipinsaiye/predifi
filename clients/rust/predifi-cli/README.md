# PrediFi market explorer

`predifi` is a read-only CLI for inspecting markets through the PrediFi API. It
only makes HTTP `GET` requests; it does not sign, build, or submit transactions
and does not accept wallet credentials.

Every command requires an explicit network. The built-in profiles are `local`
(`http://localhost:3000`) and `testnet` (`https://api.predifi.com`). Use
`--api-url` to point either profile at a different backend, such as a local
test API.

```text
predifi --network local [--format table|json] list [--status active] [--limit 20]
predifi --network testnet show <market-id>
predifi --network local history <market-id> [--limit 20] [--after <cursor>]
predifi --network testnet quote <market-id> --amount <units> [--outcome 0]
```

Install it from the repository root with
`cargo install --path clients/rust/predifi-cli`, or run it without installing
with:

```bash
cargo run --quiet --manifest-path clients/rust/predifi-cli/Cargo.toml -- \
  --network local list
```

`list`, `show`, `history`, and `quote` print readable tables by default. Pass
`--format json` for stable, pretty-printed JSON. History returns one bounded
cursor page; pass the returned `next_cursor` as `--after` to continue.

## Validation

The CLI tests use mocked API responses:

```bash
cargo test --manifest-path clients/rust/predifi-cli/Cargo.toml
```
