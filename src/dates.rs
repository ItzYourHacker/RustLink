use time::format_description::well_known::Rfc3339;
use time::macros::format_description;
use time::{Date, OffsetDateTime, UtcOffset};

pub fn parse(text: &str) -> Option<i64> {
    let time = OffsetDateTime::parse(text, &Rfc3339).ok().or_else(|| {
        let day = Date::parse(text, format_description!("[year]-[month]-[day]")).ok()?;
        Some(day.midnight().assume_utc())
    })?;
    i64::try_from(time.unix_timestamp_nanos() / 1_000_000).ok()
}

pub fn to_string(milliseconds: i64) -> String {
    let Ok(time) = OffsetDateTime::from_unix_timestamp_nanos(i128::from(milliseconds) * 1_000_000) else {
        return String::from("Invalid Date");
    };
    let format =
        format_description!("[weekday repr:short] [month repr:short] [day] [year] [hour]:[minute]:[second] GMT+0000");
    time.to_offset(UtcOffset::UTC)
        .format(format)
        .map(|text| format!("{text} (Coordinated Universal Time)"))
        .unwrap_or_else(|_| String::from("Invalid Date"))
}
