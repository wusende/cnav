// 可选的项目书签索引兜底（Rust 直读，无子进程）。
// 数据源优先级：
//   1. CNAV_PROJECTS=<path>（显式指定；设为空 / off / none 可禁用）
//   2. $XDG_CONFIG_HOME/cnav/projects.yaml（默认 ~/.config/cnav/projects.yaml）
//   3. 兼容旧路径 ~/.agents/resources/projects.yaml（存在则自动使用）
// 文件是 { 项目名: { path, what, tags } } 的 YAML；只把能 cd 的目录当候选。
// 搜索语义：tier 0 名字精确 > 1 名字前缀 > 2 名字包含 > 3 what/tags 包含。

use std::path::{Component, Path, PathBuf};
use std::sync::{LazyLock, Mutex};
use std::time::SystemTime;

use anyhow::{Context, Result, bail};
use serde::Deserialize;
use serde_yaml_ng::{Mapping, Value};

#[derive(Debug, Clone, PartialEq)]
pub struct Project {
    /// 项目名（跳转标识）
    pub id: String,
    pub name: String,
    pub summary: String,
    pub score: f64,
    /// 展开过 ~ 的本地目录路径；缺失（无 path 字段）则不可跳转
    pub path: Option<PathBuf>,
}

#[derive(Debug, Clone, Deserialize)]
struct YamlEntry {
    #[serde(default)]
    path: String,
    #[serde(default)]
    what: String,
    #[serde(default)]
    tags: Vec<String>,
}

fn xdg_config_home() -> PathBuf {
    std::env::var("XDG_CONFIG_HOME")
        .ok()
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| crate::walk::home_dir().join(".config"))
}

fn default_index_path() -> PathBuf {
    xdg_config_home().join("cnav/projects.yaml")
}

fn legacy_index_path() -> PathBuf {
    crate::walk::home_dir().join(".agents/resources/projects.yaml")
}

fn env_projects_setting() -> Option<String> {
    std::env::var("CNAV_PROJECTS")
        .ok()
        .or_else(|| crate::config::get("projects"))
}

fn env_disabled(setting: &str) -> bool {
    let s = setting.trim();
    s.is_empty() || s.eq_ignore_ascii_case("off") || s.eq_ignore_ascii_case("none")
}

/// 当前生效的索引路径（配置了或文件实际存在时）；未配置且无文件则 None。
pub fn index_path() -> Option<PathBuf> {
    if let Some(setting) = env_projects_setting() {
        if env_disabled(&setting) {
            return None;
        }
        return Some(expand_home(setting.trim()));
    }
    let default = default_index_path();
    if default.is_file() {
        return Some(default);
    }
    let legacy = legacy_index_path();
    if legacy.is_file() {
        return Some(legacy);
    }
    None
}

/// 展示/doctor 用路径：优先实际生效的路径，否则默认通用路径。
pub fn state_file() -> PathBuf {
    index_path().unwrap_or_else(default_index_path)
}

/// 是否显式配置了索引（即使文件不存在）。用于 doctor 区分「未配置」与「配置错误」。
pub fn configured() -> bool {
    if let Some(setting) = env_projects_setting() {
        return !env_disabled(&setting);
    }
    index_path().is_some()
}

pub fn available() -> bool {
    index_path().is_some_and(|p| p.is_file())
}

/// 展开开头的 ~ (~/x 或裸 ~)
fn expand_home_with(p: &str, home: &Path) -> PathBuf {
    if p == "~" {
        return home.to_path_buf();
    }
    p.strip_prefix("~/").map_or_else(
        || {
            p.strip_prefix("~\\")
                .map_or_else(|| PathBuf::from(p), |rest| home.join(rest))
        },
        |rest| home.join(rest),
    )
}

fn expand_home(p: &str) -> PathBuf {
    expand_home_with(p, &crate::walk::home_dir())
}

