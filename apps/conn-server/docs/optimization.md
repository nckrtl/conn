# Server optimization measurements

## Baseline

Measured on Beast (x86_64 Linux, Rust 1.99.1), source revision
`03a5422c99`. The [benchmark instructions](../tools/bench/README.md)
describe the workload and measurement boundaries. All memory figures here
exclude the replay child. Release builds use musl unless otherwise stated.

| Metric | Initial observation |
| --- | ---: |
| Clean four-job release build | 277.47 s |
| Stripped release executable | 36,669,720 bytes |
| Cold process start, ten fresh states, median (range) | 102.13 ms (44.63–138.32) |
| Idle RSS / Pss_Anon at one second, ten starts, medians | 25,512 / 4,576 KiB |
| After pairing, ten recorded turns and 600 measured RPCs, RSS / Pss_Anon | 34.0 / 10.8 MiB |
| After 120 s idle with subscriptions open, RSS / Pss_Anon | 34.1 / 10.9 MiB |
| Peak live heap, GNU release under DHAT, same turns and RPCs | 8,897,751 bytes |
| Allocation count, same DHAT run | 1,593,386 |
| Physical Rust lines, all 20 crates | 380,242 |

The first RPC measurements used 120 requests per method. Two runs show
the observed variation. The second ran during profiling and compilation.
The host was shared during the build and startup samples. These observations
cannot establish a small relative change in latency or build time.

| Operation | First p50 / p99 (ms) | Second p50 / p99 (ms) |
| --- | ---: | ---: |
| terminal.write | 0.162 / 0.257 | 0.167 / 4.100 |
| server.reportClientActivity | 0.112 / 0.167 | 0.137 / 2.186 |
| orchestration.dispatchCommand (visit) | 1.345 / 3.508 | 1.781 / 21.960 |
| review.getDiffPreview | 12.120 / 24.346 | 17.444 / 68.577 |
| vcs.listRefs | 8.937 / 15.358 | 13.702 / 67.818 |
| Visit sent through delivery on both subscribed streams | 42.619 / 44.077 | 43.836 / 63.873 |

### Rust lines by crate

| Crate | Lines |
| --- | ---: |
| conn-contract | 31555 |
| conn-devices | 8532 |
| conn-engine | 68275 |
| conn-features | 13064 |
| conn-files | 9461 |
| conn-gateway-api | 11148 |
| conn-mcp | 29561 |
| conn-preview | 8467 |
| conn-provider | 1888 |
| conn-provider-acp | 27714 |
| conn-provider-claude | 26040 |
| conn-provider-codex | 21943 |
| conn-provider-support | 5469 |
| conn-server | 70176 |
| conn-source-control | 21909 |
| conn-source-control-core | 1643 |
| conn-support | 3309 |
| conn-terminal | 4429 |
| conn-vcs | 15181 |
| conn-wire | 478 |
