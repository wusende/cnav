// 并行目录扫描。语义对齐旧 shell 实现：深度默认 4、剪枝 node_modules/.venv/__pycache__、
// 隐藏目录默认不进（查询以 . 开头时才由打分放行），find -maxdepth 4 -type d 的等价物。
// 深度与额外剪枝名可通过 CNAV_DEPTH / CNAV_SKIP_NAMES 调整。

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use jwalk::WalkDir;

pub const MAX_DEPTH: usize = 4;
pub const DEPTH_LIMIT: usize = 8;
/// 下钻剪枝：构建产物 + 隐藏大目录（.cache/.cargo 等动辄几万条目）。
/// 注意被剪的目录自身也不进候选；查询以 . 开头想进这类目录时用直接路径。
pub const SKIP_NAMES: &[&str] = &[
    "node_modules",
    ".venv",
    "__pycache__",
    ".git",
    ".cache",
    ".cargo",
    ".rustup",
    ".npm",
    ".nvm",
    ".gradle",
    ".m2",
    ".android",
    "Trash",
];

pub struct Pool {
    pub base: PathBuf,
    /// 扫描时是否收了隐藏目录；打分时要不要放行隐藏目录以这个为准
    pub include_hidden: bool,
    /// 相对 base 的目录路径（保留原始 OsString 字节，非 UTF-8 路径也能真实跳转），已按路径排序
    pub dirs: Vec<PathBuf>,
}

impl Pool {
    /// rel 是否带隐藏成分（".config/foo" 或 "foo/.git"），按路径组件判断，跨平台不依赖 `/`
    pub fn has_hidden(rel: &Path) -> bool {
        rel.components()
            .any(|c| c.as_os_str().as_encoded_bytes().first() == Some(&b'.'))
    }
}

/// 用户主目录：HOME → USERPROFILE → 按 uid 隔离的临时目录；空字符串按未设置处理。
/// 不退回当前目录，避免 HOME 缺失时在项目里留下 `.local/.config/.agents`。
pub fn home_dir() -> PathBuf {
    if let Some(home) = std::env::var("HOME")
        .ok()
        .filter(|s| !s.is_empty())
        .or_else(|| std::env::var("USERPROFILE").ok().filter(|s| !s.is_empty()))
    {
        return PathBuf::from(home);
    }
    #[cfg(unix)]
    let uid = {
        // SAFETY: geteuid has no preconditions and never fails.
        unsafe { libc::geteuid() }
    };
    #[cfg(not(unix))]
    let uid = 0u32;
    std::env::temp_dir().join(format!("cnav-home-{uid}"))
}

/// 搜索基点策略。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SearchBase {
    /// 默认：从当前目录搜索（通用 CLI 直觉）。
    Cwd,
    /// 可选：从 HOME 搜索（旧手机端 `c` 的语义）。
    Home,
}

impl SearchBase {
    pub fn from_env() -> Self {
        if let Some(v) = std::env::var("CNAV_SEARCH_BASE")
            .ok()
            .filter(|s| !s.trim().is_empty())
        {
            if let Some(mode) = Self::parse(&v) {
                return mode;
            }
        }
        if let Some(v) = crate::config::get("search_base") {
            if let Some(mode) = Self::parse(&v) {
                return mode;
            }
        }
        Self::Cwd
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "cwd" | "current" | "pwd" => Some(Self::Cwd),
            "home" | "~" => Some(Self::Home),
            _ => None,
        }
    }
}

/// 搜索基点：按策略选择（默认 cwd）。
pub fn search_base(mode: SearchBase) -> PathBuf {
    match mode {
        SearchBase::Cwd => current_cwd(),
        SearchBase::Home => home_dir(),
    }
}

fn parse_max_depth(s: &str) -> Option<usize> {
    s.trim()
        .parse::<usize>()
        .ok()
        .filter(|n| (1..=DEPTH_LIMIT).contains(n))
}

fn split_skip_names(s: &str) -> Vec<String> {
    s.split(',')
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_string)
        .collect()
}

/// 用户最大扫描深度（1..=8，默认 4），可用 CNAV_DEPTH 覆盖。
/// 无效的环境变量不会覆盖有效的配置文件值。
pub fn configured_max_depth() -> usize {
    if let Some(v) = std::env::var("CNAV_DEPTH")
        .ok()
        .filter(|s| !s.trim().is_empty())
    {
        if let Some(n) = parse_max_depth(&v) {
            return n;
        }
    }
    if let Some(v) = crate::config::get("depth") {
        if let Some(n) = parse_max_depth(&v) {
            return n;
        }
    }
    MAX_DEPTH
}

