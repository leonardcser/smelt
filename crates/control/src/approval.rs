//! The owner knows only the approver's Ed25519 public key. A signature grants
//! one choice on one pending request of one session, exactly as the approver
//! saw it: nothing between them can swap what the request does.
use crate::Request;
use ring::digest::{digest, SHA256};
use ring::signature::{Ed25519KeyPair, KeyPair, UnparsedPublicKey, ED25519};
use serde_json::Value;
use std::collections::BTreeMap;

pub fn encode(bytes: &[u8]) -> String {
    use std::fmt::Write;
    let mut out = String::with_capacity(2 * bytes.len());
    for byte in bytes {
        write!(out, "{byte:02x}").unwrap();
    }
    out
}

pub fn decode<const N: usize>(hex: &str) -> Result<[u8; N], String> {
    let mut bytes = [0; N];
    if hex.len() != N * 2 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(format!("expected {N} bytes in hexadecimal"));
    }
    for (value, pair) in bytes.iter_mut().zip(hex.as_bytes().chunks_exact(2)) {
        *value = u8::from_str_radix(std::str::from_utf8(pair).unwrap(), 16).unwrap();
    }
    Ok(bytes)
}

fn key(seed: &str) -> Result<Ed25519KeyPair, String> {
    Ed25519KeyPair::from_seed_unchecked(&decode::<32>(seed.trim())?)
        .map_err(|_| "invalid signing seed".into())
}

pub fn public_key(seed: &str) -> Result<String, String> {
    Ok(encode(key(seed)?.public_key().as_ref()))
}

/// The signed text. The digest covers the request as JSON without whitespace,
/// with the keys of every object sorted by their bytes.
fn decision(session: &str, request: &Request, allow: bool) -> String {
    fn sorted(value: &Value) -> Value {
        match value {
            Value::Object(fields) => {
                let fields: BTreeMap<_, _> = fields.iter().collect();
                let fields = fields.into_iter().map(|(k, v)| (k.clone(), sorted(v)));
                Value::Object(fields.collect())
            }
            Value::Array(items) => Value::Array(items.iter().map(sorted).collect()),
            value => value.clone(),
        }
    }
    let shown = sorted(&serde_json::json!(request)).to_string();
    let shown = encode(digest(&SHA256, shown.as_bytes()).as_ref());
    let choice = if allow { "allow" } else { "deny" };
    format!("smelt/approval/v1:{session}:{choice}:{shown}")
}

pub fn sign(seed: &str, session: &str, request: &Request, allow: bool) -> Result<String, String> {
    Ok(encode(
        key(seed)?
            .sign(decision(session, request, allow).as_bytes())
            .as_ref(),
    ))
}

pub fn verify(
    key: [u8; 32],
    session: &str,
    request: &Request,
    allow: bool,
    signature: &str,
) -> Result<(), String> {
    UnparsedPublicKey::new(&ED25519, key)
        .verify(
            decision(session, request, allow).as_bytes(),
            &decode::<64>(signature)?,
        )
        .map_err(|_| "invalid approval signature".into())
}

#[test]
fn a_signature_covers_the_request_whatever_order_its_fields_arrive_in() {
    let request = |json: &str| serde_json::from_str::<Request>(json).unwrap();
    let shown = request(
        r#"{"request":"a:tool:1","tool":"bash","args":{"x":{"b":1,"a":2},"cmd":"ls"},"provider":null,"access":"full"}"#,
    );
    let relayed = request(
        r#"{"tool":"bash","access":"full","provider":null,"args":{"cmd":"ls","x":{"a":2,"b":1}},"request":"a:tool:1"}"#,
    );
    let swapped = request(
        r#"{"request":"a:tool:1","tool":"bash","args":{"x":{"b":1,"a":2},"cmd":"rm"},"provider":null,"access":"full"}"#,
    );
    let seed = "43".repeat(32);
    let key = decode(&public_key(&seed).unwrap()).unwrap();
    let signature = sign(&seed, "one", &shown, true).unwrap();
    verify(key, "one", &relayed, true, &signature).unwrap();
    for (session, request, allow) in [
        ("one", &swapped, true),
        ("two", &shown, true),
        ("one", &shown, false),
    ] {
        assert!(verify(key, session, request, allow, &signature).is_err());
    }
}
