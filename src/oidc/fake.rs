//! An OpenID Connect provider inside the test process: discovery, a key set
//! that can rotate, and the authorize and token endpoints. It signs its
//! tokens with keys made at start, and a test can make it sign hostile ones.

use aws_lc_rs::{
    rand::SystemRandom,
    rsa::KeySize,
    signature::{
        ECDSA_P256_SHA256_FIXED_SIGNING, EcdsaKeyPair, KeyPair as _, RSA_PKCS1_SHA256, RsaKeyPair,
    },
};
use axum::{
    Router,
    extract::{RawQuery, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use base64::Engine as _;
use serde_json::{Map, Value, json};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

pub(crate) const CLIENT_ID: &str = "davy-test";
pub(crate) const CLIENT_SECRET: &str = "fake client secret";
pub(crate) const EMAIL: &str = "ana@example.com";

/// Which key signs the next token, and how.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Sign {
    /// RS256 with the RSA key of this index.
    Rsa(usize),
    /// ES256 with the P-256 key of this index.
    Ec(usize),
    /// `alg: none` and no signature.
    Unsigned,
    /// HS256 with the RSA key's public modulus as the HMAC secret.
    HmacWithRsa(usize),
}

pub(crate) struct Fake {
    pub issuer: String,
    pub state: Arc<Mutex<Provider>>,
}

pub(crate) struct Provider {
    issuer: String,
    rsa: Vec<(String, RsaKeyPair)>,
    ec: Vec<(String, EcdsaKeyPair)>,
    /// The `kid`s the key set lists.
    pub published: Vec<String>,
    pub sign: Sign,
    /// Replaces the `kid` of the next token.
    pub kid: Option<String>,
    /// Leaves the `kid` out of the next token.
    pub no_kid: bool,
    /// Merged into the next token's claims; `null` removes a claim.
    pub claims: Map<String, Value>,
    /// Claims each token holds as a literal `null`, set after the changes.
    pub nulls: Vec<&'static str>,
    /// Merged into the next token's claims after it is signed.
    pub after_signing: Map<String, Value>,
    /// Replaces the discovery document.
    pub document: Option<Value>,
    /// Padding added to the key set, to make it big.
    pub keys_padding: usize,
    /// How long the key set takes to answer.
    pub keys_delay: std::time::Duration,
    /// Told each time the key set is asked for, before it answers.
    pub keys_asked: Arc<tokio::sync::Notify>,
    pub key_fetches: usize,
    pub discovery_fetches: usize,
    pub token_requests: usize,
    /// How the last token request sent the client secret.
    pub last_auth: &'static str,
    /// Added to the provider's clock, in seconds.
    pub skew_s: i64,
    /// The `typ` of the next logout token's header; `null` leaves it out.
    pub logout_typ: Value,
    grants: HashMap<String, Grant>,
}

struct Grant {
    nonce: String,
    challenge: String,
    redirect_uri: String,
}

impl Fake {
    /// A provider on a free loopback port, with two RSA keys and two
    /// P-256 keys, of which the first of each is listed.
    pub(crate) async fn start() -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let issuer = format!("http://{}", listener.local_addr().unwrap());
        let state = Arc::new(Mutex::new(Provider {
            issuer: issuer.clone(),
            rsa: vec![
                (
                    "rsa-1".to_owned(),
                    RsaKeyPair::generate(KeySize::Rsa2048).unwrap(),
                ),
                (
                    "rsa-2".to_owned(),
                    RsaKeyPair::generate(KeySize::Rsa2048).unwrap(),
                ),
            ],
            ec: vec![
                (
                    "ec-1".to_owned(),
                    EcdsaKeyPair::generate(&ECDSA_P256_SHA256_FIXED_SIGNING).unwrap(),
                ),
                (
                    "ec-2".to_owned(),
                    EcdsaKeyPair::generate(&ECDSA_P256_SHA256_FIXED_SIGNING).unwrap(),
                ),
            ],
            published: vec!["rsa-1".to_owned(), "ec-1".to_owned()],
            sign: Sign::Rsa(0),
            kid: None,
            no_kid: false,
            claims: Map::new(),
            nulls: Vec::new(),
            after_signing: Map::new(),
            document: None,
            keys_padding: 0,
            keys_delay: std::time::Duration::ZERO,
            keys_asked: Arc::default(),
            key_fetches: 0,
            discovery_fetches: 0,
            token_requests: 0,
            last_auth: "",
            skew_s: 0,
            logout_typ: json!("logout+jwt"),
            grants: HashMap::new(),
        }));
        let app = Router::new()
            .route("/.well-known/openid-configuration", get(discovery))
            .route("/keys", get(keys))
            .route("/authorize", get(authorize))
            .route("/token", post(token))
            .with_state(state.clone());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Self { issuer, state }
    }

    pub(crate) fn with<T>(&self, f: impl FnOnce(&mut Provider) -> T) -> T {
        f(&mut self.state.lock().unwrap())
    }

    /// What the authorize endpoint does for the URL Davy sent the browser
    /// to: the code it would send back, and the `state`.
    pub(crate) fn grant(&self, authorize_url: &str) -> (String, String) {
        let url = url::Url::parse(authorize_url).unwrap();
        let q: HashMap<String, String> = url.query_pairs().into_owned().collect();
        self.with(|p| p.grant(&q)).unwrap()
    }
}