/// 默认剪枝名单 + CNAV_SKIP_NAMES 追加的名字（逗号分隔）。
/// 环境变量为空/只有逗号时回退到配置文件，而不是清掉配置值。
pub fn skip_names() -> HashSet<String> {
    let mut set: HashSet<String> = SKIP_NAMES.iter().map(|s| (*s).to_string()).collect();
    let mut extra: Vec<String> = Vec::new();
    if let Some(v) = std::env::var("CNAV_SKIP_NAMES")
        .ok()
        .filter(|s| !s.trim().is_empty())
    {
        extra = split_skip_names(&v);
    }
    if extra.is_empty() {
        if let Some(v) = crate::config::get("skip_names") {
            extra = split_skip_names(&v);
        }
    }
    for name in extra {
        set.insert(name);
    }
    set
}

/// 逻辑 cwd：PWD 与物理 getcwd 指向同一目录时优先 PWD（保留 symlink 视角）；
/// 不一致说明进程被 chdir 过、env PWD 是陈旧的，用物理 cwd。
pub fn current_cwd() -> PathBuf {
    let physical = std::env::current_dir().unwrap_or_else(|_| home_dir());
    if let Ok(pwd) = std::env::var("PWD") {
        if !pwd.is_empty()
            && Path::new(&pwd).is_dir()
            && std::fs::canonicalize(&pwd).ok() == std::fs::canonicalize(&physical).ok()
        {
            return PathBuf::from(pwd);
        }
    }
    physical
}

pub fn walk(base: &Path, include_hidden: bool) -> Pool {
    let max_depth = if base.parent().is_none() {
        1
    } else {
        configured_max_depth()
    };
    walk_depth(
        base,
        include_hidden,
        max_depth,
        Option::<fn() -> bool>::None,
    )
}

/// 可取消版本：generation 不匹配时清空 children 让 jwalk 快速收敛退出，
/// 防止连续换目录时旧扫描线程叠加把 IO 打满。
pub fn walk_cancellable(
    base: &Path,
    include_hidden: bool,
    max_depth: usize,
    walk_gen: &Arc<AtomicU64>,
    my_gen: u64,
) -> Pool {
    let gen2 = Arc::clone(walk_gen);
    walk_depth(
        base,
        include_hidden,
        max_depth,
        Some(move || gen2.load(Ordering::Relaxed) != my_gen),
    )
}

