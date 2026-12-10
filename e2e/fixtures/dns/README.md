# Replies of a real resolver

The bytes 9.9.9.9 sent back over UDP on 2026-12-10 to one query each, in
the form a DNS check writes it (`Query::to_bytes` in
`src/monitor/dns_message.rs`): the RD bit, one question of class `IN`,
and an EDNS0 record offering 1,232 bytes, with the DO bit only for
`a-dnssec.bin`. `src/monitor/dns_message_tests.rs` reads them with the
ID of each, and `fuzz/seed` puts them in the corpus of `dns_message`.

| File | ID | Question | What it holds |
|---|---|---|---|
| `a.bin` | `0x6678` | `example.com A` | two A records |
| `aaaa.bin` | `0x5d1d` | `example.com AAAA` | two AAAA records |
| `cname.bin` | `0x9aca` | `www.github.com CNAME` | one CNAME record |
| `a-via-cname.bin` | `0xf623` | `www.github.com A` | a CNAME record and the A record of its target |
| `mx.bin` | `0x0f92` | `ietf.org MX` | one MX record |
| `mx-null.bin` | `0xff6c` | `example.com MX` | a null MX, `0 .` (RFC 7505) |
| `ns.bin` | `0xb1c4` | `example.com NS` | two NS records, one through two compression pointers |
| `txt.bin` | `0xf806` | `example.com TXT` | two TXT records of one string each |
| `txt-split.bin` | `0x9bea` | `google._domainkey.github.com TXT` | a DKIM key in one TXT record of two strings |
| `a-dnssec.bin` | `0xfcd3` | `example.com A` | two A records and their RRSIG, and an OPT record |
| `nodata.bin` | `0x489b` | `no-such-name.example.com A` | `NOERROR` with no record, the zone's SOA in the authority section |
| `nxdomain.bin` | `0xc2b7` | `no-such-name.iana.org A` | `NXDOMAIN`, the zone's SOA in the authority section |

To capture one again, run this Python 3 program with the resolver, the
ID, the name, the type code (1 A, 2 NS, 5 CNAME, 15 MX, 16 TXT, 28 AAAA),
the file, and `do` for the DO bit. It writes the bytes `Query::to_bytes`
writes, sends them from a socket connected to the resolver, so only a
datagram from its address and port comes back, and keeps the first reply
with the same ID. A file captured again changes the expected records in
`src/monitor/dns_message_tests.rs` and its row here.

```sh
python3 - 9.9.9.9 0x6678 example.com 1 e2e/fixtures/dns/a.bin <<'EOF'
import socket, struct, sys
resolver, qid, name, qtype, out = sys.argv[1:6]
dnssec = sys.argv[6:] == ["do"]
labels = b"".join(bytes([len(l)]) + l.encode() for l in name.split("."))
query = (struct.pack(">6H", int(qid, 16), 0x0100, 1, 0, 0, 1) + labels + b"\0"
         + struct.pack(">2H", int(qtype), 1)
         + b"\0" + struct.pack(">5H", 41, 1232, 0, 0x8000 if dnssec else 0, 0))
s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
s.settimeout(5)
s.connect((resolver, 53))
s.send(query)
while (reply := s.recv(65535))[:2] != query[:2]:
    pass
open(out, "wb").write(reply)
EOF
```
