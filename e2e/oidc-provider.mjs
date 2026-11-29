// The identity provider of the sign-in step in e2e/run.sh, with Node alone:
// discovery, one RS256 key, an authorization endpoint that signs EMAIL in
// at once, and a token endpoint that checks the client, the code, the
// redirect URI and the PKCE verifier. It prints its issuer and serves
// until killed.
import { createHash, createSign, generateKeyPairSync, randomBytes } from "node:crypto";
import { createServer } from "node:http";

const [clientId, clientSecret, email] = process.argv.slice(2);
if (!email) throw new Error("usage: node oidc-provider.mjs CLIENT_ID CLIENT_SECRET EMAIL");
const { privateKey, publicKey } = generateKeyPairSync("rsa", { modulusLength: 2048 });
const key = { ...publicKey.export({ format: "jwk" }), kid: "e2e", alg: "RS256", use: "sig" };
const b64 = (data) => Buffer.from(data).toString("base64url");
/** Codes handed out and not yet redeemed, each with what it was asked with. */
const codes = new Map();
let issuer = "";

function idToken(nonce) {
  const now = Math.floor(Date.now() / 1000);
  const header = b64(JSON.stringify({ alg: "RS256", kid: "e2e", typ: "JWT" }));
  const claims = { iss: issuer, aud: clientId, sub: "e2e-subject", email, email_verified: true, nonce, iat: now, exp: now + 300 };
  const body = `${header}.${b64(JSON.stringify(claims))}`;
  return `${body}.${createSign("RSA-SHA256").update(body).sign(privateKey).toString("base64url")}`;
}

function send(res, status, body, headers = {}) {
  res.writeHead(status, { "content-type": "application/json", ...headers });
  res.end(body === undefined ? "" : JSON.stringify(body));
}

function authorize(url, res) {
  const q = url.searchParams;
  const asked = ["response_type", "client_id", "redirect_uri", "state", "nonce", "code_challenge"].every((k) => q.get(k));
  if (!asked || q.get("client_id") !== clientId || q.get("code_challenge_method") !== "S256") {
    return send(res, 400, { error: "invalid_request" });
  }
  const code = b64(randomBytes(16));
  codes.set(code, { redirect: q.get("redirect_uri"), nonce: q.get("nonce"), challenge: q.get("code_challenge") });
  const back = new URL(q.get("redirect_uri"));
  back.searchParams.set("code", code);
  back.searchParams.set("state", q.get("state"));
  send(res, 302, undefined, { location: back.href });
}

function token(req, form, res) {
  const basic = Buffer.from((req.headers.authorization ?? "").replace(/^Basic /, ""), "base64").toString();
  const asked = codes.get(form.get("code") ?? "");
  codes.delete(form.get("code") ?? "");
  const verifier = createHash("sha256").update(form.get("code_verifier") ?? "").digest("base64url");
  const fine =
    basic === `${encodeURIComponent(clientId)}:${encodeURIComponent(clientSecret)}` &&
    form.get("grant_type") === "authorization_code" &&
    asked &&
    asked.redirect === form.get("redirect_uri") &&
    asked.challenge === verifier;
  if (!fine) return send(res, 400, { error: "invalid_grant" });
  send(res, 200, { access_token: b64(randomBytes(16)), token_type: "Bearer", expires_in: 300, id_token: idToken(asked.nonce) });
}

const server = createServer((req, res) => {
  const url = new URL(req.url ?? "/", issuer);
  if (url.pathname === "/.well-known/openid-configuration") {
    return send(res, 200, {
      issuer,
      authorization_endpoint: `${issuer}/authorize`,
      token_endpoint: `${issuer}/token`,
      jwks_uri: `${issuer}/keys`,
      response_types_supported: ["code"],
      code_challenge_methods_supported: ["S256"],
      id_token_signing_alg_values_supported: ["RS256"],
      token_endpoint_auth_methods_supported: ["client_secret_basic"],
    });
  }
  if (url.pathname === "/keys") return send(res, 200, { keys: [key] });
  if (url.pathname === "/authorize") return authorize(url, res);
  if (url.pathname === "/token" && req.method === "POST") {
    let body = "";
    req.on("data", (chunk) => (body += chunk));
    req.on("end", () => token(req, new URLSearchParams(body), res));
    return;
  }
  send(res, 404, { error: "not_found" });
});
server.listen(0, "127.0.0.1", () => {
  issuer = `http://127.0.0.1:${server.address().port}`;
  console.log(issuer);
});
// e2e/run.sh stops it with SIGTERM when its step is done.
process.on("SIGTERM", () => process.exit(0));
