# scryer-plugin-pdk

Guest runtime bindings for **Scryer** WebAssembly plugins.

This crate is the guest half of Scryer's plugin invocation protocols. Every
plugin runs as a WebAssembly **component**, built for `wasm32-wasip2`: indexers
use typed host capabilities for single-attempt HTTP, time, configuration, state,
and logging, and the other families exchange the same JSON command envelope over
one `scryer:host/services@1.0.0` door.

It serves **Scryer's plugin contract** — it is deliberately *not* a
general-purpose plugin framework. The API promise is "what Scryer's host
provides". Wire types are *not* owned here: the protocol/descriptor/schema types
remain the single source of truth in [`scryer-plugin-sdk`], which this crate
depends on and re-exports.

## What it provides

- Family component entry macros (subtitles, download clients, notifications,
  lists). Each supplies the component's `describe` and `process` exports,
  installs the `scryer:host/services@1.0.0` transport and the stderr log sink,
  and dispatches the JSON command envelope to the plugin's handler.
- Entry macros for indexers and archive extractors, and async component
  bindings. Indexers own their upstream pacing, quotas, retries, pagination, and
  fanout.
- The `payload` feature, off by default: files that stay on the host, and the
  entry macros of the contracts that have them. Those are the only macros for
  indexers, download clients, lists and archive extractors, and they need
  `scryer-plugin-sdk` 3.24 or newer in the plugin.
- A panic hook that reports to stderr (guests build `panic = "abort"`, so the
  process then aborts / the host observes a trap).
- Re-exports of command wire-protocol types from `scryer-plugin-sdk`, plus the
  complete SDK under `scryer_plugin_pdk::sdk` for descriptor construction.

Protocol-level faults (a malformed request, an unserializable response) surface
as the world's `invocation-error`. Operational outcomes are reported **in-band**
through the protocol response, never as an invocation failure.

For download clients, `ListQueue` is the live state snapshot and may include
`failed` or `error` items so the host can trigger failure handling.
`ListHistory` is the completed-download shape used for imports. The first-party
bridge merges failed/error entries from the history function into `ListQueue`,
with terminal history data taking precedence when the same client item is
present in both sources.

## Usage

A plugin generates its family world from the canonical versioned contracts in
`pdk/scryer-plugin-pdk/wit/` and hands the entry macro a descriptor factory and
a command handler. For a first-party plugin under `notifications/<plugin>/`:

```ignore
wit_bindgen::generate!({
    world: "scryer:notification/notification@1.0.0",
    path: [
        "../../pdk/scryer-plugin-pdk/wit/host-v1.0.0",
        "../../pdk/scryer-plugin-pdk/wit/notification-v1.0.0",
    ],
    generate_all,
});

scryer_plugin_pdk::scryer_notification_component_main!(
    descriptor = build_descriptor,
    handler = handle_notification_command,
);
```

## Building guest artifacts

### Components

Every family builds a `cdylib` for `wasm32-wasip2` with `panic = "abort"`. The
entry macro supplies the world's exports; there is no `main`.

Scryer's host supports baseline Wasm plus SIMD and relaxed SIMD. The catalog
`feature_sets` metadata in each plugin's `[package.metadata.scryer]` selects a
matching flavor per host, and its optional `runtimes` list names the WASI
targets to build, `["wasm32-wasip2"]` when absent. Build each flavor with the
target/`RUSTFLAGS` below; the slugs mirror `required_features`:

| Flavor | `required_features` | Build |
|---|---|---|
| baseline | `[]` | `cargo build --profile plugin-release --target wasm32-wasip2` |
| simd | `["simd128"]` | baseline + `RUSTFLAGS="-C target-feature=+simd128"` |
| relaxed-simd | `["simd128","relaxed-simd"]` | baseline + `RUSTFLAGS="-C target-feature=+simd128,+relaxed-simd"` |

Threads and exception handling are not supported by Scryer's plugin host. Do
not publish plugin flavors that require either feature.

### Indexer components

An indexer is a `cdylib` using one of two entry macros of the `payload` feature:

| Macro | Contract | Search rows |
|---|---|---|
| `scryer_indexer_v1_3_component_main!` | `scryer:indexer@1.3.0` | Leave the plugin one by one as typed records, ahead of the reply or strategy event they belong to |
| `scryer_indexer_v1_2_component_main!` | `scryer:indexer@1.2.0` | The `results` list in the JSON of the reply or strategy event |

Both contracts need Scryer 0.24.1 or newer. Use 1.3 for a new indexer: a search
then holds no JSON document of its rows, in the plugin or in Scryer.

The 1.3 macro takes the search handler in one of two forms:

| Argument | Handler | Rows |
|---|---|---|
| `search_rows = path` | `async fn(PluginSearchRequest, &mut RowSink) -> FnResult<PluginSearchResponse>` | Pushed with `rows.push(row).await?` as soon as each is made; the plugin never holds the whole list |
| `search = path` | `async fn(PluginSearchRequest) -> FnResult<PluginSearchResponse>`, as on 1.2 | Returned in `results` |

A plugin's memory never shrinks while it is loaded, so prefer `search_rows`.
`push` fails when the host has stopped reading; return that error. Rows pushed
before a `PartialResults` error are the partial results. Before any other error
Scryer discards them. When the strategies of a search plan run at the same time,
one of them streams while the rows of the others wait in the plugin.
`RowSink::collecting()` keeps the rows, for tests; `collect_rows` runs a handler
with one and puts the rows back in its response or partial results.

### Archive extractor components

An archive extractor is a `cdylib` using one of two entry macros of the
`payload` feature:

| Macro | Contract | `process` |
|---|---|---|
| `scryer_archive_v1_3_component_main!` | `scryer:archive@1.3.0` | An `async` function: the extractor can use its files on WASI Preview 2 and Preview 3 |
| `scryer_archive_v1_2_component_main!` | `scryer:archive@1.2.0` | A plain function: the extractor can use its files on WASI Preview 2 only |

Both take the same handler, a plain function from `ArchivePluginProcessRequest`
to `ArchivePluginProcessResponse`. It may block while it reads and writes.

### Packaging

The descriptor is exported directly by the component. Package components with
`wasm-tools strip` followed by `wasm-tools validate`. The packaging tool then
embeds the descriptor and performs its normal compression and signing steps.

## Versioning

Releases are `0.x` and semver-honest. The API promise is "what Scryer's host
provides", nothing broader. Publication to crates.io is owner-triggered.

[`scryer-plugin-sdk`]: https://crates.io/crates/scryer-plugin-sdk