impl Provider {
    fn grant(&mut self, q: &HashMap<String, String>) -> Result<(String, String), String> {
        let get = |k: &str| q.get(k).cloned().ok_or(format!("no {k}"));
        if get("response_type")? != "code" || get("client_id")? != CLIENT_ID {
            return Err("wrong response_type or client_id".to_owned());
        }
        if get("code_challenge_method")? != "S256" || !get("scope")?.contains("openid") {
            return Err("no S256 or no openid scope".to_owned());
        }
        let code = crate::accounts::Secret::random().unwrap().encode();
        let grant = Grant {
            nonce: get("nonce")?,
            challenge: get("code_challenge")?,
            redirect_uri: get("redirect_uri")?,
        };
        self.grants.insert(code.clone(), grant);
        Ok((code, get("state")?))
    }

    pub(crate) fn document(&self) -> Value {
        self.document.clone().unwrap_or_else(|| {
            let i = &self.issuer;
            json!({
                "issuer": i,
                "authorization_endpoint": format!("{i}/authorize"),
                "token_endpoint": format!("{i}/token"),
                "jwks_uri": format!("{i}/keys"),
                "response_types_supported": ["code"],
                "code_challenge_methods_supported": ["S256"],
                "id_token_signing_alg_values_supported": ["RS256", "ES256"],
                "token_endpoint_auth_methods_supported": ["client_secret_basic"],
            })
        })
    }

    pub(crate) fn key_set(&self) -> Value {
        let b64 = |b: &[u8]| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(b);
        let mut keys: Vec<Value> = self
            .rsa
            .iter()
            .filter(|(kid, _)| self.published.contains(kid))
            .map(|(kid, k)| {
                let public = k.public_key();
                json!({
                    "kty": "RSA", "use": "sig", "alg": "RS256", "kid": kid,
                    "n": b64(public.modulus().big_endian_without_leading_zero()),
                    "e": b64(public.exponent().big_endian_without_leading_zero()),
                })
            })
            .collect();
        for (kid, ec) in self
            .ec
            .iter()
            .filter(|(kid, _)| self.published.contains(kid))
        {
            let point = ec.public_key().as_ref();
            keys.push(json!({
                "kty": "EC", "crv": "P-256", "alg": "ES256", "kid": kid,
                "x": b64(&point[1..33]), "y": b64(&point[33..65]),
            }));
        }
        json!({ "keys": keys, "padding": "x".repeat(self.keys_padding) })
    }

