use std::time::{SystemTime, UNIX_EPOCH};

pub fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

pub fn size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut v = bytes as f64;
    let mut unit = 0;
    while v >= 1024.0 && unit < UNITS.len() - 1 {
        v /= 1024.0;
        unit += 1;
    }
    let u = UNITS[unit];
    if v >= 100.0 {
        format!("{v:.0} {u}")
    } else if v >= 10.0 {
        format!("{v:.1} {u}")
    } else {
        format!("{v:.2} {u}")
    }
}

/// Swiss-style thousands separator: 1'234'567
pub fn count(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i) % 3 == 0 {
            out.push('\'');
        }
        out.push(c);
    }
    out
}

pub fn percent(part: u64, whole: u64) -> f32 {
    if whole == 0 { 0.0 } else { (part as f64 / whole as f64) as f32 }
}

/// Rough remaining time; seconds are rounded so the text does not jitter.
pub fn remaining(secs: f32) -> String {
    match secs {
        s if s < 5.0 => "nur noch wenige Sekunden".into(),
        s if s < 60.0 => format!("noch ca. {:.0} s", (s / 5.0).ceil() * 5.0),
        s if s < 3600.0 => format!("noch ca. {:.0} min", (s / 60.0).ceil()),
        s => format!("noch ca. {:.1} h", s / 3600.0),
    }
}

/// Days since 1970-01-01 -> (year, month, day). Howard Hinnant's civil_from_days.
fn civil(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let y = yoe + era * 400 + if m <= 2 { 1 } else { 0 };
    (y, m, d)
}

pub fn date(t: i64) -> String {
    if t <= 0 {
        return "–".into();
    }
    let (y, m, d) = civil(t.div_euclid(86_400));
    format!("{d:02}.{m:02}.{y}")
}

pub fn age(t: i64, now: i64) -> String {
    if t <= 0 {
        return String::new();
    }
    let days = (now - t) / 86_400;
    match days {
        i64::MIN..=0 => "heute".into(),
        1 => "gestern".into(),
        2..=59 => format!("vor {days} Tagen"),
        60..=729 => format!("vor {} Monaten", days / 30),
        _ => format!("vor {} Jahren", days / 365),
    }
}
