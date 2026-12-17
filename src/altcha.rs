//! Fluxer のログインで求められる確認（ALTCHA v2 の仕事量証明）を解く。
//! 画像を選ばせる種類ではなく、決まった計算をこなしたことを示すだけなので、アプリの中で解ける。
//!
//! 手順（altcha-lib の src/v2/pow.ts と同じ）:
//! counter = 0, 1, 2 … について、鍵 = KDF(nonce のバイト列 ‖ counter の 4 バイト big-endian, salt のバイト列)
//! を作り、先頭が keyPrefix と一致したら、その counter と鍵（16 進）を返す。
//! 答えは base64(JSON{ challenge: {parameters, signature}, solution: {counter, derivedKey, time} })
use std::num::NonZeroU32;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Result};
use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;
use serde_json::{json, Value};

/// これ以上かかるなら諦める（altcha-lib の既定と同じ 90 秒）
const TIMEOUT: Duration = Duration::from_secs(90);
/// counter の上限（u32 の範囲で、極端な値の challenge でいつまでも回らないように）
const MAX_COUNTER: u32 = 50_000_000;
/// cost の上限（PBKDF2 の繰り返し回数。極端な値で固まらないように）
const MAX_COST: u64 = 10_000_000;

fn hex_decode(s: &str) -> Result<Vec<u8>> {
    if !s.len().is_multiple_of(2) || !s.bytes().all(|b| b.is_ascii_hexdigit()) {
        bail!("16 進数として読めない値");
    }
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).map_err(Into::into))
        .collect()
}