    /// A token for `grant`, signed as [`Provider::sign`] says.
    pub(crate) fn token(&self, nonce: &str) -> String {
        let now = crate::time::now_ms() / 1000 + self.skew_s;
        let mut claims: Map<String, Value> = json!({
            "iss": self.issuer, "sub": "subject-1", "aud": CLIENT_ID,
            "exp": now + 300, "iat": now, "nonce": nonce,
            "email": EMAIL, "email_verified": true,
        })
        .as_object()
        .unwrap()
        .clone();
        merge(&mut claims, &self.claims);
        self.set_nulls(&mut claims);
        let signed = self.signed(&Value::Object(claims.clone()), &json!("JWT"));
        if self.after_signing.is_empty() {
            return signed;
        }
        merge(&mut claims, &self.after_signing);
        let (header, rest) = signed.split_once('.').unwrap();
        let (_, signature) = rest.split_once('.').unwrap();
        let b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD;
        let payload = b64.encode(Value::Object(claims).to_string());
        format!("{header}.{payload}.{signature}")
    }

    /// A logout token for `subject-1`, as Back-Channel Logout 1.0 section
    /// 2.4 has it, with a new `jti`, changed by `changes` where `null`
    /// removes a claim, and signed as [`Provider::sign`] says.
    pub(crate) fn logout_token(&self, changes: &Value) -> String {
        let now = crate::time::now_ms() / 1000 + self.skew_s;
        let jti = crate::text::hex(&crate::accounts::Secret::random().unwrap().hash()[..16]);
        let mut claims: Map<String, Value> = json!({
            "iss": self.issuer, "aud": CLIENT_ID, "iat": now, "exp": now + 120,
            "jti": jti, "sub": "subject-1",
            "events": { "http://schemas.openid.net/event/backchannel-logout": {} },
        })
        .as_object()
        .unwrap()
        .clone();
        merge(&mut claims, changes.as_object().unwrap());
        self.set_nulls(&mut claims);
        self.signed(&Value::Object(claims), &self.logout_typ)
    }

    fn set_nulls(&self, claims: &mut Map<String, Value>) {
        for name in &self.nulls {
            claims.insert((*name).to_owned(), Value::Null);
        }
    }

    fn signed(&self, claims: &Value, typ: &Value) -> String {
        let b64 = |b: &[u8]| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(b);
        let (alg, kid) = match self.sign {
            Sign::Rsa(i) => ("RS256", Some(self.rsa[i].0.clone())),
            Sign::Ec(i) => ("ES256", Some(self.ec[i].0.clone())),
            Sign::Unsigned => ("none", None),
            Sign::HmacWithRsa(i) => ("HS256", Some(self.rsa[i].0.clone())),
        };
        let kid = if self.no_kid {
            None
        } else {
            self.kid.clone().or(kid)
        };
        let mut header = json!({ "alg": alg });
        if !typ.is_null() {
            header["typ"] = typ.clone();
        }
        if let Some(kid) = kid {
            header["kid"] = json!(kid);
        }
        let message = format!(
            "{}.{}",
            b64(header.to_string().as_bytes()),
            b64(claims.to_string().as_bytes())
        );
        let rng = SystemRandom::new();
        let signature = match self.sign {
            Sign::Rsa(i) => {
                let key = &self.rsa[i].1;
                let mut sig = vec![0; key.public_modulus_len()];
                key.sign(&RSA_PKCS1_SHA256, &rng, message.as_bytes(), &mut sig)
                    .unwrap();
                sig
            }
            Sign::Ec(i) => self.ec[i]
                .1
                .sign(&rng, message.as_bytes())
                .unwrap()
                .as_ref()
                .to_vec(),
            Sign::Unsigned => Vec::new(),
            Sign::HmacWithRsa(i) => {
                use hmac::{KeyInit as _, Mac as _};
                let public = self.rsa[i].1.public_key();
                let secret = public.modulus().big_endian_without_leading_zero();
                let mut mac = hmac::Hmac::<sha2::Sha256>::new_from_slice(secret).unwrap();
                mac.update(message.as_bytes());
                mac.finalize().into_bytes().to_vec()
            }
        };
        format!("{message}.{}", b64(&signature))
    }