/// 指定深度扫描；depth=1 只列当前层（TUI 秒开用，全树由后台线程补）
pub fn walk_depth(
    base: &Path,
    include_hidden: bool,
    max_depth: usize,
    cancelled: Option<impl Fn() -> bool + Send + Sync + 'static>,
) -> Pool {
    // 根目录不做深搜（又慢又没意义），只列一层
    let limit_depth = if base.parent().is_none() {
        1
    } else {
        max_depth.min(configured_max_depth())
    };
    let skip = skip_names();

    let mut dirs = Vec::new();
    let walker = WalkDir::new(base)
        .min_depth(1)
        .max_depth(limit_depth)
        .skip_hidden(false) // 隐藏与否自己剪，条件比 jwalk 的开关复杂
        .process_read_dir(move |_depth, _path, _state, children| {
            // 换了目录 / 被取消：清空让 jwalk 立刻收敛，不再下钻
            if cancelled.as_ref().is_some_and(|f| f()) {
                children.clear();
                return;
            }
            // 剪掉的条目既不会被 yield 也不会被下钻
            children.retain(|entry| match entry {
                Ok(e) => {
                    let is_dir = e.file_type().is_dir();
                    // 符号链接指向目录也作为候选项（不跟随/不下钻，天然防环），
                    // 与 TAB 补全、直接路径跳转保持一致。
                    let is_dir_link = !is_dir
                        && e.file_type().is_symlink()
                        && std::fs::metadata(e.path())
                            .map(|m| m.is_dir())
                            .unwrap_or(false);
                    if !is_dir && !is_dir_link {
                        return false;
                    }
                    let name_os = e.file_name();
                    let name = name_os.to_string_lossy();
                    if skip.contains(name.as_ref()) {
                        return false;
                    }
                    if !include_hidden && name.starts_with('.') {
                        return false;
                    }
                    true
                }
                Err(_) => false,
            })
        });
    for entry in walker {
        let Ok(e) = entry else { continue };
        let path = e.path();
        let Ok(rel) = path.strip_prefix(base) else {
            continue;
        };
        if rel.as_os_str().is_empty() {
            continue;
        }
        dirs.push(rel.to_path_buf());
    }
    dirs.sort();
    Pool {
        base: base.to_path_buf(),
        include_hidden,
        dirs,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn unique_temp(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "cnav-test-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn temp_tree(tag: &str) -> PathBuf {
        let dir = unique_temp(tag);
        fs::create_dir_all(dir.join("apps/watch-scheduler")).unwrap();
        fs::create_dir_all(dir.join("docs")).unwrap();
        fs::create_dir_all(dir.join(".hidden/secret")).unwrap();
        fs::create_dir_all(dir.join("node_modules/pkg")).unwrap();
        fs::create_dir_all(dir.join("a/b/c/d/e")).unwrap(); // 超过 4 层
        dir
    }

    #[test]
    fn walk_prunes_and_caps_depth() {
        let root = temp_tree("prune");
        let pool = walk(&root, false);
        let has = |p: &str| pool.dirs.contains(&PathBuf::from(p));
        assert!(has("apps"));
        assert!(has("apps/watch-scheduler"));
        assert!(has("docs"));
        assert!(has("a/b/c/d")); // 第 4 层还在
        assert!(!has("a/b/c/d/e")); // 第 5 层不要
        assert!(
            !pool
                .dirs
                .iter()
                .any(|d| d.to_string_lossy().contains("node_modules"))
        );
        assert!(
            !pool
                .dirs
                .iter()
                .any(|d| d.to_string_lossy().starts_with(".hidden"))
        );
        let mut sorted = pool.dirs.clone();
        sorted.sort();
        assert_eq!(pool.dirs, sorted);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn walk_includes_hidden_when_asked() {
        let root = temp_tree("hidden");
        let pool = walk(&root, true);
        assert!(pool.dirs.contains(&PathBuf::from(".hidden")));
        assert!(pool.dirs.contains(&PathBuf::from(".hidden/secret")));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn has_hidden_detects_components() {
        assert!(Pool::has_hidden(Path::new(".config")));
        assert!(Pool::has_hidden(Path::new("foo/.git")));
        assert!(!Pool::has_hidden(Path::new("foo/bar")));
        assert!(!Pool::has_hidden(Path::new("foo.bar"))); // 名字里带点不算隐藏
    }

    #[test]
    fn search_base_mode_parsing() {
        assert_eq!(SearchBase::parse("cwd"), Some(SearchBase::Cwd));
        assert_eq!(SearchBase::parse("HOME"), Some(SearchBase::Home));
        assert_eq!(SearchBase::parse("nope"), None);
    }

    #[test]
    fn cancellable_walk_temp_tree_times() {
        let root = temp_tree("cancel-time");
        let t = std::time::Instant::now();
        let g = Arc::new(AtomicU64::new(0));
        let p = walk_cancellable(&root, true, MAX_DEPTH, &g, 0);
        assert!(p.dirs.contains(&PathBuf::from("apps/watch-scheduler")));
        assert!(
            t.elapsed().as_secs() < 2,
            "temp walk 卡死: {:?}",
            t.elapsed()
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn cancelled_walk_converges() {
        let root = temp_tree("cancel-flag");
        let g = Arc::new(AtomicU64::new(1));
        // generation 不匹配（0 != 1）：应立刻清空 children，至少不返回后代
        let p = walk_cancellable(&root, true, MAX_DEPTH, &g, 0);
        assert!(p.dirs.len() < 10, "取消后不该扫出完整树: {:?}", p.dirs);
        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn walk_includes_symlinked_dirs_without_descending() {
        use std::os::unix::fs::symlink;
        let root = unique_temp("symlink");
        fs::create_dir_all(root.join("real/child")).unwrap();
        fs::create_dir_all(root.join("other")).unwrap();
        symlink("real", root.join("link-real")).unwrap();
        symlink("..", root.join("link-loop")).unwrap();
        symlink("missing-target", root.join("broken-link")).unwrap();
        let pool = walk(&root, true);
        let has = |p: &str| pool.dirs.contains(&PathBuf::from(p));
        assert!(has("link-real"), "symlink to dir should be a candidate");
        assert!(has("real"), "real dir still present");
        assert!(has("real/child"));
        assert!(!has("link-real/child"), "symlink must not be descended");
        assert!(has("link-loop"), "loop symlink is a leaf, no hang");
        assert!(!has("broken-link"), "broken symlink is not a dir");
        // root itself being a symlink should still list its children
        let root_link = unique_temp("symlink-root-parent").join("rootlink");
        symlink(&root, &root_link).unwrap();
        let pool2 = walk(&root_link, true);
        assert!(pool2.dirs.contains(&PathBuf::from("real")));
        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_dir_all(root_link.parent().unwrap());
    }
}
