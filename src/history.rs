// 常用目录记忆（frecency）。本地小 JSON：{ 绝对路径: { count, last } }。
// 半衰 7 天的衰减 + 频次，让常去的目录在同分层里浮到最前，接近零等待。
// 并发安全：保存时用 flock 串行化，并按「本次增量」合并磁盘上的最新数据，避免两个终端互相覆盖。

use std::borrow::Cow;
use std::collections::HashMap;
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

const HALF_LIFE_DAYS: f64 = 7.0;
const MAX_ENTRIES: usize = 500;
const HISTORY_VERSION: u32 = 1;
const BYTES_KEY_PREFIX: &str = "\u{1f}cnav-bytes:";

/// 历史 JSON 的 key 必须是 UTF-8；非 UTF-8 路径用可逆的十六进制编码，
/// 避免多个非法字节路径在 lossy 字符串下撞键。
pub fn path_key(path: &Path) -> Cow<'_, str> {
    if let Some(s) = path.to_str() {
        return Cow::Borrowed(s);
    }
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        let mut s = String::from(BYTES_KEY_PREFIX);
        for b in path.as_os_str().as_bytes() {
            let _ = write!(s, "{b:02x}");
        }
        Cow::Owned(s)
    }
    #[cfg(not(unix))]
    {
        Cow::Owned(path.to_string_lossy().into_owned())
    }
}

