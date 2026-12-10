#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub(crate) const EPOCH: &str = "1970-01-01T00:00:00.000Z";

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub(crate) fn checked_iso_millis(millis: i64) -> Option<String> {
    const MAX_JS_DATE: i64 = 8_640_000_000_000_000;
    (-MAX_JS_DATE..=MAX_JS_DATE)
        .contains(&millis)
        .then(|| iso_millis(millis))
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub(crate) fn now_iso() -> String {
    let nanos = time::OffsetDateTime::now_utc().unix_timestamp_nanos();
    iso_millis(nanos.div_euclid(1_000_000) as i64)
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub(crate) fn iso_millis(millis: i64) -> String {
    let seconds = millis.div_euclid(1000);
    let remaining = seconds.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(seconds.div_euclid(86_400));
    let year = if (0..=9999).contains(&year) {
        format!("{year:04}")
    } else {
        format!("{year:+07}")
    };
    format!(
        "{year}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{:03}Z",
        remaining / 3600,
        (remaining % 3600) / 60,
        remaining % 60,
        millis.rem_euclid(1000)
    )
}

// Howard Hinnant's civil_from_days, using 400-year Gregorian cycles.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = mp + if mp < 10 { 3 } else { -9 };
    (
        yoe + era * 400 + i64::from(month <= 2),
        month as u32,
        day as u32,
    )
}























 
