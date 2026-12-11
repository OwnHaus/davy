# Answers of real RDAP services

What the IANA bootstrap file and five registries' RDAP services sent back
on 2026-12-11 between 08:44 and 08:45 UTC, fetched once with curl and
`Accept: application/rdap+json`. The answers are the bodies as sent, byte
for byte. `src/monitor/rdap_tests.rs` reads them, and `fuzz/seed` puts
them in the corpus of `rdap_domain`. No test asks a registry anything.

| File | URL | Status | What it holds |
|---|---|---|---|
| `bootstrap.json` | `https://data.iana.org/rdap/dns.json` | 200 | the bootstrap file of 2026-12-02T20:00:03Z, cut to 9 of its 594 services (see below) |
| `example.com.json` | `https://rdap.verisign.com/com/v1/domain/example.com` | 200 | a thin registry: `ldhName` `EXAMPLE.COM`, `expiration` 2027-08-13T04:00:00Z |
| `iana.org.json` | `https://rdap.publicinterestregistry.org/rdap/domain/iana.org` | 200 | a thick registry with contacts, `expiration` 2027-12-08T17:00:53Z and other events with milliseconds |
| `bbc.co.uk.json` | `https://rdap.nominet.uk/uk/domain/bbc.co.uk` | 200 | a ccTLD registry below the second level, `expiration` 2034-12-13T03:49:48Z |
| `sidn.nl.json` | `https://rdap.sidn.nl/domain/sidn.nl` | 200 | a ccTLD registry that sends no `expiration` event |
| `not-found.com.json` | `https://rdap.verisign.com/com/v1/domain/no-such-name-q7x2k9z4.com` | 404 | an empty body |
| `not-found.co.uk.json` | `https://rdap.nominet.uk/uk/domain/no-such-name-q7x2k9z4.co.uk` | 404 | the registry's own error object |

The bootstrap file keeps its `description` and `publication` and these
services, in the order IANA lists them: `kg` and `mg`, the only two of
594 with no https URL; Google's, which holds `dev`; `fr`; `uk`; Public
Interest Registry's, which holds `org`; `nl`; `com`; and `net`. The cut
was made with Python's `json` module, so it is indented and its URLs are
as IANA wrote them.

To capture an answer again:

```sh
curl -sS -D headers -o answer.json -H 'Accept: application/rdap+json' \
  https://rdap.verisign.com/com/v1/domain/example.com
```

A file captured again changes the expected date in
`src/monitor/rdap_tests.rs` and its row here.
