use crate::i18n::locale::Locale;
use chrono::{DateTime, Local, Utc};
use std::sync::{Arc, RwLock};

/// Options for formatting operations
#[derive(Debug, Clone, Default)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct FormatOptions {
    pub use_24h: bool,
    pub include_seconds: bool,
}

/// Formatter for locale-specific formatting of dates, times, and numbers
#[derive(Clone)]
pub struct LocaleFormatter {
    locale: Arc<RwLock<Locale>>,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl LocaleFormatter {
    pub fn new(locale: Locale) -> Self {
        Self {
            locale: Arc::new(RwLock::new(locale)),
        }
    }

    pub fn set_locale(&self, locale: Locale) {
        // A panic elsewhere must not make the formatter unusable; the locale
        // it holds is a plain Copy value, so the poisoned guard still carries
        // the last successfully written locale.
        *self
            .locale
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = locale;
    }

    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn get_locale(&self) -> Locale {
        *self
            .locale
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Format a date in locale-specific format
    pub fn format_date(&self, dt: &DateTime<Local>) -> String {
        let locale = self.get_locale();
        match locale {
            Locale::English => dt.format("%B %d, %Y").to_string(), // December 25, 2024
            Locale::ChineseSimplified => dt.format("%Y年%m月%d日").to_string(), // 2024年12月25日
            Locale::Japanese => dt.format("%Y年%m月%d日").to_string(), // 2024年12月25日
            Locale::Spanish => dt.format("%d de %B de %Y").to_string(), // 25 de diciembre de 2024
        }
    }

    /// Format a date as short format
    pub fn format_date_short(&self, dt: &DateTime<Local>) -> String {
        let locale = self.get_locale();
        match locale {
            Locale::English => dt.format("%m/%d/%Y").to_string(), // 12/25/2024
            Locale::ChineseSimplified => dt.format("%Y/%m/%d").to_string(), // 2024/12/25
            Locale::Japanese => dt.format("%Y/%m/%d").to_string(), // 2024/12/25
            Locale::Spanish => dt.format("%d/%m/%Y").to_string(), // 25/12/2024
        }
    }

    /// Format time in locale-specific format
    pub fn format_time(&self, dt: &DateTime<Local>, opts: &FormatOptions) -> String {
        let locale = self.get_locale();

        let use_24h = opts.use_24h
            || matches!(
                locale,
                Locale::ChineseSimplified | Locale::Japanese | Locale::Spanish
            );

        let format = if opts.include_seconds {
            if use_24h { "%H:%M:%S" } else { "%I:%M:%S %p" }
        } else if use_24h {
            "%H:%M"
        } else {
            "%I:%M %p"
        };

        dt.format(format).to_string()
    }

    /// Format datetime in locale-specific format
    pub fn format_datetime(&self, dt: &DateTime<Local>) -> String {
        let date = self.format_date(dt);
        let time = self.format_time(dt, &FormatOptions::default());
        format!("{} {}", date, time)
    }

    /// Format relative time (e.g., "2 hours ago")
    pub fn format_relative_time(&self, dt: &DateTime<Utc>) -> String {
        let now = Utc::now();
        let duration = now.signed_duration_since(*dt);

        let locale = self.get_locale();

        if duration.num_seconds() < 60 {
            return match locale {
                Locale::English => "Just now".to_string(),
                Locale::ChineseSimplified => "刚刚".to_string(),
                Locale::Japanese => "たった今".to_string(),
                Locale::Spanish => "Justo ahora".to_string(),
            };
        }

        let minutes = duration.num_minutes();
        if minutes < 60 {
            return match locale {
                Locale::English => {
                    if minutes == 1 {
                        "1 minute ago".to_string()
                    } else {
                        format!("{} minutes ago", minutes)
                    }
                }
                Locale::ChineseSimplified => format!("{}分钟前", minutes),
                Locale::Japanese => format!("{}分前", minutes),
                Locale::Spanish => {
                    if minutes == 1 {
                        "Hace 1 minuto".to_string()
                    } else {
                        format!("Hace {} minutos", minutes)
                    }
                }
            };
        }

        let hours = duration.num_hours();
        if hours < 24 {
            return match locale {
                Locale::English => {
                    if hours == 1 {
                        "1 hour ago".to_string()
                    } else {
                        format!("{} hours ago", hours)
                    }
                }
                Locale::ChineseSimplified => format!("{}小时前", hours),
                Locale::Japanese => format!("{}時間前", hours),
                Locale::Spanish => {
                    if hours == 1 {
                        "Hace 1 hora".to_string()
                    } else {
                        format!("Hace {} horas", hours)
                    }
                }
            };
        }

        let days = duration.num_days();
        if days < 30 {
            return match locale {
                Locale::English => {
                    if days == 1 {
                        "1 day ago".to_string()
                    } else {
                        format!("{} days ago", days)
                    }
                }
                Locale::ChineseSimplified => format!("{}天前", days),
                Locale::Japanese => format!("{}日前", days),
                Locale::Spanish => {
                    if days == 1 {
                        "Hace 1 día".to_string()
                    } else {
                        format!("Hace {} días", days)
                    }
                }
            };
        }

        // For older dates, use full date format
        let local_dt = dt.with_timezone(&Local);
        self.format_date(&local_dt)
    }

    /// Format a number with locale-specific thousands separators
    pub fn format_number(&self, num: i64) -> String {
        let locale = self.get_locale();
        // `i64::MIN.abs()` overflows (and panics in debug builds); the unsigned
        // magnitude is exactly representable for every `i64`.
        let abs_num = num.unsigned_abs();
        let sign = if num < 0 { "-" } else { "" };

        let num_str = abs_num.to_string();
        let separator = match locale {
            Locale::English => ",",
            Locale::ChineseSimplified => ",",
            Locale::Japanese => ",",
            Locale::Spanish => ".",
        };

        let mut result = String::new();
        for (i, ch) in num_str.chars().rev().enumerate() {
            if i > 0 && i % 3 == 0 {
                result.push_str(separator);
            }
            result.push(ch);
        }

        format!("{}{}", sign, result.chars().rev().collect::<String>())
    }

    /// Format a decimal number with locale-specific decimal separator
    pub fn format_decimal(&self, num: f64, decimal_places: usize) -> String {
        let locale = self.get_locale();

        let decimal_separator = match locale {
            Locale::English => ".",
            Locale::ChineseSimplified => ".",
            Locale::Japanese => ".",
            Locale::Spanish => ",",
        };

        let thousands_separator = match locale {
            Locale::English => ",",
            Locale::ChineseSimplified => ",",
            Locale::Japanese => ",",
            Locale::Spanish => ".",
        };

        let sign = if num < 0.0 { "-" } else { "" };
        let abs_num = num.abs();

        // Round the whole magnitude once: rounding the fractional part on its
        // own can produce `10^decimal_places` (1.999 at two places became
        // `1.100`) instead of carrying into the integer part (`2.00`).
        let scale = 10_f64.powi(decimal_places as i32);
        let scaled = (abs_num * scale).round();
        let integer_part = (scaled / scale) as i64;
        let fractional_part = (scaled % scale) as i64;

        let integer_formatted = self
            .format_number(integer_part)
            .replace(",", thousands_separator);
        if decimal_places == 0 {
            return format!("{sign}{integer_formatted}");
        }
        let fractional_str = format!("{:0width$}", fractional_part, width = decimal_places);
        format!("{sign}{integer_formatted}{decimal_separator}{fractional_str}")
    }

    /// Format file size in human-readable format
    pub fn format_file_size(&self, bytes: u64) -> String {
        let locale = self.get_locale();

        let units = match locale {
            Locale::English => ["B", "KB", "MB", "GB", "TB"],
            Locale::ChineseSimplified => ["B", "KB", "MB", "GB", "TB"],
            Locale::Japanese => ["B", "KB", "MB", "GB", "TB"],
            Locale::Spanish => ["B", "KB", "MB", "GB", "TB"],
        };

        let mut size = bytes as f64;
        let mut unit_index = 0;

        while size >= 1024.0 && unit_index < units.len() - 1 {
            size /= 1024.0;
            unit_index += 1;
        }

        if unit_index == 0 {
            format!("{} {}", bytes, units[0])
        } else {
            format!("{:.2} {}", size, units[unit_index])
        }
    }

    /// Format percentage
    pub fn format_percentage(&self, value: f64) -> String {
        let locale = self.get_locale();
        let formatted = self.format_decimal(value * 100.0, 1);

        match locale {
            Locale::English => format!("{}%", formatted),
            Locale::ChineseSimplified => format!("{}%", formatted),
            Locale::Japanese => format!("{}%", formatted),
            Locale::Spanish => format!("{}%", formatted),
        }
    }
}







































































 
