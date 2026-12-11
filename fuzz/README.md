# Fuzzing

One `cargo fuzz` target per parser that reads untrusted bytes, as `SECURITY.md` lists them.

| Target | What it feeds |
|---|---|
| `envelope` | `Envelope::parse`, then each item as an event and its grouping |
| `event` | `ErrorEvent::parse` on JSON, then its grouping |
| `sentry_log` | the Sentry `log` item |
| `sentry_spans` | the Sentry `transaction` and `span` items, the span v2 container among them, held to the span budget |
| `check_in` | the Sentry `check_in` item and its schedule, stored and read back, and bytes as a crontab |
| `logtail_json` | Logtail JSON and NDJSON bodies |
| `logtail_msgpack` | Logtail msgpack bodies |
| `otlp_protobuf`, `otlp_json` | OTLP log export requests |
| `otlp_spans` | OTLP trace export requests in protobuf and JSON, held to the span budget |
| `artifact_bundle` | the zip `sentry-cli` uploads, with a 1 MiB unpack limit |
| `sourcemap` | a source map, a minified file and a frame position, through symbolication |
| `cold_file` | a cold log file ("Cold tier" in `docs/design.md`): footer, blocks and a query over them |
| `cold_stub` | the stub of a cold file in the object store ("Object storage" in `docs/design.md`), checksummed or not, and the footer it holds |
| `span_cold` | a cold span file ("Traces" in `docs/design.md`): footer and blooms, each block's columns alone and whole, and a trace looked up through the blooms |
| `cert_validity` | the DER of a server's certificate, for the dates an HTTP check stores ("TLS certificate expiry" in `docs/design.md`) |
| `dns_message` | the reply to a DNS check's query, read into records of printable ASCII ("DNS checks" in `docs/design.md`) |
| `rdap_domain` | a registry's RDAP answer for a domain and the IANA bootstrap file, read into a date and an https URL, with every failure in Davy's own words ("Domain expiry" in `docs/design.md`) |

`fuzz/seed` fills `fuzz/corpus/` from the requests, certificates, DNS replies and RDAP answers in `e2e/fixtures`, and for the span targets adds inputs built up to 1 MiB: Collector batches of hundreds of Kubernetes resources, spans of long arrays, and a transaction and a container past the room they are charged, so the checks on the span budget see input larger than its fixed MiB.

## Running

`fuzz/run SECONDS [TARGET...]` runs the targets at once, all of them when none is named. It needs nightly and `cargo-fuzz`. `fuzz/docker` takes the same arguments and runs it in `rust:bookworm`, so it works on macOS without either. `FUZZ_CPUS` caps the cores the container takes (default 6). On macOS `fuzz/run` builds without a sanitizer (`-s none`), because AddressSanitizer hangs as a target starts there; the targets still find panics and their own checks, and `fuzz/docker` runs with AddressSanitizer. `otlp_spans` and `sentry_spans` run with `-max_len=1048576`, so libFuzzer grows inputs up to 1 MiB and not only to its default of 4,096 bytes. A run before a release takes 3600 seconds per target. CI runs `fuzz/run 300` every night (`.github/workflows/fuzz.yml`).

## A crash

libFuzzer writes the input to `fuzz/artifacts/TARGET/`. The fix comes with a unit test that feeds that input to the parser and fails without the fix, and the input goes into the test or into `e2e/fixtures` when it is a whole request.
