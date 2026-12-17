//! Parse the v0.9.7 AMD inventory query's rocm-smi JSON stdout.

use std::collections::HashSet;
use std::fmt;

use serde::de::{MapAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;
use serde_json::value::RawValue;

use super::bytes_to_mib;

pub struct AmdOutput<'a> {
    pub exit_code: i32,
    pub stdout: &'a str,
}

#[derive(Debug, Serialize)]
pub struct AmdGpu {
    pub index: i32,
    pub name: String,
    pub total_mb: i32,
    pub free_mb: i32,
    pub uuid: String,
    pub power_draw_w: Option<f64>,
    pub power_limit_w: Option<f64>,
    pub temp_c: Option<i32>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum AmdParseError {
    UnsupportedDocument,
    DuplicateCard(String),
    UnsupportedCard(String),
    Field {
        card: String,
        field: AmdField,
        kind: AmdParseErrorKind,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AmdField {
    Index,
    Name,
    Sku,
    TotalMb,
    UsedMemoryBytes,
    FreeMb,
    PowerDrawW,
    TempC,
}

#[derive(Debug, PartialEq, Eq)]
pub enum AmdParseErrorKind {
    UnsupportedValue,
    OutOfRange,
}

/// Parse an injected command response and number cards from `start_index` in JSON member order.
/// Missing commands, nonzero exits, invalid JSON and JSON null yield an empty list.
/// Supports an object of card objects with unique members and string or null readings.
/// Byte counts use decimal i64 text without leading zeroes. Sensors use finite decimal
/// float text. Other coercions, duplicate members and narrowing overflow are outside
/// the source parity contract of this parser.
pub fn parse_amd_json(
    output: Option<AmdOutput<'_>>,
    start_index: i32,
) -> Result<Vec<AmdGpu>, AmdParseError> {
    let Some(output) = output.filter(|output| output.exit_code == 0) else {
        return Ok(Vec::new());
    };
    // Validate the whole document before inspecting cards, as the source does.
    let Ok(document) = serde_json::from_str::<&RawValue>(output.stdout) else {
        return Ok(Vec::new());
    };
    if document.get() == "null" {
        return Ok(Vec::new());
    }
    let cards = serde_json::from_str::<OrderedCards<'_>>(document.get())
        .map_err(|_| AmdParseError::UnsupportedDocument)?;
    let mut seen = HashSet::new();
    let mut gpus = Vec::new();
    for (index, (key, card)) in (i64::from(start_index)..).zip(cards.0) {
        if !seen.insert(key.clone()) {
            return Err(AmdParseError::DuplicateCard(key));
        }
        gpus.push(parse_card(key, card, index)?);
    }
    Ok(gpus)
}

struct OrderedCards<'a>(Vec<(String, &'a RawValue)>);

impl<'de> Deserialize<'de> for OrderedCards<'de> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct CardsVisitor;

        impl<'de> Visitor<'de> for CardsVisitor {
            type Value = OrderedCards<'de>;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("an object of rocm-smi card readings")
            }

            fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> Result<Self::Value, M::Error> {
                // Hemlock's keys() follows member order. serde_json::Map sorts keys by default.
                let mut cards = Vec::new();
                while let Some(entry) = map.next_entry()? {
                    cards.push(entry);
                }
                Ok(OrderedCards(cards))
            }
        }

        deserializer.deserialize_map(CardsVisitor)
    }
}

fn parse_card(uuid: String, raw: &RawValue, index: i64) -> Result<AmdGpu, AmdParseError> {
    use AmdField::*;
    use AmdParseErrorKind::*;

    let card: serde_json::Map<String, Value> = serde_json::from_str(raw.get())
        .map_err(|_| AmdParseError::UnsupportedCard(uuid.clone()))?;
    let error = |field, kind| AmdParseError::Field {
        card: uuid.clone(),
        field,
        kind,
    };
    let reading = |label: &str, fallback: Option<&str>, field| match card
        .get(label)
        .filter(|value| !value.is_null())
        .or_else(|| fallback.and_then(|label| card.get(label)))
    {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => Ok(Some(text.as_str())),
        _ => Err(error(field, UnsupportedValue)),
    };
    let bytes = |label, field| {
        let Some(text) = reading(label, None, field)? else {
            return Ok(0_i64);
        };
        if has_leading_zeroes(text) {
            return Err(error(field, UnsupportedValue));
        }
        text.parse::<i64>().map_err(|err| {
            use std::num::IntErrorKind::{NegOverflow, PosOverflow};
            let kind = match err.kind() {
                PosOverflow | NegOverflow => OutOfRange,
                _ => UnsupportedValue,
            };
            error(field, kind)
        })
    };
    let sensor = |label, fallback, field| {
        reading(label, Some(fallback), field)?
            .map(|text| {
                if !text.contains(['.', 'e', 'E']) && has_leading_zeroes(text) {
                    return Err(error(field, UnsupportedValue));
                }
                let value = text
                    .parse::<f64>()
                    .map_err(|_| error(field, UnsupportedValue))?;
                if !value.is_finite() {
                    return Err(error(field, OutOfRange));
                }
                Ok(value)
            })
            .transpose()
    };

    let total = bytes("VRAM Total Memory (B)", TotalMb)?;
    let used = bytes("VRAM Total Used Memory (B)", UsedMemoryBytes)?;
    let total_mb = bytes_to_mib(total).ok_or_else(|| error(TotalMb, OutOfRange))?;
    let free = total
        .checked_sub(used)
        .ok_or_else(|| error(FreeMb, OutOfRange))?;
    let free_mb = bytes_to_mib(free)
        .ok_or_else(|| error(FreeMb, OutOfRange))?
        .max(0);
    let power_draw_w = sensor(
        "Average Graphics Package Power (W)",
        "Current Socket Graphics Package Power (W)",
        PowerDrawW,
    )?;
    let temp_c = sensor(
        "Temperature (Sensor edge) (C)",
        "Temperature (Sensor junction) (C)",
        TempC,
    )?
    .map(|value| {
        let value = value.trunc();
        if !(f64::from(i32::MIN)..=f64::from(i32::MAX)).contains(&value) {
            return Err(error(TempC, OutOfRange));
        }
        Ok(value as i32)
    })
    .transpose()?;
    let name = reading("Card series", None, Name)?.unwrap_or("?");
    let name = if name.starts_with("0x") {
        reading("Card SKU", None, Sku)?.map_or_else(|| name.to_owned(), |sku| format!("AMD {sku}"))
    } else {
        name.to_owned()
    };
    Ok(AmdGpu {
        index: i32::try_from(index).map_err(|_| error(Index, OutOfRange))?,
        name,
        total_mb,
        free_mb,
        uuid,
        power_draw_w,
        power_limit_w: None,
        temp_c,
    })
}

fn has_leading_zeroes(text: &str) -> bool {
    let unsigned = text.strip_prefix(['+', '-']).unwrap_or(text);
    unsigned.len() > 1 && unsigned.starts_with('0')
}
