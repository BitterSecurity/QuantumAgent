//! RFC 9110 §13.1.1. Compare the representation returned by GET, including
//! backend-specific JSON ordering. A timestamp alone need not be unique.
use axum::http::{HeaderMap, header::IF_MATCH};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use sha2::{Digest, Sha256};

use crate::error::{ApiError, ApiResult};

pub(super) fn etag(body: &str) -> String {
    format!(
        "\"{}\"",
        URL_SAFE_NO_PAD.encode(Sha256::digest(body.as_bytes()))
    )
}

pub(super) enum Condition {
    Exists,
    Strong(Vec<Vec<u8>>),
}

impl Condition {
    pub(super) fn parse(headers: &HeaderMap) -> ApiResult<Option<Self>> {
        if !headers.contains_key(IF_MATCH) {
            return Ok(None);
        }
        let invalid = || ApiError::bad_request("Invalid If-Match header");
        let mut tags = Vec::new();
        let mut count = 0;
        for field in headers.get_all(IF_MATCH) {
            let mut rest = field.as_bytes().trim_ascii();
            if rest == b"*" && headers.get_all(IF_MATCH).iter().count() == 1 {
                return Ok(Some(Self::Exists));
            }
            while !rest.is_empty() {
                if let Some(next) = rest.strip_prefix(b",") {
                    rest = next.trim_ascii_start();
                    continue;
                }
                let weak = rest.starts_with(b"W/");
                if weak {
                    rest = &rest[2..];
                }
                // Commas inside an opaque tag are data, not list separators.
                let value = rest.strip_prefix(b"\"").ok_or_else(invalid)?;
                let end = value.iter().position(|b| *b == b'"').ok_or_else(invalid)?;
                if value[..end].iter().any(|&b| b < 0x21 || b == 0x7f) {
                    return Err(invalid());
                }
                count += 1;
                if !weak {
                    tags.push(rest[..end + 2].to_vec());
                }
                rest = value[end + 1..].trim_ascii_start();
                if !rest.is_empty() && !rest.starts_with(b",") {
                    return Err(invalid());
                }
            }
        }
        if count == 0 {
            return Err(invalid());
        }
        Ok(Some(Self::Strong(tags)))
    }

    pub(super) fn matches(&self, body: &str) -> bool {
        match self {
            Self::Exists => true,
            Self::Strong(tags) => {
                let current = etag(body);
                tags.iter().any(|tag| tag == current.as_bytes())
            }
        }
    }
}
