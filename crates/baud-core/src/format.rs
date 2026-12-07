use std::time::Duration;

/// Binary sizes use the KB, MB, GB and TB labels shown by the platforms.
pub fn size_label(bytes: u64) -> String {
    format_bytes(bytes as f64, 0)
}

/// Formats a size already measured in MiB.
pub fn gib_label(mib: u64) -> String {
    format_bytes(mib as f64, 2)
}

fn format_bytes(mut value: f64, mut unit: usize) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    // A value that rounds up to 1024 belongs to the next unit: "1 MB", not "1024 KB".
    let shown = |value: f64, unit: usize| {
        if unit < 3 {
            value.round()
        } else {
            (value * 100.0).round() / 100.0
        }
    };
    while shown(value, unit) >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    let label = UNITS[unit];
    if unit < 3 {
        return format!("{} {label}", shown(value, unit));
    }
    let text = format!("{value:.2}");
    let text = text.trim_end_matches('0').trim_end_matches('.');
    format!("{text} {label}")
}

/// "45 s", "12 min", "2 h 5 min", "3 d": rounded down, with minutes under two days.
pub fn span_label(span: Duration) -> String {
    let secs = span.as_secs();
    match (secs, secs / 60 % 60) {
        (0..60, _) => format!("{secs} s"),
        (60..3600, m) => format!("{m} min"),
        (3600..172_800, 0) => format!("{} h", secs / 3600),
        (3600..172_800, m) => format!("{} h {m} min", secs / 3600),
        _ => format!("{} d", secs / 86_400),
    }
}
