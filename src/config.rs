// 可选配置文件：$XDG_CONFIG_HOME/cnav/config.toml（或 CNAV_CONFIG 指定）。
// 使用简单的 key = value 子集，避免为少量配置引入完整 TOML 依赖。
// 优先级由调用方实现：CLI > 环境变量 > 配置文件 > 默认值。

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::LazyLock;

static CONFIG: LazyLock<HashMap<String, String>> = LazyLock::new(load);

pub fn path() -> PathBuf {
    if let Ok(p) = std::env::var("CNAV_CONFIG") {
        if !p.trim().is_empty() {
            return PathBuf::from(p);
        }
    }
    let base = std::env::var("XDG_CONFIG_HOME")
        .ok()
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| crate::walk::home_dir().join(".config"));
    base.join("cnav/config.toml")
}

pub fn get(key: &str) -> Option<String> {
    CONFIG.get(&key.to_ascii_lowercase()).cloned()
}

fn strip_inline_comment(value: &str) -> &str {
    let bytes = value.as_bytes();
    for (i, b) in bytes.iter().enumerate() {
        if *b == b'#' && (i == 0 || bytes[i - 1].is_ascii_whitespace()) {
            return &value[..i];
        }
    }
    value
}

fn unquote(value: &str) -> String {
    let v = value.trim();
    if v.len() >= 2 {
        let first = v.chars().next().unwrap();
        let last = v.chars().last().unwrap();
        if (first == '"' && last == '"') || (first == '\'' && last == '\'') {
            return v[1..v.len() - 1].to_string();
        }
    }
    v.to_string()
}

fn parse(text: &str) -> HashMap<String, String> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut map = HashMap::new();
    let mut section = String::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            section = line[1..line.len() - 1].trim().to_ascii_lowercase();
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim().to_ascii_lowercase();
        if key.is_empty() {
            continue;
        }
        let key = if section.is_empty() || section == "cnav" {
            key
        } else {
            format!("{section}.{key}")
        };
        let value = unquote(strip_inline_comment(value).trim());
        map.insert(key, value);
    }
    map
}

fn load() -> HashMap<String, String> {
    let p = path();
    std::fs::read_to_string(p)
        .ok()
        .map(|s| parse(&s))
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_flat_config_and_comments() {
        let m = parse(
            r#"
# comment
theme = "mono"   # inline
accent = '#60A5FA'
depth = 6
projects = off
"#,
        );
        assert_eq!(m.get("theme").map(String::as_str), Some("mono"));
        assert_eq!(m.get("accent").map(String::as_str), Some("#60A5FA"));
        assert_eq!(m.get("depth").map(String::as_str), Some("6"));
        assert_eq!(m.get("projects").map(String::as_str), Some("off"));
    }

    #[test]
    fn strips_utf8_bom_before_first_key() {
        let m = parse("\u{feff}search_base = \"home\"\ndepth = 2\n");
        assert_eq!(m.get("search_base").map(String::as_str), Some("home"));
        assert_eq!(m.get("depth").map(String::as_str), Some("2"));
    }
}
