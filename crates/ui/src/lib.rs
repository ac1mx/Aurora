//! The design system. Pages and extensions should take colors and sizes from
//! [`Theme`] and build with [`widgets`], so a theme change restyles everything.

pub mod brand;
pub mod icons;
pub mod native;
pub mod native_style;
pub mod steam_text;
pub mod theme;
pub mod widgets;

pub use theme::{CustomFonts, Theme, WeightPreset, WidgetStyle, install_fonts, install_fonts_for_theme, install_fonts_with};

use i18n::t;

/// Format minutes as "12.5 hrs" / "45 min".
pub fn playtime(minutes: u64) -> String {
    if minutes < 60 {
        t!("{n} min", n = minutes)
    } else {
        t!("{n} hrs", n = format!("{:.1}", minutes as f64 / 60.0))
    }
}

/// Format bytes as "12.3 GB".
pub fn bytes(n: u64) -> String {
    let units = [t!("B"), t!("KB"), t!("MB"), t!("GB"), t!("TB")];
    let mut v = n as f64;
    let mut i = 0;
    while v >= 1024.0 && i < units.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 { format!("{n} {}", units[0]) } else { format!("{v:.1} {}", units[i]) }
}

/// "3 days ago" style relative time from a unix timestamp.
pub fn ago(unix: u64) -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    elapsed_label(now.saturating_sub(unix))
}

fn elapsed_label(s: u64) -> String {
    match s {
        0..60 => t!("just now").to_string(),
        60..3600 => t!("{n} min ago", n = s / 60),
        3600..86400 => t!("{n} hr ago", n = s / 3600),
        86400..172_800 => t!("1 day ago").to_string(),
        172_800..2_592_000 => t!("{n} days ago", n = s / 86400),
        2_592_000..5_184_000 => t!("1 month ago").to_string(),
        5_184_000..31_536_000 => t!("{n} months ago", n = s / 2_592_000),
        31_536_000..63_072_000 => t!("1 year ago").to_string(),
        _ => t!("{n} years ago", n = s / 31_536_000),
    }
}

/// A wall-clock time (seconds since 1970 read as UTC) as a date and time,
/// e.g. "13 Jan 2025, 7:17 AM" in English or "13 янв. 2025, 07:17" in Russian.
pub fn date_time(unix: u64) -> String {
    let s = unix % 86_400;
    let (h, m) = (s / 3600, (s / 60) % 60);
    let time = if i18n::language().code() == "en" {
        format!("{}:{m:02} {}", if h % 12 == 0 { 12 } else { h % 12 }, if h < 12 { "AM" } else { "PM" })
    } else {
        format!("{h:02}:{m:02}")
    };
    format!("{}, {time}", date(unix))
}

/// A Unix timestamp as a Gregorian (year, month, day) in UTC.
pub fn calendar_date(unix: u64) -> (i64, u32, u32) {
    let days = (unix / 86_400) as i64;
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    (y, m as u32, d as u32)
}

/// A unix time as a short date, e.g. "7 Oct 2026" (UTC, month names translated).
pub fn date(unix: u64) -> String {
    let (y, m, d) = calendar_date(unix);
    let months = [t!("Jan"), t!("Feb"), t!("Mar"), t!("Apr"), t!("May"), t!("Jun"), t!("Jul"), t!("Aug"), t!("Sep"), t!("Oct"), t!("Nov"), t!("Dec")];
    format!("{d} {} {y}", months[(m - 1) as usize])
}

#[cfg(test)]
mod calendar_tests {
    #[test]
    fn relative_units_stay_singular_until_the_second_unit() {
        for (unit, singular, plural) in [
            (86_400, "1 day ago", "2 days ago"),
            (2_592_000, "1 month ago", "2 months ago"),
            (31_536_000, "1 year ago", "2 years ago"),
        ] {
            assert_eq!(super::elapsed_label(unit), singular);
            assert_eq!(super::elapsed_label(2 * unit - 1), singular);
            assert_eq!(super::elapsed_label(2 * unit), plural);
        }
    }

    #[test]
    fn calendar_handles_epoch_leap_day_and_year_boundary() {
        assert_eq!(super::calendar_date(0), (1970, 1, 1));
        assert_eq!(super::calendar_date(1_582_934_400), (2020, 2, 29));
        assert_eq!(super::calendar_date(1_767_225_599), (2025, 12, 31));
        assert_eq!(super::calendar_date(1_767_225_600), (2026, 1, 1));
    }
}