/// 命中分层：0 精确 / 1 前缀 / 2 名字包含 / 3 what 或 tags 包含
fn score_entry(name: &str, what: &str, tags: &[String], q: &str) -> Option<f64> {
    let qlc = q.to_lowercase();
    if qlc.is_empty() {
        return Some(0.0); // 空查询 = 全列（调用方约定）
    }
    let nlc = name.to_lowercase();
    if nlc == qlc {
        Some(120.0)
    } else if nlc.starts_with(&qlc) {
        Some(110.0)
    } else if nlc.contains(&qlc) {
        Some(100.0)
    } else if what.to_lowercase().contains(&qlc) {
        Some(60.0)
    } else if tags.iter().any(|t| t.to_lowercase().contains(&qlc)) {
        Some(50.0)
    } else {
        None
    }
}

/// 管理命令展示用的单条项目记录（保留不存在的路径，方便清理/修正）。
#[derive(Debug, Clone)]
pub struct ProjectRecord {
    pub name: String,
    pub path: Option<PathBuf>,
    pub path_raw: String,
    pub summary: String,
    pub tags: Vec<String>,
    pub exists: bool,
}

fn key(s: &str) -> Value {
    Value::String(s.to_string())
}

fn get_str(m: &Mapping, k: &str) -> String {
    m.get(key(k))
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string()
}

