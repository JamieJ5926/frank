use super::chat::TimestampZone;

pub(super) fn zone_name(zone: TimestampZone) -> &'static str {
    match zone {
        TimestampZone::Local => "local",
        TimestampZone::Utc => "utc",
    }
}
