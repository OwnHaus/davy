# Leaf certificates of real servers

The DER of the leaf certificate three public HTTPS servers sent in a
handshake on 2026-12-09, as `openssl s_client -connect HOST:443
-servername HOST` printed it, converted with `openssl x509 -outform der`.
Each holds its dates as UTCTime. `src/monitor/cert_tests.rs` reads them,
and `fuzz/seed` puts them in the corpus of `cert_validity`.

- `ecdsa-90-days.der`: a P-256 key signed with ECDSA and SHA-384, valid
  from 2026-12-07T18:53:16Z to 2027-03-07T18:53:15Z.
- `rsa-90-days.der`: an RSA 2048 key signed with RSA and SHA-256, valid
  from 2026-11-21T00:50:22Z to 2027-02-19T00:50:21Z.
- `rsa-198-days.der`: an RSA 2048 key signed with RSA and SHA-256, valid
  from 2026-10-13T00:27:12Z to 2027-04-29T23:27:12Z.

To capture one again, run the two commands above against any HTTPS server
and copy the file here. A certificate is public, as every client that
connects gets it.
