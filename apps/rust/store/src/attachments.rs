use crate::Store;
use rusqlite::{Error, params};
use serde::{
    Deserialize, Deserializer, Serialize, Serializer,
    de::{IgnoredAny, MapAccess, Visitor},
    ser::Error as _,
};
use serde_json::value::RawValue;
use std::fmt;

#[derive(Clone, Debug, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Attachment {
    pub id: String,
    pub kind: String,
    pub name: String,
    pub mime_type: String,
    pub size: i64,
    pub url: String,
    #[serde(rename = "thumbnailURL", skip_serializing_if = "Option::is_none")]
    pub thumbnail_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub extracted_text: Option<String>,
    pub indexing_state: String,
    #[serde(
        skip_serializing_if = "Option::is_none",
        serialize_with = "serialize_float"
    )]
    pub width: Option<f64>,
    #[serde(
        skip_serializing_if = "Option::is_none",
        serialize_with = "serialize_float"
    )]
    pub height: Option<f64>,
}

impl<'de> Deserialize<'de> for Attachment {
    fn deserialize<D: Deserializer<'de>>(decoder: D) -> Result<Self, D::Error> {
        struct Fields;

        impl<'de> Visitor<'de> for Fields {
            type Value = Attachment;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("an attachment object or null")
            }

            fn visit_unit<E: serde::de::Error>(self) -> Result<Attachment, E> {
                Ok(Attachment::default())
            }

            fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> Result<Attachment, M::Error> {
                let mut record = Attachment::default();
                while let Some(key) = map.next_key::<String>()? {
                    // Go's case-insensitive struct tags fold long S and Kelvin sign.
                    let name = key.replace('ſ', "s").replace('K', "k").to_ascii_lowercase();
                    let string = match name.as_str() {
                        "id" => &mut record.id,
                        "kind" => &mut record.kind,
                        "name" => &mut record.name,
                        "mimetype" => &mut record.mime_type,
                        "url" => &mut record.url,
                        "indexingstate" => &mut record.indexing_state,
                        _ => {
                            match name.as_str() {
                                "size" => {
                                    let raw: Box<RawValue> = map.next_value()?;
                                    if raw.get() != "null" {
                                        record.size =
                                            raw.get().parse().map_err(serde::de::Error::custom)?;
                                    }
                                }
                                "thumbnailurl" => record.thumbnail_url = map.next_value()?,
                                "extractedtext" => record.extracted_text = map.next_value()?,
                                "width" => record.width = map.next_value()?,
                                "height" => record.height = map.next_value()?,
                                _ => {
                                    map.next_value::<IgnoredAny>()?;
                                }
                            }
                            continue;
                        }
                    };
                    if let Some(value) = map.next_value()? {
                        *string = value;
                    }
                }
                Ok(record)
            }
        }

        decoder.deserialize_any(Fields)
    }
}

fn serialize_float<S: Serializer>(value: &Option<f64>, out: S) -> Result<S::Ok, S::Error> {
    let Some(value) = value else {
        return out.serialize_none();
    };
    if !value.is_finite() {
        return Err(S::Error::custom("non-finite attachment dimension"));
    }
    let token = RawValue::from_string(float_token(*value)).map_err(S::Error::custom)?;
    token.serialize(out)
}

fn float_token(value: f64) -> String {
    let mut buffer = zmij::Buffer::new();
    let number = buffer.format_finite(value.abs());
    let (significand, power) = number.split_once('e').map_or((number, 0), |(digits, e)| {
        (digits, e.parse::<i32>().unwrap())
    });
    let mut point = significand.find('.').unwrap_or(significand.len()) as i32 + power;
    let mut digits = String::from_iter(significand.chars().filter(|c| *c != '.'));
    let leading = digits.len() - digits.trim_start_matches('0').len();
    point -= leading as i32;
    digits = digits[leading..].trim_end_matches('0').to_owned();
    let sign = if value.is_sign_negative() { "-" } else { "" };
    match (digits.as_str(), point) {
        ("", _) => format!("{sign}0"),
        (_, ..=-6 | 22..) => {
            let fraction = if digits.len() == 1 {
                String::new()
            } else {
                format!(".{}", &digits[1..])
            };
            format!("{sign}{}{fraction}e{:+}", &digits[..1], point - 1)
        }
        (_, ..=0) => format!("{sign}0.{}{digits}", "0".repeat((-point) as usize)),
        (_, p) if p as usize >= digits.len() => {
            format!("{sign}{digits}{}", "0".repeat(p as usize - digits.len()))
        }
        (_, p) => format!("{sign}{}.{}", &digits[..p as usize], &digits[p as usize..]),
    }
}

#[derive(Debug)]
pub enum AttachmentError {
    Database(Error),
    Decode(serde_json::Error),
    Encode,
}

impl From<Error> for AttachmentError {
    fn from(error: Error) -> Self {
        Self::Database(error)
    }
}

impl fmt::Display for AttachmentError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Database(error) => error.fmt(f),
            Self::Decode(error) => error.fmt(f),
            Self::Encode => f.write_str("encode attachment"),
        }
    }
}

impl std::error::Error for AttachmentError {}

impl Store {
    pub fn insert_attachment(
        &self,
        record: &Attachment,
        path: &str,
    ) -> Result<(), AttachmentError> {
        let data = polymux_settings::to_json(record).ok_or(AttachmentError::Encode)?;
        self.0.execute(
            "INSERT INTO attachments(id,data,path) VALUES(?,?,?)",
            params![record.id, data, path],
        )?;
        Ok(())
    }

    pub fn save_attachment(&self, record: &Attachment, path: &str) -> Result<(), AttachmentError> {
        let data = polymux_settings::to_json(record).ok_or(AttachmentError::Encode)?;
        self.0.execute(
            "INSERT INTO attachments(id,data,path) VALUES(?,?,?) ON CONFLICT(id) DO UPDATE SET data=excluded.data",
            params![record.id, data, path],
        )?;
        Ok(())
    }

    pub fn update_attachment(&self, record: &Attachment) -> Result<(), AttachmentError> {
        update(&self.0, record)
    }

    pub fn attachment(&self, id: &str) -> Result<(Attachment, String), AttachmentError> {
        let (data, path): (String, String) = self.0.query_row(
            "SELECT data,path FROM attachments WHERE id=?",
            [id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        let record = serde_json::from_str(&data).map_err(AttachmentError::Decode)?;
        Ok((record, path))
    }
}

pub(crate) fn update(
    db: &rusqlite::Connection,
    record: &Attachment,
) -> Result<(), AttachmentError> {
    let data = polymux_settings::to_json(record).ok_or(AttachmentError::Encode)?;
    let count = db.execute(
        "UPDATE attachments SET data=? WHERE id=?",
        params![data, record.id],
    )?;
    if count == 0 {
        return Err(Error::QueryReturnedNoRows.into());
    }
    Ok(())
}
