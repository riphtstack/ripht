//! Header values as JSON text that keeps every byte.
//!
//! A header value may hold bytes that are not UTF-8. Each byte becomes the
//! character with its number, U+0000 to U+00FF, so an ASCII value reads as it
//! is.

use serde::de::Error;
use serde::{Deserialize, Deserializer, Serializer};

pub(crate) fn serialize<S: Serializer>(
    headers: &[(String, Vec<u8>)],
    serializer: S,
) -> Result<S::Ok, S::Error> {
    serializer.collect_seq(headers.iter().map(|(name, value)| {
        let text: String = value.iter().copied().map(char::from).collect();

        (name, text)
    }))
}

pub(crate) fn deserialize<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Vec<(String, Vec<u8>)>, D::Error> {
    Vec::<(String, String)>::deserialize(deserializer)?
        .into_iter()
        .map(|(name, text)| {
            let value = text
                .chars()
                .map(u8::try_from)
                .collect::<Result<_, _>>()
                .map_err(|_| D::Error::custom("a header value has a character over U+00FF"))?;

            Ok((name, value))
        })
        .collect()
}
