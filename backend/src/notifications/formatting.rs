use crate::chrono::{DateTime, Local, TimeZone};

pub(crate) const DISPLAY_TIMESTAMP_FORMAT: &str = "%Y-%m-%d %H:%M:%S";

pub(crate) fn format_duration(duration_ms: u128) -> String {
    if duration_ms == 0 {
        return "0 秒".to_string();
    }
    if duration_ms < 1_000 {
        return format!("{duration_ms} 毫秒");
    }
    if duration_ms < 60_000 {
        if duration_ms.is_multiple_of(1_000) {
            return format!("{} 秒", duration_ms / 1_000);
        }
        return format!("{:.1} 秒", duration_ms as f64 / 1_000.0);
    }
    let total_seconds = duration_ms / 1_000;
    let seconds = total_seconds % 60;
    let total_minutes = total_seconds / 60;
    if total_minutes < 60 {
        return format!("{total_minutes} 分 {seconds} 秒");
    }
    let hours = total_minutes / 60;
    let minutes = total_minutes % 60;
    format!("{hours} 小时 {minutes} 分 {seconds} 秒")
}

pub(crate) fn format_timestamp(timestamp: &str) -> String {
    let timestamp = timestamp.trim();
    if let Some(datetime) = timestamp
        .strip_prefix("unix-ms:")
        .and_then(|millis| millis.trim().parse::<i64>().ok())
        .and_then(|millis| Local.timestamp_millis_opt(millis).single())
    {
        return datetime.format(DISPLAY_TIMESTAMP_FORMAT).to_string();
    }
    if let Ok(datetime) = DateTime::parse_from_str(timestamp, "%Y-%m-%d %H:%M:%S %:z") {
        return datetime.format(DISPLAY_TIMESTAMP_FORMAT).to_string();
    }
    if let Ok(datetime) = DateTime::parse_from_rfc3339(timestamp) {
        return datetime.format(DISPLAY_TIMESTAMP_FORMAT).to_string();
    }
    timestamp.to_string()
}

pub(crate) fn plain_text_value(value: &str, fallback: &str) -> String {
    let normalized = value.split_whitespace().collect::<Vec<_>>().join(" ");
    if normalized.is_empty() {
        fallback.to_string()
    } else {
        normalized
    }
}

pub(crate) fn markdown_text_value(value: &str, fallback: &str) -> String {
    let normalized = plain_text_value(value, fallback);
    let mut escaped = String::with_capacity(normalized.len());
    for character in normalized.chars() {
        match character {
            '\\' => escaped.push_str("\\\\"),
            '*' => escaped.push_str("\\*"),
            '_' => escaped.push_str("\\_"),
            '`' => escaped.push_str("\\`"),
            '[' => escaped.push_str("\\["),
            ']' => escaped.push_str("\\]"),
            '<' => escaped.push('＜'),
            '>' => escaped.push('＞'),
            other => escaped.push(other),
        }
    }
    escaped
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn local_offset_matches_windows_wall_clock() {
        #[repr(C)]
        #[derive(Default)]
        struct SystemTime {
            year: u16,
            month: u16,
            day_of_week: u16,
            day: u16,
            hour: u16,
            minute: u16,
            second: u16,
            milliseconds: u16,
        }

        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn GetSystemTime(utc: *mut SystemTime);
            fn SystemTimeToTzSpecificLocalTime(
                zone: *const std::ffi::c_void,
                utc: *const SystemTime,
                local: *mut SystemTime,
            ) -> i32;
        }

        let as_utc_seconds = |time: &SystemTime| {
            DateTime::parse_from_rfc3339(&format!(
                "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
                time.year, time.month, time.day, time.hour, time.minute, time.second,
            ))
            .unwrap()
            .timestamp()
        };
        let (mut utc, mut local) = (SystemTime::default(), SystemTime::default());
        // 两个输出参数都指向可写的 SYSTEMTIME。空时区指针使用 Windows 当前时区。
        unsafe {
            GetSystemTime(&mut utc);
            assert_ne!(
                SystemTimeToTzSpecificLocalTime(std::ptr::null(), &utc, &mut local),
                0
            );
        }
        let utc_seconds = as_utc_seconds(&utc);
        let os_offset = as_utc_seconds(&local) - utc_seconds;
        assert_eq!(i64::from(Local.offset_for_utc_secs(utc_seconds)), os_offset);
    }

    #[test]
    fn timestamp_is_normalized_for_display() {
        assert_eq!(
            format_timestamp("2026-07-21 20:30:00 +08:00"),
            "2026-07-21 20:30:00"
        );
        assert_eq!(
            format_timestamp("2026-07-21T20:30:00+08:00"),
            "2026-07-21 20:30:00"
        );
        let legacy = format_timestamp("unix-ms:1784646600000");
        assert_eq!(legacy.len(), 19);
        assert!(!legacy.contains("unix-ms"));
        assert_eq!(&legacy[4..5], "-");
        assert_eq!(&legacy[7..8], "-");
        assert_eq!(&legacy[10..11], " ");
    }

    #[test]
    fn markdown_text_is_normalized_and_escaped() {
        assert_eq!(
            markdown_text_value(
                "  release <@all> **Codey** [docs] `now` \\ _ok_  ",
                "fallback"
            ),
            "release ＜@all＞ \\*\\*Codey\\*\\* \\[docs\\] \\`now\\` \\\\ \\_ok\\_"
        );
        assert_eq!(markdown_text_value("  ", "fallback"), "fallback");
    }
}
