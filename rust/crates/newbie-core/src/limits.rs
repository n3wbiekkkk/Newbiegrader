use serde::{Deserialize, Serialize};

pub const RSS_SLACK_MB: f64 = 1.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Language {
    Python,
    Cpp,
    C,
    Java,
    Node,
    Go,
    Rust,
}

impl Language {
    pub fn from_ext(ext: &str) -> Option<Self> {
        let normalized = ext.trim().to_ascii_lowercase();
        let with_dot = if normalized.starts_with('.') {
            normalized
        } else {
            format!(".{}", normalized)
        };
        match with_dot.as_str() {
            ".py" | ".pyw" => Some(Self::Python),
            ".cpp" | ".cc" | ".cxx" => Some(Self::Cpp),
            ".c" => Some(Self::C),
            ".java" => Some(Self::Java),
            ".js" => Some(Self::Node),
            ".go" => Some(Self::Go),
            ".rs" => Some(Self::Rust),
            _ => None,
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "python" | "py" | "python3" => Some(Self::Python),
            "cpp" | "c++" | "c++17" => Some(Self::Cpp),
            "c" | "c11" => Some(Self::C),
            "java" => Some(Self::Java),
            "node" | "js" | "javascript" => Some(Self::Node),
            "go" => Some(Self::Go),
            "rust" | "rs" => Some(Self::Rust),
            _ => None,
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Python => "python",
            Self::Cpp => "cpp",
            Self::C => "c",
            Self::Java => "java",
            Self::Node => "node",
            Self::Go => "go",
            Self::Rust => "rust",
        }
    }

    pub fn default_ext(&self) -> &'static str {
        match self {
            Self::Python => ".py",
            Self::Cpp => ".cpp",
            Self::C => ".c",
            Self::Java => ".java",
            Self::Node => ".js",
            Self::Go => ".go",
            Self::Rust => ".rs",
        }
    }

    pub fn mem_multiplier(&self) -> f64 {
        match self {
            Self::Python | Self::Node => 2.5,
            Self::Java => 3.0,
            Self::Go | Self::Rust | Self::C | Self::Cpp => 1.0,
        }
    }

    pub fn mem_headroom_mb(&self) -> i64 {
        match self {
            Self::Python => 64,
            Self::Node => 96,
            Self::Java => 512,
            Self::Go | Self::Rust | Self::C | Self::Cpp => 0,
        }
    }
}

pub fn mem_limit_mb(declared_mb: i64, lang: Option<Language>) -> f64 {
    if declared_mb <= 0 {
        return 0.0;
    }
    let mult = lang.map(|l| l.mem_multiplier()).unwrap_or(1.0);
    (declared_mb as f64) * mult
}

pub fn enforced_memory_mb(declared_mb: i64, lang: Option<Language>) -> i64 {
    if declared_mb <= 0 {
        return declared_mb;
    }
    let headroom = lang.map(|l| l.mem_headroom_mb()).unwrap_or(0);
    (mem_limit_mb(declared_mb, lang) as i64) + headroom
}

pub fn over_memory_limit(declared_mb: i64, peak_mb: f64, lang: Option<Language>) -> bool {
    if declared_mb <= 0 {
        return false;
    }
    peak_mb > mem_limit_mb(declared_mb, lang) + RSS_SLACK_MB
}

pub fn memory_note(declared_mb: i64, lang: Option<Language>) -> String {
    let Some(l) = lang else {
        return String::new();
    };
    let mult = l.mem_multiplier();
    if (mult - 1.0).abs() < f64::EPSILON {
        return String::new();
    }
    let mult_str = if mult.fract() == 0.0 {
        format!("{:.0}", mult)
    } else {
        format!("{}", mult)
    };
    format!(
        " (allowance for {} x{} = {:.0}MB)",
        l.as_str(),
        mult_str,
        mem_limit_mb(declared_mb, Some(l))
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_language_memory_allowances() {
        assert_eq!(mem_limit_mb(64, Some(Language::Cpp)), 64.0);
        assert_eq!(enforced_memory_mb(64, Some(Language::Cpp)), 64);

        assert_eq!(mem_limit_mb(64, Some(Language::Python)), 160.0);
        assert_eq!(enforced_memory_mb(64, Some(Language::Python)), 224);

        assert_eq!(mem_limit_mb(64, Some(Language::Java)), 192.0);
        assert_eq!(enforced_memory_mb(64, Some(Language::Java)), 704);

        assert!(!over_memory_limit(64, 161.0, Some(Language::Python)));
        assert!(over_memory_limit(64, 161.1, Some(Language::Python)));
        assert_eq!(
            memory_note(64, Some(Language::Python)),
            " (allowance for python x2.5 = 160MB)"
        );
        assert_eq!(memory_note(64, Some(Language::Cpp)), "");
    }
}