fn get_tags(m: &Mapping) -> Vec<String> {
    m.get(key("tags"))
        .and_then(Value::as_sequence)
        .map(|seq| {
            seq.iter()
                .filter_map(Value::as_str)
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default()
}

fn load_mapping(path: &Path) -> Result<Mapping> {
    if !path.is_file() {
        return Ok(Mapping::new());
    }
    let raw = std::fs::read_to_string(path).context("failed to read project index")?;
    if raw.trim().is_empty() {
        return Ok(Mapping::new());
    }
    let value: Value = serde_yaml_ng::from_str(&raw).context("project index is not valid YAML")?;
    match value {
        Value::Mapping(m) => Ok(m),
        Value::Null => Ok(Mapping::new()),
        _ => bail!("project index top level must be a mapping (name: {{ path, what, tags }})"),
    }
}

fn serialize_mapping(map: &Mapping) -> Result<String> {
    serde_yaml_ng::to_string(&Value::Mapping(map.clone()))
        .context("failed to serialize project index")
}

/// Extract a top-level block mapping key from a line. Handles single/double
/// quoted keys (which may contain `:`) and plain keys (the separator is the
/// last `:` on a block header line). Returns None for inline/flow entries so
/// callers fall back to full serialization instead of duplicating blocks.
fn yaml_key(line: &str) -> Option<String> {
    if line.is_empty() || line.starts_with(char::is_whitespace) || line.starts_with('#') {
        return None;
    }
    let key = if let Some(rest) = line.strip_prefix('\'') {
        let mut key = String::new();
        let mut chars = rest.chars();
        let mut closed = false;
        while let Some(c) = chars.next() {
            if c == '\'' {
                let mut look = chars.clone();
                if look.next() == Some('\'') {
                    key.push('\'');
                    chars = look;
                } else {
                    closed = true;
                    break;
                }
            } else {
                key.push(c);
            }
        }
        if !closed {
            return None;
        }
        let after = chars.as_str().trim_start().strip_prefix(':')?.trim();
        if !after.is_empty() && !after.starts_with('#') {
            return None;
        }
        key
    } else if let Some(rest) = line.strip_prefix('"') {
        let mut key = String::new();
        let mut chars = rest.chars();
        let mut closed = false;
        while let Some(c) = chars.next() {
            if c == '\\' {
                let esc = chars.next()?;
                match esc {
                    'n' => key.push('\n'),
                    'r' => key.push('\r'),
                    't' => key.push('\t'),
                    '"' => key.push('"'),
                    '\\' => key.push('\\'),
                    '/' => key.push('/'),
                    '0' => key.push('\0'),
                    // Unknown escapes make the line unparseable for preservation;
                    // fall back to full serialization rather than guessing.
                    _ => return None,
                }
            } else if c == '"' {
                closed = true;
                break;
            } else {
                key.push(c);
            }
        }
        if !closed {
            return None;
        }
        let after = chars.as_str().trim_start().strip_prefix(':')?.trim();
        if !after.is_empty() && !after.starts_with('#') {
            return None;
        }
        key
    } else {
        let (key, rest) = line.rsplit_once(':')?;
        let key = key.trim();
        if key.is_empty() {
            return None;
        }
        let rest = rest.trim();
        if !rest.is_empty() && !rest.starts_with('#') {
            return None;
        }
        key.to_string()
    };
    Some(key)
}

/// 尽量保留原 YAML 中未修改条目的注释/排版：按顶层块复用原文，只替换变化的块。
/// 仅当原文件的每个顶层键都精确识别为唯一块时才启用；否则整份重写，避免重复/丢块。
fn preserve_blocks(text: &str, old: &Mapping, new: &Mapping) -> Option<String> {
    let lines: Vec<&str> = text.lines().collect();
    let mut starts: Vec<(usize, String)> = Vec::new();
    for (i, line) in lines.iter().enumerate() {
        if let Some(k) = yaml_key(line) {
            starts.push((i, k));
        }
    }
    if starts.is_empty() || starts.len() != old.len() {
        return None;
    }
    let mut old_keys: std::collections::HashSet<String> = std::collections::HashSet::new();
    for k in old.keys() {
        let name = k.as_str()?;
        if !old_keys.insert(name.to_string()) {
            return None;
        }
    }
    let mut seen_keys: std::collections::HashSet<String> = std::collections::HashSet::new();
    for (_, k) in &starts {
        if !old_keys.contains(k) || !seen_keys.insert(k.clone()) {
            return None;
        }
    }
    let mut out = String::new();
    let first_start = starts[0].0;
    for line in &lines[..first_start] {
        out.push_str(line);
        out.push('\n');
    }
    let mut emitted: std::collections::HashSet<String> = std::collections::HashSet::new();
    for (idx, (start, key)) in starts.iter().enumerate() {
        let end = starts.get(idx + 1).map(|(i, _)| *i).unwrap_or(lines.len());
        let Some(new_value) = new.get(Value::String(key.clone())) else {
            continue;
        };
        emitted.insert(key.clone());
        let old_value = old.get(Value::String(key.clone()));
        if old_value == Some(new_value) {
            for line in &lines[*start..end] {
                out.push_str(line);
                out.push('\n');
            }
        } else {
            let mut single = Mapping::new();
            single.insert(Value::String(key.clone()), new_value.clone());
            let block = serde_yaml_ng::to_string(&Value::Mapping(single)).ok()?;
            out.push_str(&block);
            if !block.ends_with('\n') {
                out.push('\n');
            }
        }
    }
    for (k, v) in new {
        let Some(key) = k.as_str() else { continue };
        if emitted.contains(key) {
            continue;
        }
        let mut single = Mapping::new();
        single.insert(Value::String(key.to_string()), v.clone());
        let block = serde_yaml_ng::to_string(&Value::Mapping(single)).ok()?;
        out.push_str(&block);
        if !block.ends_with('\n') {
            out.push('\n');
        }
    }
    Some(out)
}

fn save_mapping(path: &Path, map: &Mapping) -> Result<()> {
    let old_text = std::fs::read_to_string(path).ok();
    let preserved = old_text.as_deref().and_then(|text| {
        let old: Value = serde_yaml_ng::from_str(text).ok()?;
        let old_map = old.as_mapping()?;
        preserve_blocks(text, old_map, map)
    });
    let raw = match preserved {
        Some(raw) => raw,
        None => serialize_mapping(map)?,
    };
    // 兼容旧索引可能被外部工具重建：写前留一份 .bak，且不改变原文件权限。
    if is_legacy_index(path) && path.is_file() {
        let _ = std::fs::copy(path, path.with_extension("yaml.bak"));
    }
    crate::fsutil::write_atomic(path, raw.as_bytes(), true)
        .context("failed to write project index")?;
    if let Ok(mut cache) = ENTRIES_CACHE.lock() {
        *cache = None;
    }
    Ok(())
}

/// 当前路径是否是兼容旧位置（~/.agents/resources/projects.yaml）。
pub fn is_legacy_index(path: &Path) -> bool {
    path == legacy_index_path()
}

/// 是否通过 CNAV_PROJECTS=off/none/空 显式禁用了项目索引。
pub fn disabled() -> bool {
    env_projects_setting().is_some_and(|s| env_disabled(&s))
}

fn clean_path(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn resolve_existing_dir(arg: Option<&str>) -> Result<PathBuf> {
    let Some(arg) = arg else {
        return Ok(crate::walk::current_cwd());
    };
    let arg = arg.trim();
    if arg.is_empty() {
        bail!("path cannot be empty");
    }
    let expanded = if arg == "~" || arg.starts_with("~/") || arg.starts_with("~\\") {
        expand_home(arg)
    } else {
        PathBuf::from(arg)
    };
    let abs = if expanded.is_absolute() {
        expanded
    } else {
        crate::walk::current_cwd().join(expanded)
    };
    let abs = clean_path(&abs);
    if !abs.is_dir() {
        bail!("directory does not exist: {}", abs.display());
    }
    Ok(abs)
}

fn store_path(abs: &Path) -> String {
    let home = crate::walk::home_dir();
    if let Ok(rel) = abs.strip_prefix(&home) {
        if !rel.as_os_str().is_empty() {
            return format!("~/{}", rel.to_string_lossy().replace('\\', "/"));
        }
    }
    abs.to_string_lossy().replace('\\', "/")
}

/// 当前/默认项目索引文件（add/remove 用）；显式禁用时返回错误。
pub fn writable_index_path() -> Result<PathBuf> {
    if let Some(setting) = env_projects_setting() {
        if env_disabled(&setting) {
            bail!(
                "project index is disabled (CNAV_PROJECTS={}); set a file path to manage projects",
                setting
            );
        }
        return Ok(expand_home(setting.trim()));
    }
    Ok(index_path().unwrap_or_else(default_index_path))
}

/// 读取索引里的所有条目（含路径已失效的），按名字排序；用于 `cnav projects list`。
pub fn project_records(path: &Path) -> Result<Vec<ProjectRecord>> {
    let map = load_mapping(path)?;
    let mut out = Vec::new();
    for (k, v) in map {
        let Some(name) = k.as_str() else { continue };
        let Some(entry) = v.as_mapping() else {
            continue;
        };
        let path_raw = get_str(entry, "path");
        let path = (!path_raw.is_empty()).then(|| expand_home(&path_raw));
        let exists = path.as_ref().is_some_and(|p| p.is_dir());
        out.push(ProjectRecord {
            name: name.to_string(),
            path,
            path_raw,
            summary: get_str(entry, "what"),
            tags: get_tags(entry),
            exists,
        });
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(out)
}

/// 新增或更新项目（保留条目里其他字段）。返回 (索引路径, 目录路径, 是否已存在)。
pub fn add_project(
    name: &str,
    path_arg: Option<&str>,
    what: Option<&str>,
    tags: Option<Vec<String>>,
) -> Result<(PathBuf, PathBuf, bool)> {
    let name = name.trim();
    if name.is_empty() {
        bail!("project name cannot be empty");
    }
    if name.contains('\n') || name.contains('\r') {
        bail!("project name cannot contain a newline");
    }
    if name.chars().any(char::is_control) {
        bail!("project name cannot contain control characters");
    }
    let index = writable_index_path()?;
    let _lock = crate::fsutil::lock_exclusive(&index).context("failed to lock project index")?;
    let mut map = load_mapping(&index)?;
    let key_name = key(name);
    let existed = map.contains_key(&key_name);
    let mut entry = match map.get(&key_name) {
        Some(Value::Mapping(m)) => m.clone(),
        Some(_) => bail!("project \"{name}\" already exists but is not a mapping; not modified"),
        None => Mapping::new(),
    };
    // 更新已有项目且未传路径时保留原 path；新增/显式传路径才解析并写入。
    let abs = match path_arg {
        Some(arg) => {
            let abs = resolve_existing_dir(Some(arg))?;
            entry.insert(key("path"), Value::String(store_path(&abs)));
            abs
        }
        None => {
            let existing_raw = entry
                .get(key("path"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            match existing_raw {
                Some(raw) => expand_home(raw),
                None => {
                    let abs = resolve_existing_dir(None)?;
                    entry.insert(key("path"), Value::String(store_path(&abs)));
                    abs
                }
            }
        }
    };
    if let Some(w) = what {
        entry.insert(key("what"), Value::String(w.trim().to_string()));
    } else if !entry.contains_key(key("what")) {
        entry.insert(key("what"), Value::String(String::new()));
    }
    if let Some(tags) = tags {
        let tags: Vec<String> = tags
            .into_iter()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        entry.insert(
            key("tags"),
            Value::Sequence(tags.into_iter().map(Value::String).collect()),
        );
    }
    map.insert(key_name, Value::Mapping(entry));
    save_mapping(&index, &map)?;
    Ok((index, abs, existed))
}

/// 从索引删除项目。返回索引路径。
pub fn remove_project(name: &str) -> Result<PathBuf> {
    let name = name.trim();
    if name.is_empty() {
        bail!("project name cannot be empty");
    }
    let index = writable_index_path()?;
    let _lock = crate::fsutil::lock_exclusive(&index).context("failed to lock project index")?;
    let mut map = load_mapping(&index)?;
    if map.remove(key(name)).is_none() {
        bail!("project does not exist: {name}");
    }
    save_mapping(&index, &map)?;
    Ok(index)
}

/// 兼容旧接口：按 id（=项目名）取路径。数据已在 Project.path 里，通常直接用。
#[allow(dead_code)]
pub fn project_path(id: &str) -> Result<Option<PathBuf>> {
    Ok(find_projects_from(&state_file(), id)?
        .into_iter()
        .find(|p| p.name == id)
        .and_then(|p| p.path))
}

/// 读索引并按查询打分。未配置/无文件返回空列表；空文件也是合法的空索引。
pub fn find_projects(q: &str) -> Result<Vec<Project>> {
    let Some(path) = index_path() else {
        return Ok(Vec::new());
    };
    if !path.is_file() {
        return Ok(Vec::new());
    }
    find_projects_from(&path, q)
}

type EntriesCache = (PathBuf, u64, Option<SystemTime>, Vec<(String, YamlEntry)>);
static ENTRIES_CACHE: LazyLock<Mutex<Option<EntriesCache>>> = LazyLock::new(|| Mutex::new(None));

fn load_entries(path: &Path) -> Result<Vec<(String, YamlEntry)>> {
    let meta = std::fs::metadata(path).context("failed to read project index")?;
    let size = meta.len();
    let modified = meta.modified().ok();
    if let Ok(cache) = ENTRIES_CACHE.lock() {
        if let Some((p, s, m, entries)) = cache.as_ref() {
            if p == path && *s == size && *m == modified {
                return Ok(entries.clone());
            }
        }
    }
    let raw = std::fs::read_to_string(path).context("failed to read project index")?;
    if raw.trim().is_empty() {
        return Ok(Vec::new());
    }
    let value: Value = serde_yaml_ng::from_str(&raw).context("project index is not valid YAML")?;
    let map = match value {
        Value::Mapping(m) => m,
        Value::Null => Mapping::new(),
        _ => bail!("project index top level must be a mapping (name: {{ path, what, tags }})"),
    };
    // Parse entries leniently like `projects list`: one malformed/scalar entry
    // must not disable lookup for all the valid projects.
    let mut entries: Vec<(String, YamlEntry)> = Vec::with_capacity(map.len());
    for (k, v) in &map {
        let Some(name) = k.as_str() else { continue };
        let Some(entry) = v.as_mapping() else {
            continue;
        };
        entries.push((
            name.to_string(),
            YamlEntry {
                path: get_str(entry, "path"),
                what: get_str(entry, "what"),
                tags: get_tags(entry),
            },
        ));
    }
    if let Ok(mut cache) = ENTRIES_CACHE.lock() {
        *cache = Some((path.to_path_buf(), size, modified, entries.clone()));
    }
    Ok(entries)
}

pub fn find_projects_from(path: &Path, q: &str) -> Result<Vec<Project>> {
    let entries = load_entries(path)?;
    let mut projects: Vec<Project> = entries
        .into_iter()
        .map(|(name, e)| {
            let score = score_entry(&name, &e.what, &e.tags, q).unwrap_or(0.0);
            Project {
                id: name.clone(),
                summary: e.what.trim().to_string(),
                path: (!e.path.trim().is_empty()).then(|| expand_home(e.path.trim())),
                name,
                score,
            }
        })
        // 先按分数筛再 stat：不命中的条目不必确认目录还在（每次 TAB 补全都会走到这里）
        .filter(|p| q.is_empty() || p.score > 0.0)
        .filter(|p| p.path.as_ref().is_some_and(|d| d.is_dir()))
        .collect();
    projects.sort_by(|a, b| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then(a.name.cmp(&b.name))
    });
    Ok(projects)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn unique_temp(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "cnav-projects-test-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn fixture() -> (PathBuf, PathBuf) {
        let dir = unique_temp("fixture");
        let proj = dir.join("watch-proj");
        fs::create_dir_all(&proj).unwrap();
        let p = proj.to_string_lossy().replace('\\', "/");
        let yaml = format!(
            r#"
watch-proj:
  path: "{p}"
  what: "手机端表单渲染研究"
  tags: [watch, form]
wa:
  path: "{p}"
  what: "另一个项目"
nopath:
  what: "没有 path 字段"
gone:
  path: "{}/gone"
  what: "目录已删"
"#,
            dir.to_string_lossy().replace('\\', "/")
        );
        let f = dir.join("projects.yaml");
        fs::write(&f, yaml).unwrap();
        (dir, f)
    }

    #[test]
    fn parse_score_and_filter() {
        let (dir, f) = fixture();
        let ps = find_projects_from(&f, "watch").unwrap();
        assert_eq!(ps.len(), 1, "只该命中 watch-proj: {ps:?}");
        assert_eq!(ps[0].name, "watch-proj");
        assert_eq!(ps[0].score, 110.0); // 前缀命中
        let ps = find_projects_from(&f, "form").unwrap(); // tags 命中
        assert_eq!(ps.len(), 1);
        assert_eq!(ps[0].score, 50.0);
        let ps = find_projects_from(&f, "表单").unwrap(); // what 命中
        assert_eq!(ps.len(), 1);
        assert_eq!(ps[0].score, 60.0);
        let all = find_projects_from(&f, "").unwrap();
        assert_eq!(all.len(), 2); // nopath / gone 被剔除
        assert!(all.iter().all(|p| p.name != "nopath" && p.name != "gone"));
        let _ = fs::remove_file(&f);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn empty_index_is_valid() {
        let dir = unique_temp("empty");
        let f = dir.join("projects.yaml");
        fs::write(&f, "  \n").unwrap();
        assert!(find_projects_from(&f, "x").unwrap().is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn preserve_unchanged_blocks_and_comments() {
        let text = "# top comment\na:\n  path: /tmp/a\n  extra: keep # inline\n# between\nb:\n  path: /tmp/b\n";
        let old: Value = serde_yaml_ng::from_str(text).unwrap();
        let old_map = old.as_mapping().unwrap();
        let mut new = old_map.clone();
        let b_key = Value::String("b".to_string());
        let mut b = new.get(&b_key).unwrap().as_mapping().unwrap().clone();
        b.insert(Value::String("what".into()), Value::String("new".into()));
        new.insert(b_key, Value::Mapping(b));
        let out = preserve_blocks(text, old_map, &new).unwrap();
        assert!(out.contains("# top comment"));
        assert!(out.contains("extra: keep # inline"));
        assert!(out.contains("# between"));
        assert!(out.contains("what: new"));
    }

    #[test]
    fn expand_tilde() {
        let home = Path::new("/home/example");
        assert_eq!(
            expand_home_with("~/x", home),
            PathBuf::from("/home/example/x")
        );
        assert_eq!(expand_home_with("~", home), PathBuf::from("/home/example"));
        assert_eq!(expand_home_with("/abs/x", home), PathBuf::from("/abs/x"));
    }
}