fn hex_encode(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

enum Kdf {
    Pbkdf2(ring::pbkdf2::Algorithm, NonZeroU32),
    /// SHA を cost 回かけ直す（1 回目は salt ‖ password）
    Sha(&'static ring::digest::Algorithm, u32),
}

impl Kdf {
    fn from(algorithm: &str, cost: u64) -> Result<Kdf> {
        if cost == 0 || cost > MAX_COST {
            bail!("確認の cost が範囲外: {cost}");
        }
        let cost = cost as u32;
        Ok(match algorithm {
            "PBKDF2/SHA-256" => Kdf::Pbkdf2(
                ring::pbkdf2::PBKDF2_HMAC_SHA256,
                NonZeroU32::new(cost).unwrap(),
            ),
            "PBKDF2/SHA-384" => Kdf::Pbkdf2(
                ring::pbkdf2::PBKDF2_HMAC_SHA384,
                NonZeroU32::new(cost).unwrap(),
            ),
            "PBKDF2/SHA-512" => Kdf::Pbkdf2(
                ring::pbkdf2::PBKDF2_HMAC_SHA512,
                NonZeroU32::new(cost).unwrap(),
            ),
            "SHA-256" => Kdf::Sha(&ring::digest::SHA256, cost),
            "SHA-384" => Kdf::Sha(&ring::digest::SHA384, cost),
            "SHA-512" => Kdf::Sha(&ring::digest::SHA512, cost),
            other => bail!("対応していない確認の方式: {other}"),
        })
    }

    fn derive(&self, password: &[u8], salt: &[u8], out: &mut [u8]) -> Result<()> {
        match self {
            Kdf::Pbkdf2(alg, iterations) => {
                ring::pbkdf2::derive(*alg, *iterations, salt, password, out);
            }
            Kdf::Sha(alg, iterations) => {
                let mut first = Vec::with_capacity(salt.len() + password.len());
                first.extend_from_slice(salt);
                first.extend_from_slice(password);
                let mut d = ring::digest::digest(alg, &first);
                for _ in 1..*iterations {
                    d = ring::digest::digest(alg, d.as_ref());
                }
                let d = d.as_ref();
                if out.len() > d.len() {
                    bail!("鍵の長さがハッシュより長い");
                }
                out.copy_from_slice(&d[..out.len()]);
            }
        }
        Ok(())
    }
}

/// 解いた答え（counter と鍵の 16 進）
#[derive(Debug, PartialEq)]
pub struct Solution {
    pub counter: u32,
    pub derived_key: String,
}

/// challenge.parameters を解く。止めたいときは cancel を true にする
pub fn solve_parameters(p: &Value, cancel: &dyn Fn() -> bool) -> Result<Solution> {
    let s = |k: &str| p[k].as_str().ok_or_else(|| anyhow!("確認の {k} がない"));
    let kdf = Kdf::from(s("algorithm")?, p["cost"].as_u64().unwrap_or(0))?;
    let nonce = hex_decode(s("nonce")?)?;
    let salt = hex_decode(s("salt")?)?;
    let prefix = s("keyPrefix")?.to_ascii_lowercase();
    let key_len = p["keyLength"].as_u64().unwrap_or(32) as usize;
    if !(1..=64).contains(&key_len) || prefix.is_empty() || prefix.len() > key_len * 2 {
        bail!("確認の鍵の長さが範囲外");
    }
    // 長さが偶数ならバイト列で、奇数なら 16 進の文字列で前方一致を見る（altcha-lib と同じ）
    let prefix_bytes = (prefix.len() % 2 == 0)
        .then(|| hex_decode(&prefix))
        .transpose()?;
    let start = Instant::now();
    let mut password = nonce.clone();
    password.extend_from_slice(&[0; 4]);
    let n = nonce.len();
    let mut key = vec![0u8; key_len];
    for counter in 0..=MAX_COUNTER {
        if counter % 16 == 0 && (cancel() || start.elapsed() > TIMEOUT) {
            bail!("確認を時間内に解けなかった");
        }
        password[n..].copy_from_slice(&counter.to_be_bytes());
        kdf.derive(&password, &salt, &mut key)?;
        let hit = match &prefix_bytes {
            Some(b) => key.starts_with(b),
            None => hex_encode(&key).starts_with(&prefix),
        };
        if hit {
            return Ok(Solution {
                counter,
                derived_key: hex_encode(&key),
            });
        }
    }
    bail!("確認の答えが見つからなかった")
}

/// サーバーから届いた altcha_challenge（{parameters, signature}）を解き、X-Captcha-Token に入れる値を返す
pub fn solve(challenge: &Value, cancel: &dyn Fn() -> bool) -> Result<String> {
    let parameters = challenge
        .get("parameters")
        .filter(|p| p.is_object())
        .ok_or_else(|| anyhow!("確認の parameters がない"))?;
    let start = Instant::now();
    let sol = solve_parameters(parameters, cancel)?;
    let payload = json!({
        "challenge": {
            "parameters": parameters,
            "signature": challenge.get("signature").cloned().unwrap_or(Value::Null),
        },
        "solution": {
            "counter": sol.counter,
            "derivedKey": sol.derived_key,
            "time": start.elapsed().as_millis() as u64,
        }
    });
    Ok(STANDARD.encode(payload.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Fluxer の本番（2026-12-14）から届いた challenge。答えは Python の hashlib で別に解いて確かめた
    fn sample() -> Value {
        json!({
            "parameters": {
                "algorithm": "PBKDF2/SHA-256",
                "cost": 5000,
                "expiresAt": 1797246546u64,
                "keyLength": 32,
                "keyPrefix": "6d545b8f392d1be881e54feb2b9dac95",
                "keySignature": "8bb5f36600d8679a1b3c37b4d83796f240ec0a33f0fb40f12c1b050864946aa2",
                "nonce": "2311ea11cdf63c6d1744e4d6f86d5f6c",
                "salt": "3fb9abeaf9621820f68f5c163022f5d5"
            },
            "signature": "430a21c50759bea1776c2143fd8485be1f067abd505b2611893aafe191bf0fb9"
        })
    }

    #[test]
    fn solves_a_real_pbkdf2_challenge() {
        let sol = solve_parameters(&sample()["parameters"], &|| false).unwrap();
        assert_eq!(
            sol,
            Solution {
                counter: 915,
                derived_key: "6d545b8f392d1be881e54feb2b9dac951314fb72a15c4f69948e963993431ac9"
                    .into()
            }
        );
    }

    #[test]
    fn token_is_base64_json_with_the_original_challenge() {
        let token = solve(&sample(), &|| false).unwrap();
        let v: Value = serde_json::from_slice(&STANDARD.decode(token).unwrap()).unwrap();
        assert_eq!(v["challenge"]["parameters"], sample()["parameters"]);
        assert_eq!(v["challenge"]["signature"], sample()["signature"]);
        assert_eq!(v["solution"]["counter"], 915);
        assert!(v["solution"]["derivedKey"]
            .as_str()
            .unwrap()
            .starts_with("6d545b8f"));
    }

    #[test]
    fn plain_sha_uses_salt_then_password() {
        // counter 0 の鍵を先に計算し、その先頭を keyPrefix にすれば counter 0 で当たる
        let mut first = hex_decode("0011").unwrap();
        first.extend_from_slice(&hex_decode("aabb").unwrap());
        first.extend_from_slice(&0u32.to_be_bytes());
        let once = ring::digest::digest(&ring::digest::SHA256, &first);
        let twice = ring::digest::digest(&ring::digest::SHA256, once.as_ref());
        let prefix = hex_encode(&twice.as_ref()[..3]);
        let p = json!({"algorithm": "SHA-256", "cost": 2, "keyLength": 32, "keyPrefix": prefix, "nonce": "aabb", "salt": "0011"});
        assert_eq!(solve_parameters(&p, &|| false).unwrap().counter, 0);
    }

    #[test]
    fn rejects_bad_parameters() {
        let mut p = sample()["parameters"].clone();
        p["algorithm"] = json!("ARGON2ID");
        assert!(solve_parameters(&p, &|| false).is_err());
        let mut p = sample()["parameters"].clone();
        p["cost"] = json!(0);
        assert!(solve_parameters(&p, &|| false).is_err());
        let mut p = sample()["parameters"].clone();
        p["nonce"] = json!("zz");
        assert!(solve_parameters(&p, &|| false).is_err());
        assert!(solve(&json!({}), &|| false).is_err());
    }

    #[test]
    fn cancel_stops_the_search() {
        assert!(solve_parameters(&sample()["parameters"], &|| true).is_err());
    }
}
