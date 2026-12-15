// A self-signed P-256 certificate for 127.0.0.1, made with Node's crypto
// alone, so the suite needs no openssl. Node signs but writes no
// certificate, so this writes the DER of RFC 5280 itself: a version 3
// certificate with a random serial, the same name as issuer and subject,
// and the IP address as its subjectAltName.
import { X509Certificate, generateKeyPairSync, randomBytes, sign } from 'node:crypto'

const length = n => n < 0x80 ? Buffer.from([n]) : n < 0x100 ? Buffer.from([0x81, n]) : Buffer.from([0x82, n >> 8, n & 0xff])
const tlv = (tag, ...parts) => {
  const body = Buffer.concat(parts)
  return Buffer.concat([Buffer.from([tag]), length(body.length), body])
}
const seq = (...parts) => tlv(0x30, ...parts)
const ECDSA_SHA256 = Buffer.from('06082a8648ce3d040302', 'hex')
const COMMON_NAME = Buffer.from('0603550403', 'hex')
const SUBJECT_ALT_NAME = Buffer.from('0603551d11', 'hex')
// UTCTime, as RFC 5280 asks for dates before 2050.
const time = date => tlv(0x17, Buffer.from(date.toISOString().replace(/[-:T]|\.\d+/g, '').slice(2)))

/** The key and certificate, as PEM, valid from a day ago for `days`. */
export function selfSigned(days) {
  const { privateKey, publicKey } = generateKeyPairSync('ec', { namedCurve: 'P-256' })
  const name = seq(tlv(0x31, seq(COMMON_NAME, tlv(0x0c, Buffer.from('127.0.0.1')))))
  const serial = randomBytes(16)
  serial[0] = (serial[0] & 0x7f) | 0x01
  const from = new Date(Date.now() - 86_400_000)
  const tbs = seq(
    tlv(0xa0, tlv(0x02, Buffer.from([2]))),
    tlv(0x02, serial),
    seq(ECDSA_SHA256),
    name,
    seq(time(from), time(new Date(from.getTime() + days * 86_400_000))),
    name,
    publicKey.export({ type: 'spki', format: 'der' }),
    tlv(0xa3, seq(seq(SUBJECT_ALT_NAME, tlv(0x04, seq(tlv(0x87, Buffer.from([127, 0, 0, 1]))))))),
  )
  const der = seq(tbs, seq(ECDSA_SHA256), tlv(0x03, Buffer.from([0]), sign('sha256', tbs, privateKey)))
  const cert = `-----BEGIN CERTIFICATE-----\n${der.toString('base64').match(/.{1,64}/g).join('\n')}\n-----END CERTIFICATE-----\n`
  // Parsing it back and checking its signature fails here, not later as
  // a TLS error that looks like the check's.
  if (!new X509Certificate(cert).verify(publicKey)) throw new Error('the self-signed certificate does not verify')
  return { key: privateKey.export({ type: 'pkcs8', format: 'pem' }), cert }
}