    /// What the token endpoint answers to `form` with `auth`, the
    /// `Authorization` header.
    fn redeem(
        &mut self,
        form: &HashMap<String, String>,
        auth: Option<&str>,
    ) -> Result<String, String> {
        self.token_requests += 1;
        let get = |k: &str| form.get(k).cloned().ok_or(format!("no {k}"));
        let in_form = form.get("client_id").map(String::as_str) == Some(CLIENT_ID)
            && form.get("client_secret").map(String::as_str) == Some(CLIENT_SECRET);
        self.last_auth = match (auth == Some(basic().as_str()), in_form) {
            (true, false) => "basic",
            (false, true) => "post",
            _ => return Err("invalid_client".to_owned()),
        };
        if get("grant_type")? != "authorization_code" {
            return Err("unsupported_grant_type".to_owned());
        }
        // A code works once.
        let grant = self.grants.remove(&get("code")?).ok_or("invalid_grant")?;
        if grant.redirect_uri != get("redirect_uri")?
            || super::challenge(&get("code_verifier")?) != grant.challenge
        {
            return Err("invalid_grant".to_owned());
        }
        Ok(self.token(&grant.nonce))
    }
}

/// Puts `changes` into `claims`, where `null` removes a claim.
fn merge(claims: &mut Map<String, Value>, changes: &Map<String, Value>) {
    for (k, v) in changes {
        if v.is_null() {
            claims.remove(k);
        } else {
            claims.insert(k.clone(), v.clone());
        }
    }
}

/// Basic credentials as RFC 6749 2.3.1 has them: each part form-encoded.
fn basic() -> String {
    let enc = |s: &str| url::form_urlencoded::byte_serialize(s.as_bytes()).collect::<String>();
    let pair = format!("{}:{}", enc(CLIENT_ID), enc(CLIENT_SECRET));
    format!(
        "Basic {}",
        base64::engine::general_purpose::STANDARD.encode(pair)
    )
}

type Shared = State<Arc<Mutex<Provider>>>;

fn json_answer(status: StatusCode, v: &Value) -> Response {
    (
        status,
        [(header::CONTENT_TYPE, "application/json")],
        v.to_string(),
    )
        .into_response()
}

async fn discovery(State(p): Shared) -> Response {
    let mut p = p.lock().unwrap();
    p.discovery_fetches += 1;
    json_answer(StatusCode::OK, &p.document())
}

async fn keys(State(p): Shared) -> Response {
    let (delay, set) = {
        let mut p = p.lock().unwrap();
        p.key_fetches += 1;
        p.keys_asked.notify_one();
        (p.keys_delay, p.key_set())
    };
    tokio::time::sleep(delay).await;
    json_answer(StatusCode::OK, &set)
}

async fn authorize(State(p): Shared, RawQuery(q): RawQuery) -> Response {
    let q: HashMap<String, String> = url::form_urlencoded::parse(q.unwrap_or_default().as_bytes())
        .into_owned()
        .collect();
    let granted = p.lock().unwrap().grant(&q);
    match granted {
        Ok((code, state)) => {
            let mut to = url::Url::parse(&q["redirect_uri"]).unwrap();
            to.query_pairs_mut()
                .append_pair("code", &code)
                .append_pair("state", &state);
            (StatusCode::SEE_OTHER, [(header::LOCATION, to.to_string())]).into_response()
        }
        Err(e) => (StatusCode::BAD_REQUEST, e).into_response(),
    }
}

async fn token(State(p): Shared, headers: HeaderMap, body: String) -> Response {
    let form: HashMap<String, String> = url::form_urlencoded::parse(body.as_bytes())
        .into_owned()
        .collect();
    let auth = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok());
    let answer = p.lock().unwrap().redeem(&form, auth);
    match answer {
        Ok(id_token) => json_answer(
            StatusCode::OK,
            &json!({
                "access_token": "fake-access-token", "token_type": "Bearer", "id_token": id_token,
            }),
        ),
        Err(error) => json_answer(StatusCode::BAD_REQUEST, &json!({ "error": error })),
    }
}
