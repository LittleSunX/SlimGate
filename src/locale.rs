use std::{env, fmt, str::FromStr};

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Language {
    #[default]
    English,
    SimplifiedChinese,
}

impl Language {
    pub fn detect() -> Self {
        if let Ok(value) = env::var("SLIMGATE_LANG")
            && let Ok(language) = value.parse()
        {
            return language;
        }
        for name in ["LC_ALL", "LC_MESSAGES", "LANGUAGE", "LANG"] {
            if let Ok(value) = env::var(name)
                && !value.trim().is_empty()
            {
                return value
                    .split(':')
                    .find_map(|tag| tag.parse().ok())
                    .unwrap_or_default();
            }
        }
        platform_language()
    }

    pub const fn tag(self) -> &'static str {
        self.text("en", "zh-CN")
    }

    pub const fn text<'a>(self, english: &'a str, chinese: &'a str) -> &'a str {
        match self {
            Self::English => english,
            Self::SimplifiedChinese => chinese,
        }
    }

    pub const fn toggle(self) -> Self {
        match self {
            Self::English => Self::SimplifiedChinese,
            Self::SimplifiedChinese => Self::English,
        }
    }
}

impl fmt::Display for Language {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.tag())
    }
}

#[derive(Debug, thiserror::Error)]
#[error("choose en or zh-CN")]
pub struct UnsupportedLanguage;

impl FromStr for Language {
    type Err = UnsupportedLanguage;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let tag = value
            .trim()
            .split(['.', '@'])
            .next()
            .unwrap_or_default()
            .to_ascii_lowercase()
            .replace('_', "-");
        match tag.as_str() {
            "en" | "c" | "posix" => Ok(Self::English),
            "zh" | "zh-cn" | "zh-sg" | "zh-hans" => Ok(Self::SimplifiedChinese),
            _ if tag.starts_with("en-") => Ok(Self::English),
            _ if tag.starts_with("zh-hans-") => Ok(Self::SimplifiedChinese),
            _ => Err(UnsupportedLanguage),
        }
    }
}

#[cfg(windows)]
fn platform_language() -> Language {
    use windows_sys::Win32::Globalization::GetUserDefaultUILanguage;

    // The API takes no arguments and returns a Windows language ID.
    match unsafe { GetUserDefaultUILanguage() } {
        0x0004 | 0x0804 | 0x1004 | 0x7804 => Language::SimplifiedChinese,
        _ => Language::English,
    }
}

#[cfg(not(windows))]
fn platform_language() -> Language {
    Language::English
}

#[cfg(test)]
mod tests {
    use super::Language;

    #[test]
    fn recognizes_english_and_simplified_chinese_locale_tags() {
        for value in ["en", "en_US.UTF-8", "C.UTF-8", "POSIX"] {
            assert_eq!(value.parse::<Language>().unwrap(), Language::English);
        }
        for value in ["zh-CN", "zh_CN.UTF-8", "zh-HANS-SG", "zh-SG"] {
            assert_eq!(
                value.parse::<Language>().unwrap(),
                Language::SimplifiedChinese
            );
        }
        assert!("zh-TW".parse::<Language>().is_err());
        assert!("fr".parse::<Language>().is_err());
        assert_eq!(Language::English.toggle().tag(), "zh-CN");
        assert_eq!(Language::SimplifiedChinese.toggle().tag(), "en");
    }
}
