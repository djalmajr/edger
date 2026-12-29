//! (EDG-63) How much one API key may use the control plane.

use serde::{Deserialize, Serialize};

use crate::{ApiKeyPrincipal, CoreError};

/// Above this a limit would hold nothing back.
pub const MAX_KEY_RATE: u32 = 60_000;

/// `burst` requests at once, and `per_minute` more each minute, spread over it.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", try_from = "DeclaredRateLimit")]
pub struct KeyRateLimit {
    pub per_minute: u32,
    pub burst: u32,
}

/// The JSON of a request: without `burst`, it is the same as `perMinute`.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct DeclaredRateLimit {
    per_minute: u32,
    burst: Option<u32>,
}

impl TryFrom<DeclaredRateLimit> for KeyRateLimit {
    type Error = String;

    fn try_from(declared: DeclaredRateLimit) -> Result<Self, String> {
        let limit = Self {
            per_minute: declared.per_minute,
            burst: declared.burst.unwrap_or(declared.per_minute),
        };
        for (name, value) in [("perMinute", limit.per_minute), ("burst", limit.burst)] {
            if !(1..=MAX_KEY_RATE).contains(&value) {
                return Err(format!("rateLimit.{name} must be 1 to {MAX_KEY_RATE}"));
            }
        }
        Ok(limit)
    }
}

/// A key with a limit gives no key without one, nor with a greater one, or it
/// would leave its own by creating or editing a key.
pub fn validate_rate_limit_grant(
    creator: &ApiKeyPrincipal,
    granted: Option<KeyRateLimit>,
) -> Result<(), CoreError> {
    let Some(own) = creator.rate_limit.filter(|_| !creator.is_root) else {
        return Ok(());
    };
    if granted.is_some_and(|limit| limit.per_minute <= own.per_minute && limit.burst <= own.burst) {
        return Ok(());
    }
    Err(CoreError::new(
        "KEY_GRANT_DENIED",
        format!(
            "creator has a rate limit and cannot grant more than perMinute {} and burst {}",
            own.per_minute, own.burst
        ),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::root_principal;

    fn read(json: &str) -> Result<KeyRateLimit, serde_json::Error> {
        serde_json::from_str(json)
    }

    #[test]
    fn a_limit_is_read_with_its_burst_or_with_the_one_of_a_minute() {
        let limit = |per_minute, burst| KeyRateLimit { per_minute, burst };
        assert_eq!(read(r#"{"perMinute":60}"#).unwrap(), limit(60, 60));
        assert_eq!(read(r#"{"perMinute":60,"burst":5}"#).unwrap(), limit(60, 5));
        for wrong in [
            r#"{"perMinute":0}"#,
            r#"{"perMinute":60001}"#,
            r#"{"perMinute":60,"burst":0}"#,
            r#"{"burst":5}"#,
            r#"{"perMinute":60,"perHour":1}"#,
            r#"{"perMinute":-1}"#,
        ] {
            assert!(read(wrong).is_err(), "{wrong}");
        }
        let written = serde_json::to_string(&limit(60, 5)).unwrap();
        assert_eq!(read(&written).unwrap(), limit(60, 5));
    }

    #[test]
    fn a_limited_key_gives_only_what_fits_in_its_own_limit() {
        let limit = |per_minute, burst| Some(KeyRateLimit { per_minute, burst });
        let mut creator = root_principal();
        creator.rate_limit = limit(60, 10);
        assert!(validate_rate_limit_grant(&creator, None).is_ok(), "root");
        creator.is_root = false;
        for (granted, fits) in [
            (limit(60, 10), true),
            (limit(1, 1), true),
            (limit(61, 10), false),
            (limit(60, 11), false),
            (None, false),
        ] {
            let answer = validate_rate_limit_grant(&creator, granted);
            assert_eq!(answer.is_ok(), fits, "{granted:?}");
        }
        creator.rate_limit = None;
        assert!(validate_rate_limit_grant(&creator, None).is_ok());
    }
}
