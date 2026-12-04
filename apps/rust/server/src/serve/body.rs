use crate::{Body, fail};
use http_body_util::{BodyExt, Limited};
use hyper::body::Incoming;
use hyper::{Request, Response, StatusCode};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer};
use serde_json::de::Deserializer as Json;

// object mirrors Go's decodeUpTo at its default limit: read one JSON object of
// at most 1 MiB with unknown fields rejected. Callers pair it with
// `deny_unknown_fields`. A `null` document is no data at all, leaving Go's
// zero value, and only whitespace, tabs, carriage returns and line feeds may
// separate the object's end.
pub(crate) async fn object<T: DeserializeOwned + Default>(
    request: Request<Incoming>,
) -> Result<T, Response<Body>> {
    object_limited(request, 1 << 20).await
}

// object_limited mirrors Go's decodeUpTo at the caller's own cap.
pub(crate) async fn object_limited<T: DeserializeOwned + Default>(
    request: Request<Incoming>,
    limit: usize,
) -> Result<T, Response<Body>> {
    let Ok(body) = Limited::new(request.into_body(), limit).collect().await else {
        return Err(invalid());
    };
    one(&body.to_bytes())
}

pub(crate) fn one<T: DeserializeOwned + Default>(body: &[u8]) -> Result<T, Response<Body>> {
    let mut decoder = Json::from_slice(body);
    let Ok(Document(value)) = Document::<T>::deserialize(&mut decoder) else {
        return Err(invalid());
    };
    if decoder.end().is_err() {
        // Go always answers the second-object read, whatever follows.
        return Err(fail(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "Expected one JSON object.",
        ));
    }
    Ok(value)
}

// Document reads one Go-style request document: a JSON object, or a null that
// leaves the zero value. Sequences, scalars and anything else are errors, as
// in Go, without serde's Option-as-sequence or struct-from-array leniency.
#[derive(Debug, PartialEq)]
pub(crate) struct Document<T>(pub(crate) T);

impl<'de, T: Deserialize<'de> + Default> Deserialize<'de> for Document<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        use serde::de::{MapAccess, Visitor};

        struct Reader<T>(std::marker::PhantomData<fn() -> T>);

        impl<'de, T: Deserialize<'de> + Default> Visitor<'de> for Reader<T> {
            type Value = Document<T>;

            fn expecting(&self, text: &mut std::fmt::Formatter) -> std::fmt::Result {
                text.write_str("a JSON object")
            }

            fn visit_unit<E: serde::de::Error>(self) -> Result<Self::Value, E> {
                Ok(Document(T::default()))
            }

            fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<Self::Value, A::Error> {
                T::deserialize(serde::de::value::MapAccessDeserializer::new(map)).map(Document)
            }
        }

        deserializer.deserialize_any(Reader(std::marker::PhantomData))
    }
}

fn invalid() -> Response<Body> {
    fail(
        StatusCode::BAD_REQUEST,
        "invalid_request",
        "Invalid JSON request.",
    )
}

// nul mirrors Go's null handling for value fields: a null leaves the zero.
pub(crate) fn nul<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de> + Default,
{
    Ok(Option::<T>::deserialize(deserializer)?.unwrap_or_default())
}

// Element keeps a null list element at its zero value, as Go's decoder does.
#[derive(Debug, Default)]
pub(crate) struct Element<T>(pub(crate) T);

impl<T: PartialEq> PartialEq for Element<T> {
    fn eq(&self, other: &Self) -> bool {
        self.0 == other.0
    }
}

impl<'de, T: Deserialize<'de> + Default> Deserialize<'de> for Element<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Ok(Element(nul(deserializer)?))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::Deserialize;

    #[derive(Debug, Default, Deserialize, PartialEq)]
    #[serde(rename_all = "camelCase", deny_unknown_fields)]
    struct Input {
        #[serde(default, deserialize_with = "nul")]
        prompt: String,
        #[serde(default, deserialize_with = "nul")]
        interval: i64,
        #[serde(default)]
        timezone: Option<String>,
        #[serde(default)]
        crons: Option<Vec<Element<String>>>,
        #[serde(default)]
        watch: Option<Document<Inner>>,
    }

    #[derive(Debug, Default, Deserialize, PartialEq)]
    #[serde(rename_all = "camelCase", deny_unknown_fields)]
    struct Inner {
        #[serde(default, deserialize_with = "nul")]
        url: String,
    }

    async fn parse(body: &str) -> Result<Input, (u16, String)> {
        match one::<Input>(body.as_bytes()) {
            Ok(value) => Ok(value),
            Err(reply) => {
                let status = reply.status().as_u16();
                let text = reply
                    .into_body()
                    .collect()
                    .await
                    .map(|parts| String::from_utf8_lossy(&parts.to_bytes()).into_owned())
                    .unwrap_or_default();
                Err((status, text))
            }
        }
    }

    #[tokio::test]
    async fn null_document_leaves_the_zero_value() {
        for body in ["null", " null "] {
            assert_eq!(
                await_ok(parse(body).await),
                Input {
                    prompt: String::new(),
                    interval: 0,
                    timezone: None,
                    crons: None,
                    watch: None,
                },
                "{body}"
            );
        }
    }

    fn await_ok(result: Result<Input, (u16, String)>) -> Input {
        result.unwrap_or_else(|(status, text)| panic!("{status} {text}"))
    }

    #[tokio::test]
    async fn go_rejects_bad_documents() {
        for body in ["", " ", "[]", "5", "\"x\"", "true", "{\"unknown\":1}"] {
            let (status, text) = parse(body).await.expect_err(body);
            assert_eq!(status, 400, "{body}");
            assert!(text.contains("Invalid JSON request."), "{body}: {text}");
        }
    }

    #[tokio::test]
    async fn null_scalars_and_list_elements_leave_zeroes() {
        assert_eq!(
            await_ok(
                parse(r#"{"prompt":null,"interval":null,"timezone":null,"crons":["a",null]}"#)
                    .await
            ),
            Input {
                prompt: String::new(),
                interval: 0,
                timezone: None,
                crons: Some(vec![Element("a".into()), Element(String::new())]),
                watch: None,
            }
        );
    }

    #[tokio::test]
    async fn nested_documents_stay_objects() {
        await_ok(parse(r#"{"watch":{"url":null}}"#).await);
        for body in [r#"{"watch":["u"]}"#, r#"{"watch":[]} "#, r#"{"watch":5}"#] {
            let (status, _) = parse(body.trim_end()).await.expect_err(body);
            assert_eq!(status, 400, "{body}");
        }
    }

    #[tokio::test]
    async fn trailing_tokens_answer_like_go() {
        // Go reports the failed second-object read for any trailing content.
        for body in [
            r#"{"prompt":"x"}}"#,
            r#"{"prompt":"x"}]"#,
            r#"{"prompt":"x"},"#,
            r#"{"prompt":"x"} {}"#,
            r#"{"prompt":"x"}x"#,
        ] {
            let (status, text) = parse(body).await.expect_err(body);
            assert_eq!(status, 400, "{body}");
            assert!(text.contains("Expected one JSON object."), "{body}: {text}");
        }
        await_ok(parse(r#"{"prompt":"x"} "#).await);
    }
}