fn path_from_key(key: &str) -> Option<PathBuf> {
    #[cfg(unix)]
    {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;
        let hex = key.strip_prefix(BYTES_KEY_PREFIX)?;
        if hex.len() % 2 != 0 {
            return None;
        }
        let mut bytes = Vec::with_capacity(hex.len() / 2);
        let chars: Vec<char> = hex.chars().collect();
        for pair in chars.chunks(2) {
            let hi = pair[0].to_digit(16)?;
            let lo = pair[1].to_digit(16)?;
            bytes.push((hi as u8) << 4 | lo as u8);
        }
        Some(PathBuf::from(OsString::from_vec(bytes)))
    }
    #[cfg(not(unix))]
    {
        key.strip_prefix(BYTES_KEY_PREFIX)?;
        Some(PathBuf::from(key))
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Entry {
    count: u32,
    last: u64, // unix 秒
}

#[derive(Debug, Serialize, Deserialize)]
struct HistoryFile {
    version: u32,
    entries: HashMap<String, Entry>,
}

#[derive(Debug, Clone, Default)]
pub struct History {
    map: HashMap<String, Entry>,
    /// 加载时的基线，用于计算本次记录的增量（save 时与磁盘最新内容合并）
    base: HashMap<String, Entry>,
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// 解析历史文件：兼容 v0（裸 map）和 v1（`{version, entries}`）封装。
fn parse_history(s: &str) -> Option<HashMap<String, Entry>> {
    if let Ok(file) = serde_json::from_str::<HistoryFile>(s) {
        if file.version >= 1 {
            return Some(file.entries);
        }
    }
    serde_json::from_str::<HashMap<String, Entry>>(s).ok()
}

/// 供打分循环复用：一次取 now，万级候选不再逐个读时钟。
pub fn now_secs_pub() -> u64 {
    now_secs()
}

impl History {
    pub fn state_file() -> PathBuf {
        let base = std::env::var("XDG_STATE_HOME")
            .ok()
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| crate::walk::home_dir().join(".local/state"));
        base.join("cnav/history.json")
    }

    pub fn load() -> Self {
        Self::load_from(&Self::state_file())
    }

    pub fn load_from(path: &Path) -> Self {
        match fs::read_to_string(path) {
            Ok(s) => match parse_history(&s) {
                Some(map) => Self {
                    base: map.clone(),
                    map,
                },
                None => {
                    // 解析失败：把坏文件改名备份，避免下次 save 直接覆盖清空历史
                    let bad = path.with_extension(format!("json.bad-{}", now_secs()));
                    let _ = fs::rename(path, bad);
                    Self::default()
                }
            },
            Err(_) => Self::default(),
        }
    }

    #[allow(dead_code)] // convenience API for tests/external reuse
    pub fn record(&mut self, abs: &str) {
        self.record_key(abs.to_string());
    }

    /// 按原始路径记录；非 UTF-8 字节会编码成可逆 key。
    pub fn record_path(&mut self, path: &Path) {
        self.record_key(path_key(path).into_owned());
    }

    fn record_key(&mut self, key: String) {
        let e = self.map.entry(key).or_insert(Entry { count: 0, last: 0 });
        e.count = e.count.saturating_add(1);
        e.last = now_secs();
    }

    pub fn save(&mut self) -> std::io::Result<()> {
        self.save_to(&Self::state_file())
    }

    pub fn save_to(&mut self, path: &Path) -> std::io::Result<()> {
        // 所在目录由 lock_exclusive 按需创建；目录已存在时只花一次 stat
        let _lock = crate::fsutil::lock_exclusive(path)?;

        // 读取磁盘上的最新 map（支持旧版裸 map 与新版带 version 的封装），与本次增量合并；
        // 若磁盘文件损坏，先备份再继续，不能静默覆盖丢失历史。
        let mut merged: HashMap<String, Entry> = match fs::read_to_string(path) {
            Ok(s) => match parse_history(&s) {
                Some(map) => map,
                None => {
                    if !s.trim().is_empty() {
                        let bad = path.with_extension(format!(
                            "json.bad-{}-{}",
                            now_secs(),
                            std::process::id()
                        ));
                        let _ = fs::rename(path, bad);
                    }
                    HashMap::new()
                }
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => HashMap::new(),
            Err(e) => return Err(e),
        };
        for (p, e) in &self.map {
            let base_count = self.base.get(p).map(|b| b.count).unwrap_or(0);
            let delta = e.count.saturating_sub(base_count);
            if delta > 0 {
                let slot = merged
                    .entry(p.clone())
                    .or_insert(Entry { count: 0, last: 0 });
                slot.count = slot.count.saturating_add(delta);
                slot.last = slot.last.max(e.last);
            }
        }

        // 超上限只留最近使用的
        let mut items: Vec<(String, Entry)> = merged.into_iter().collect();
        if items.len() > MAX_ENTRIES {
            items.sort_by_key(|a| std::cmp::Reverse(a.1.last));
            items.truncate(MAX_ENTRIES);
        }
        let map: HashMap<String, Entry> = items.into_iter().collect();
        let envelope = HistoryFile {
            version: HISTORY_VERSION,
            entries: map,
        };

        let data = serde_json::to_vec(&envelope)?;
        // 不 fsync：这是每次跳转都会走的路径，fsync 占了直跳耗时的大头；
        // 断电最多丢最后一次计数，下次到访补回来即可。rename 仍是原子的，文件不会写坏。
        let res = crate::fsutil::write_atomic(path, &data, false);
        if res.is_ok() {
            // 保存成功后更新基准：同一实例再次 save 不会重复累加本次增量
            self.base = self.map.clone();
        }
        res // 原子替换
    }

    /// frecency 分数 ×100 取整：count × 2^(-age/半衰)。越大越靠前，0 = 没去过。
    pub fn frec_key(&self, abs: &str) -> u32 {
        self.frec_key_at(abs, now_secs())
    }

    #[allow(dead_code)] // convenience API for tests/external reuse
    pub fn frec_key_path(&self, path: &Path) -> u32 {
        self.frec_key_path_at(path, now_secs())
    }

    pub fn frec_key_path_at(&self, path: &Path, now: u64) -> u32 {
        self.frec_key_at(&path_key(path), now)
    }

    /// now 由调用方传入的版本，打分循环里只取一次时钟
    pub fn frec_key_at(&self, abs: &str, now: u64) -> u32 {
        let Some(e) = self.map.get(abs) else {
            return 0;
        };
        let age_days = now.saturating_sub(e.last) as f64 / 86400.0;
        let score = e.count as f64 * 0.5f64.powf(age_days / HALF_LIFE_DAYS) * 100.0;
        score.min(u32::MAX as f64) as u32
    }

    /// 供打分循环快速判断：没有历史记录时不必拼绝对路径查询 frecency。
    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }

    /// 历史目录里 basename（小写）以前缀命中且目录仍存在的，按 frec 降序最多 n 个 —— TAB 补全用。
    pub fn basenames_starting_with(&self, prefix_lc: &str, n: usize) -> Vec<String> {
        let now = now_secs();
        let mut v: Vec<(u32, String, String)> = self
            .map
            .keys()
            .filter_map(|abs| {
                let path = path_from_key(abs).unwrap_or_else(|| PathBuf::from(abs));
                let bn = path.file_name()?.to_string_lossy().into_owned();
                // 先比前缀再 stat：只有命中的那几条才需要确认目录还在
                if !bn.to_lowercase().starts_with(prefix_lc) {
                    return None;
                }
                path.is_dir()
                    .then(|| (self.frec_key_at(abs, now), bn, abs.clone()))
            })
            .collect();
        v.sort_by(|a, b| {
            b.0.cmp(&a.0)
                .then(a.1.to_lowercase().cmp(&b.1.to_lowercase()))
                .then(a.2.cmp(&b.2))
        });
        let mut seen = std::collections::HashSet::new();
        v.into_iter()
            .filter(|(_, bn, _)| seen.insert(bn.clone()))
            .take(n)
            .map(|(_, bn, _)| bn)
            .collect()
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.map.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unique_path(tag: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "cnav-test-history-{tag}-{}-{}.json",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ))
    }

    #[test]
    fn record_and_frec_decay() {
        let mut h = History::default();
        h.record("/tmp/a");
        h.record("/tmp/a");
        assert_eq!(h.frec_key("/tmp/a"), 200);
        assert_eq!(h.frec_key("/tmp/never"), 0);
    }

    #[test]
    fn roundtrip_and_cap() {
        let path = unique_path("cap");
        let mut h = History::default();
        for i in 0..600 {
            h.record(&format!("/tmp/dir-{i}"));
        }
        // 前 100 条拨回昨天：cap 截断时确定性地先丢这批
        let yesterday = now_secs() - 86400;
        for i in 0..100 {
            if let Some(e) = h.map.get_mut(&format!("/tmp/dir-{i}")) {
                e.last = yesterday;
            }
        }
        h.save_to(&path).unwrap();
        assert_eq!(h.len(), 600);
        let h2 = History::load_from(&path);
        assert_eq!(h2.len(), MAX_ENTRIES);
        assert!(h2.frec_key("/tmp/dir-599") > 0);
        assert_eq!(h2.frec_key("/tmp/dir-0"), 0);
        let _ = fs::remove_file(&path);
        let _ = fs::remove_file(path.with_extension("json.lock"));
    }

    #[test]
    fn concurrent_increment_merge() {
        let path = unique_path("merge");
        // 初始磁盘状态：x 访问过 1 次
        let mut seed = History::default();
        seed.record("/tmp/x");
        seed.save_to(&path).unwrap();
        let mut a = History::load_from(&path);
        let mut b = History::load_from(&path);
        a.record("/tmp/x");
        b.record("/tmp/x");
        a.record("/tmp/a-only");
        b.record("/tmp/b-only");
        a.save_to(&path).unwrap();
        b.save_to(&path).unwrap();
        let final_h = History::load_from(&path);
        assert_eq!(final_h.frec_key("/tmp/x"), 300); // 1 + 1 + 1，未丢失
        assert!(final_h.frec_key("/tmp/a-only") > 0);
        assert!(final_h.frec_key("/tmp/b-only") > 0);
        let _ = fs::remove_file(&path);
        let _ = fs::remove_file(path.with_extension("json.lock"));
    }

    #[test]
    fn repeated_save_does_not_double_count() {
        let path = unique_path("repeat");
        let mut h = History::default();
        h.record("/tmp/repeat");
        h.save_to(&path).unwrap();
        h.save_to(&path).unwrap();
        let loaded = History::load_from(&path);
        assert!(
            loaded.frec_key("/tmp/repeat") <= 100,
            "重复 save 不应重复累加"
        );
        let _ = fs::remove_file(&path);
        let _ = fs::remove_file(path.with_extension("json.lock"));
    }

    fn unique_temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "cnav-test-history-dir-{tag}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn basename_completion_matches_and_sorts() {
        let root = unique_temp_dir("complete");
        let docs = root.join("repo/docs");
        let docs_old = root.join("other/docs-old");
        let docs_new = root.join("other/docs-new");
        fs::create_dir_all(&docs).unwrap();
        fs::create_dir_all(&docs_old).unwrap();
        fs::create_dir(&docs_new).unwrap();
        let mut h = History::default();
        h.record_path(&docs);
        h.record_path(&docs);
        h.record_path(&docs_old);
        h.record_path(&docs_new);
        let got = h.basenames_starting_with("doc", 10);
        // docs visited twice → highest; docs-new vs docs-old tie on count then basename sort
        assert_eq!(got, ["docs", "docs-new", "docs-old"]);
        // Deleted directories must not be suggested
        fs::remove_dir(&docs_old).unwrap();
        let got = h.basenames_starting_with("doc", 10);
        assert!(!got.contains(&"docs-old".to_string()));
        assert_eq!(got, ["docs", "docs-new"]);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn basename_completion_excludes_short_prefix() {
        let root = unique_temp_dir("short");
        let docs = root.join("docs");
        fs::create_dir_all(&docs).unwrap();
        let mut h = History::default();
        h.record_path(&docs);
        assert!(h.basenames_starting_with("ze", 10).is_empty());
        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn non_utf8_paths_have_distinct_keys() {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;
        let root = unique_temp_dir("nonutf8");
        let p1 = root.join(OsString::from_vec(b"bad\xff-one".to_vec()));
        let p2 = root.join(OsString::from_vec(b"bad\xfe-two".to_vec()));
        fs::create_dir(&p1).unwrap();
        fs::create_dir(&p2).unwrap();
        assert_ne!(path_key(&p1), path_key(&p2));
        let mut h = History::default();
        h.record_path(&p1);
        assert!(h.frec_key_path(&p1) > 0);
        assert_eq!(h.frec_key_path(&p2), 0);
        let got = h.basenames_starting_with("bad", 10);
        assert_eq!(got.len(), 1);
        assert!(got[0].starts_with("bad"));
        let _ = fs::remove_dir_all(&root);
    }
}
