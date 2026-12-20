// cnav —— 旧 shell 智能跳转 c 的 Rust TUI 化。
// 关键约定：TUI 渲染走 stderr，stdout 只输出最终选中的绝对路径，
// shell 包装函数（`cnav init zsh|bash|fish` 输出）拿 stdout 去 cd。

mod config;
mod fsutil;
mod history;
mod projects;
mod score;
mod theme;
mod tui;
mod walk;

use std::ffi::{OsStr, OsString};
use std::io::{IsTerminal, Write};
use std::path::{Component, Path, PathBuf};
use std::process::ExitCode;

use history::History;
use tui::Outcome;
use walk::{Pool, SearchBase};

#[derive(Debug, Default)]
struct Opts {
    help: bool,
    version: bool,
    doctor: bool,
    json: bool,
    print0: bool,
    init: Option<String>,
    complete: Option<String>,
    projects: Option<Vec<String>>,
    limit: Option<usize>,
    base: Option<SearchBase>,
    query: Vec<String>,
}

fn parse_args(args: &[String]) -> Result<Opts, String> {
    let mut o = Opts::default();
    if let Some(first) = args.first().map(String::as_str) {
        if first == "doctor" {
            if args.len() > 1 {
                return Err("usage: cnav doctor".into());
            }
            o.doctor = true;
            return Ok(o);
        }
        if first == "init" {
            let shell = args.get(1).cloned().unwrap_or_else(default_shell);
            if args.len() > 2 {
                return Err("usage: cnav init [zsh|bash|fish]".into());
            }
            o.init = Some(shell);
            return Ok(o);
        }
        if first == "projects" || first == "project" {
            o.projects = Some(args[1..].to_vec());
            return Ok(o);
        }
    }

    let mut i = 0;
    let mut after_dash = false;
    while i < args.len() {
        let a = &args[i];
        if after_dash {
            o.query.push(a.clone());
            i += 1;
            continue;
        }
        match a.as_str() {
            "--" => {
                after_dash = true;
                i += 1;
            }
            "-h" | "--help" => {
                o.help = true;
                i += 1;
            }
            "-V" | "--version" => {
                o.version = true;
                i += 1;
            }
            "--doctor" => {
                o.doctor = true;
                i += 1;
            }
            "--json" => {
                o.json = true;
                i += 1;
            }
            "--print0" => {
                o.print0 = true;
                i += 1;
            }
            "--limit" => {
                let v = args
                    .get(i + 1)
                    .ok_or_else(|| "--limit requires a positive integer".to_string())?;
                o.limit = Some(parse_limit(v)?);
                i += 2;
            }
            s if s.starts_with("--limit=") => {
                o.limit = Some(parse_limit(&s["--limit=".len()..])?);
                i += 1;
            }
            "--complete" => {
                let prefix = args.get(i + 1).cloned().unwrap_or_default();
                o.complete = Some(prefix);
                break;
            }
            "--base" => {
                let v = args
                    .get(i + 1)
                    .ok_or_else(|| "--base requires cwd or home".to_string())?;
                o.base = Some(
                    SearchBase::parse(v)
                        .ok_or_else(|| format!("invalid --base: {v} (cwd|home)"))?,
                );
                i += 2;
            }
            s if s.starts_with("--base=") => {
                let v = &s["--base=".len()..];
                o.base = Some(
                    SearchBase::parse(v)
                        .ok_or_else(|| format!("invalid --base: {v} (cwd|home)"))?,
                );
                i += 1;
            }
            s if s.starts_with("--") => {
                return Err(format!(
                    "unknown option: {s} (use `--` before names starting with -)"
                ));
            }
            s if s.starts_with('-') && s.len() > 1 => {
                return Err(format!(
                    "unknown option: {s} (use `--` before names starting with -)"
                ));
            }
            _ => {
                o.query.push(a.clone());
                i += 1;
            }
        }
    }
    Ok(o)
}

fn parse_limit(s: &str) -> Result<usize, String> {
    s.trim()
        .parse::<usize>()
        .ok()
        .filter(|n| (1..=10000).contains(n))
        .ok_or_else(|| format!("invalid --limit: {s} (1..10000)"))
}

fn detect_shell() -> String {
    std::env::var("SHELL")
        .ok()
        .and_then(|s| {
            Path::new(&s)
                .file_name()
                .map(|n| n.to_string_lossy().to_ascii_lowercase())
        })
        .filter(|s| matches!(s.as_str(), "zsh" | "bash" | "fish"))
        .unwrap_or_else(|| "zsh".to_string())
}

fn default_shell() -> String {
    detect_shell()
}

fn print_init(shell: &str) -> ExitCode {
    let script = match shell.to_ascii_lowercase().as_str() {
        "zsh" => include_str!("../integrations/cnav.zsh"),
        "bash" => include_str!("../integrations/cnav.bash"),
        "fish" => include_str!("../integrations/cnav.fish"),
        other => {
            eprintln!("cnav: unsupported shell: {other} (supported: zsh|bash|fish)");
            return ExitCode::from(2);
        }
    };
    let _ = write_stdout(script.as_bytes());
    ExitCode::SUCCESS
}

/// Write to stdout without panicking on a closed pipe (e.g. `cnav ... | head`).
fn write_stdout(data: &[u8]) -> std::io::Result<()> {
    let mut out = std::io::stdout().lock();
    out.write_all(data)?;
    out.flush()
}

fn out_line(s: &str) {
    let _ = write_stdout(s.as_bytes());
    let _ = write_stdout(b"\n");
}

/// Logical path cleanup: removes `.` / `..` and duplicate separators while
/// preserving the caller's symlink view (no filesystem canonicalization).
fn normalize_path(path: &Path) -> PathBuf {
    let absolute = path.is_absolute();
    let mut out = PathBuf::new();
    let mut normal_depth = 0usize;
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                if normal_depth > 0 {
                    out.pop();
                    normal_depth -= 1;
                } else if !absolute {
                    out.push("..");
                }
            }
            Component::RootDir | Component::Prefix(_) => {
                out.push(comp.as_os_str());
                normal_depth = 0;
            }
            Component::Normal(part) => {
                out.push(part);
                normal_depth += 1;
            }
        }
    }
    if out.as_os_str().is_empty() {
        PathBuf::from(".")
    } else {
        out
    }
}

/// Lowercase hex of raw bytes for non-UTF-8 values (lossy JSON display loses them).
fn os_bytes_hex_if_lossy(s: &OsStr) -> Option<String> {
    #[cfg(unix)]
    {
        use std::fmt::Write as _;
        use std::os::unix::ffi::OsStrExt;
        if s.to_str().is_some() {
            return None;
        }
        let mut out = String::with_capacity(s.as_bytes().len() * 2);
        for b in s.as_bytes() {
            let _ = write!(out, "{b:02x}");
        }
        Some(out)
    }
    #[cfg(not(unix))]
    {
        let _ = s;
        None
    }
}

fn main() -> ExitCode {
    let raw_args: Vec<OsString> = std::env::args_os().skip(1).collect();
    // 非 UTF-8 的直接路径：lossy 转换成 String 会丢字节，先按 PathBuf 处理。
    if raw_args.len() == 1 && raw_args[0].to_str().is_none() {
        let p = Path::new(&raw_args[0]);
        if p.is_dir() {
            let mut hist = History::load();
            let start = walk::current_cwd();
            return finish(&mut hist, &start.join(p), false, &start);
        }
    }
    let args: Vec<String> = raw_args
        .iter()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    let opts = match parse_args(&args) {
        Ok(o) => o,
        Err(e) => {
            eprintln!("cnav: {e}");
            eprintln!("Run `cnav --help` for usage");
            return ExitCode::from(2);
        }
    };

    if opts.help {
        print_help();
        return ExitCode::SUCCESS;
    }
    if opts.version {
        out_line(&format!("cnav {}", env!("CARGO_PKG_VERSION")));
        return ExitCode::SUCCESS;
    }
    if opts.doctor {
        return run_doctor();
    }
    if let Some(shell) = opts.init {
        return print_init(&shell);
    }
    if let Some(rest) = opts.projects {
        return run_projects(&rest);
    }
    if let Some(prefix) = opts.complete {
        return run_complete(&prefix);
    }

    // 多词拼一个关键词（旧 c 的语义）
    let query = opts.query.join(" ");
    let cwd_missing = std::env::current_dir().is_err();
    let stderr_is_tty = std::io::stderr().is_terminal();
    let mut hist = History::load();
    let base_mode = opts.base.unwrap_or_else(SearchBase::from_env);
    // 会话起点（cwd 被删时回落到 home）：搜索基点从它推导；结果仍是它就不算一次到访
    let start_cwd = walk::current_cwd();
    // 搜索基点：无查询 = 浏览当前层；有查询按策略（默认 cwd，可选 home）
    let base = if query.is_empty() || base_mode == SearchBase::Cwd {
        start_cwd.clone()
    } else {
        walk::home_dir()
    };

    // 显式 --json 必须先于任何秒跳 fast path，保证输出始终是 JSON
    if opts.json {
        if cwd_missing {
            eprintln!(
                "cnav: original directory no longer exists; starting from {}",
                base.display()
            );
        }
        return run_json(&base, &query, &hist, opts.limit.unwrap_or(200));
    }

    if cwd_missing && !stderr_is_tty {
        eprintln!(
            "cnav: original directory no longer exists; starting from {}",
            start_cwd.display()
        );
    }
    // 无界面且无查询时无需扫描整棵树，立即给出用法提示
    if query.is_empty() && !stderr_is_tty {
        eprintln!(
            "cnav: interactive mode requires stderr to be a TTY; scripts can use `cnav --json <query>` or `cnav --complete <prefix>`"
        );
        return ExitCode::FAILURE;
    }

    // fast path 1：已是存在的路径，直接跳（不开界面）
    if !query.is_empty() && Path::new(&query).is_dir() {
        return finish(&mut hist, &start_cwd.join(&query), opts.print0, &start_cwd);
    }

    // 秒开快照：只同步读一层（单次 read_dir，全树由后台线程补）
    let pool = walk::shallow(&base, true);

    // fast path 2：第一层精确匹配唯一 → 秒跳，不开界面
    if !query.is_empty() {
        let exacts = score::shallowest_exact(&pool, &query);
        if exacts.len() == 1 {
            return finish(&mut hist, &base.join(exacts[0]), opts.print0, &start_cwd);
        }
    }

    // stderr 不是 tty（管道/脚本）：无界面模式，同步扫全树后打印最佳候选
    if !stderr_is_tty {
        let full = walk::walk(&base, true);
        return headless(&full, &query, &mut hist, opts.print0, &start_cwd);
    }

    let hist_for_tui = hist.clone();
    match tui::run(base, pool, query, hist_for_tui, false) {
        Ok(Outcome::Path(p)) => finish(&mut hist, &p, opts.print0, &start_cwd),
        Ok(Outcome::Cancel) => ExitCode::FAILURE, // 包装函数据此不动 cwd
        Err(e) => {
            eprintln!("cnav: {e:#}");
            ExitCode::FAILURE
        }
    }
}

/// 记录 frecency、落盘、把路径按原始字节打到 stdout（包装函数负责真正 cd）。
/// 只做逻辑规范化（`.` / `..` / 尾斜杠），不解析 symlink，保留用户看到的路径形态；
/// Unix 下直接写 OsStr 字节以支持非 UTF-8 路径。
/// `start` 是本次会话的起点：结果仍是它（`c .`、TUI 里按 Esc / 空列表回车原地停留）
/// 就不是一次到访，不记 frecency——否则越是取消搜索，当前目录越「常用」。
fn finish(hist: &mut History, p: &Path, print0: bool, start: &Path) -> ExitCode {
    let p = normalize_path(p);
    if p != normalize_path(start) {
        hist.record_path(&p);
        if let Err(e) = hist.save() {
            eprintln!("cnav: failed to write history: {e}");
        }
    }
    match write_path_line(&p, print0) {
        Ok(()) => ExitCode::SUCCESS,
        // 管道截断（cnav foo | head）不算错，静默退出，不 panic
        Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => ExitCode::SUCCESS,
        Err(_) => ExitCode::FAILURE,
    }
}

fn write_path_line(p: &Path, print0: bool) -> std::io::Result<()> {
    let mut out = std::io::stdout().lock();
    write_os_bytes(&mut out, p.as_os_str())?;
    out.write_all(if print0 { b"\0" } else { b"\n" })
}

fn write_os_bytes(out: &mut impl Write, s: &OsStr) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        out.write_all(s.as_bytes())
    }
    #[cfg(not(unix))]
    {
        out.write_all(s.to_string_lossy().as_bytes())
    }
}

fn run_json(base: &Path, query: &str, hist: &History, limit: usize) -> ExitCode {
    if query.is_empty() {
        eprintln!("cnav: --json requires a query");
        return ExitCode::from(2);
    }
    let full = walk::walk(base, true);
    let (hits, total) = score::score_all_with_total(&full, query, hist, Some(limit));
    let candidates: Vec<serde_json::Value> = hits
        .iter()
        .map(|h| {
            let full_path = base.join(&h.rel);
            let mut item = serde_json::json!({
                "path": full_path.to_string_lossy(),
                "rel": score::rel_str(&h.rel),
                "tier": h.tier,
                "depth": h.depth,
                "frec": h.frec,
                "mark": h.mark,
            });
            if let Some(hex) = os_bytes_hex_if_lossy(full_path.as_os_str()) {
                item["path_hex"] = serde_json::Value::String(hex);
            }
            if let Some(hex) = os_bytes_hex_if_lossy(h.rel.as_os_str()) {
                item["rel_hex"] = serde_json::Value::String(hex);
            }
            item
        })
        .collect();
    let returned = candidates.len();
    let mut out = serde_json::json!({
        "query": query,
        "base": base.to_string_lossy(),
        "total": total,
        "returned": returned,
        "limit": limit,
        "candidates": candidates,
    });
    if let Some(hex) = os_bytes_hex_if_lossy(base.as_os_str()) {
        out["base_hex"] = serde_json::Value::String(hex);
    }
    out_line(&out.to_string());
    if total > 0 {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

fn headless(pool: &Pool, query: &str, hist: &mut History, print0: bool, start: &Path) -> ExitCode {
    if query.is_empty() {
        eprintln!(
            "cnav: interactive mode requires stderr to be a TTY; scripts can use `cnav --json <query>` or `cnav --complete <prefix>`"
        );
        return ExitCode::FAILURE;
    }
    let hits = score::score_all_with_total(pool, query, hist, Some(1)).0;
    if let Some(first) = hits.first() {
        return finish(hist, &pool.base.join(&first.rel), print0, start);
    }
    // 树内没有 → 可选项目索引兜底：最高分唯一且项目名以关键词开头才直接跳
    if let Ok(projects) = projects::find_projects(query) {
        if !projects.is_empty() {
            let top = projects.iter().max_by(|a, b| a.score.total_cmp(&b.score));
            if let Some(p) = top {
                let alone = projects.iter().filter(|x| x.score == p.score).count() == 1;
                if alone && p.name.to_lowercase().starts_with(&query.to_lowercase()) {
                    if let Some(path) = &p.path {
                        return finish(hist, path, print0, start);
                    }
                }
            }
        }
    }
    eprintln!("no matching directory: {query}");
    ExitCode::FAILURE
}

/// `cnav projects` —— 管理可选项目书签索引（默认 $XDG_CONFIG_HOME/cnav/projects.yaml）。
fn run_projects(raw: &[String]) -> ExitCode {
    let first = raw.first().map(String::as_str);
    let (sub, rest): (&str, &[String]) = match first {
        None => ("list", &[]),
        Some("list") => ("list", &raw[1..]),
        Some("path") => ("path", &raw[1..]),
        Some("add") => ("add", &raw[1..]),
        Some("remove") | Some("rm") | Some("delete") => ("remove", &raw[1..]),
        Some("help" | "-h" | "--help") => ("help", &raw[1..]),
        Some(s) if s.starts_with('-') => ("list", raw),
        Some(other) => {
            eprintln!("cnav projects: unknown subcommand: {other}");
            print_projects_help();
            return ExitCode::from(2);
        }
    };
    match sub {
        "help" => {
            print_projects_help();
            ExitCode::SUCCESS
        }
        "path" => {
            if let Some(extra) = rest.first() {
                eprintln!("cnav projects path: unexpected argument: {extra}");
                return ExitCode::from(2);
            }
            out_line(&projects::state_file().display().to_string());
            ExitCode::SUCCESS
        }
        "list" => projects_list(rest),
        "add" => projects_add(rest),
        "remove" => projects_remove(rest),
        _ => ExitCode::from(2),
    }
}

/// Make human-readable terminal output safe: newlines become spaces, other
/// control characters become '?' (JSON output keeps raw values escaped by JSON).
fn terminal_safe(s: &str) -> String {
    s.chars()
        .map(|c| match c {
            '\n' | '\r' => ' ',
            c if c.is_control() => '?',
            c => c,
        })
        .collect()
}

fn projects_list(args: &[String]) -> ExitCode {
    let mut json = false;
    for a in args {
        match a.as_str() {
            "--json" => json = true,
            "-h" | "--help" => {
                print_projects_help();
                return ExitCode::SUCCESS;
            }
            other => {
                eprintln!("cnav projects list: unknown argument: {other}");
                return ExitCode::from(2);
            }
        }
    }
    let path = projects::state_file();
    let available = projects::available();
    let configured = projects::configured();
    let disabled = projects::disabled();
    let records = match projects::project_records(&path) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("cnav projects: {e:#}");
            return ExitCode::FAILURE;
        }
    };
    if json {
        let items: Vec<serde_json::Value> = records
            .iter()
            .map(|r| {
                serde_json::json!({
                    "name": r.name,
                    "path": r.path.as_ref().map(|p| p.to_string_lossy().into_owned()),
                    "path_raw": r.path_raw,
                    "what": r.summary,
                    "tags": r.tags,
                    "exists": r.exists,
                })
            })
            .collect();
        let out = serde_json::json!({
            "path": path.display().to_string(),
            "available": available,
            "configured": configured,
            "disabled": disabled,
            "projects": items,
        });
        out_line(&out.to_string());
        return ExitCode::SUCCESS;
    }
    let state = if available {
        "available"
    } else if disabled {
        "disabled (CNAV_PROJECTS=off)"
    } else if configured {
        "missing"
    } else {
        "not configured (optional)"
    };
    out_line(&format!(
        "Index: {} ({state})",
        terminal_safe(&path.display().to_string())
    ));
    if records.is_empty() {
        out_line("(empty; add one with `cnav projects add <name> [path]`)");
        return ExitCode::SUCCESS;
    }
    for r in &records {
        let p = r
            .path
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| r.path_raw.clone());
        let missing = if r.path.is_some() && !r.exists {
            " [missing]"
        } else {
            ""
        };
        let name = terminal_safe(&r.name);
        let p = terminal_safe(&p);
        let summary = terminal_safe(&r.summary);
        if summary.is_empty() {
            out_line(&format!("{name}\t{p}{missing}"));
        } else {
            out_line(&format!("{name}\t{p}{missing}\t{summary}"));
        }
    }
    ExitCode::SUCCESS
}

fn projects_add(args: &[String]) -> ExitCode {
    let mut positional: Vec<String> = Vec::new();
    let mut what: Option<String> = None;
    let mut tags: Option<Vec<String>> = None;
    let mut json = false;
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        match a {
            "-h" | "--help" => {
                print_projects_help();
                return ExitCode::SUCCESS;
            }
            "--json" => json = true,
            "--what" => {
                i += 1;
                let Some(v) = args.get(i) else {
                    eprintln!("cnav projects add: --what requires a value");
                    return ExitCode::from(2);
                };
                what = Some(v.clone());
            }
            s if s.starts_with("--what=") => {
                what = Some(s["--what=".len()..].to_string());
            }
            "--tags" => {
                i += 1;
                let Some(v) = args.get(i) else {
                    eprintln!("cnav projects add: --tags requires a comma-separated value");
                    return ExitCode::from(2);
                };
                tags = Some(parse_tags(v));
            }
            s if s.starts_with("--tags=") => {
                tags = Some(parse_tags(&s["--tags=".len()..]));
            }
            "--" => {
                positional.extend(args[i + 1..].iter().cloned());
                break;
            }
            s if s.starts_with('-') => {
                eprintln!("cnav projects add: unknown argument: {s}");
                return ExitCode::from(2);
            }
            _ => positional.push(a.to_string()),
        }
        i += 1;
    }
    if positional.is_empty() || positional.len() > 2 {
        eprintln!("usage: cnav projects add <name> [path] [--what TEXT] [--tags a,b]");
        return ExitCode::from(2);
    }
    let name = &positional[0];
    let path_arg = positional.get(1).map(String::as_str);
    match projects::add_project(name, path_arg, what.as_deref(), tags) {
        Ok((index, abs, existed)) => {
            if projects::is_legacy_index(&index) {
                eprintln!(
                    "cnav projects: warning: modifying legacy index {}; set CNAV_PROJECTS to a dedicated index (a .bak backup was kept)",
                    index.display()
                );
            }
            if json {
                let out = serde_json::json!({
                    "ok": true,
                    "name": name.trim(),
                    "path": abs.to_string_lossy(),
                    "index": index.display().to_string(),
                    "updated": existed,
                });
                out_line(&out.to_string());
            } else {
                out_line(&format!(
                    "{} project: {} -> {}",
                    if existed { "Updated" } else { "Added" },
                    terminal_safe(name.trim()),
                    terminal_safe(&abs.display().to_string())
                ));
                out_line(&format!(
                    "Index: {}",
                    terminal_safe(&index.display().to_string())
                ));
            }
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("cnav projects: {e:#}");
            ExitCode::FAILURE
        }
    }
}

fn parse_tags(s: &str) -> Vec<String> {
    s.split([',', '，'])
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty())
        .collect()
}

fn projects_remove(args: &[String]) -> ExitCode {
    let mut positional: Vec<String> = Vec::new();
    let mut json = false;
    let mut after_dash = false;
    for a in args {
        if after_dash {
            positional.push(a.clone());
            continue;
        }
        match a.as_str() {
            "-h" | "--help" => {
                print_projects_help();
                return ExitCode::SUCCESS;
            }
            "--json" => json = true,
            "--" => after_dash = true,
            s if s.starts_with('-') => {
                eprintln!("cnav projects remove: unknown argument: {s}");
                return ExitCode::from(2);
            }
            _ => positional.push(a.clone()),
        }
    }
    if positional.len() != 1 {
        eprintln!("usage: cnav projects remove <name>");
        return ExitCode::from(2);
    }
    let name = &positional[0];
    match projects::remove_project(name) {
        Ok(index) => {
            if projects::is_legacy_index(&index) {
                eprintln!(
                    "cnav projects: warning: modifying legacy index {}; set CNAV_PROJECTS to a dedicated index (a .bak backup was kept)",
                    index.display()
                );
            }
            if json {
                let out = serde_json::json!({
                    "ok": true,
                    "name": name.trim(),
                    "index": index.display().to_string(),
                });
                out_line(&out.to_string());
            } else {
                out_line(&format!("Removed project: {}", terminal_safe(name.trim())));
            }
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("cnav projects: {e:#}");
            ExitCode::FAILURE
        }
    }
}

fn print_projects_help() {
    let _ = write_stdout(
        r#"cnav projects — manage the optional project bookmark index

Usage:
  cnav projects [list] [--json]    List the index path and projects (JSON is machine-readable)
  cnav projects path               Print the active/default index file path
  cnav projects add <name> [path] [--what TEXT] [--tags a,b]
                                   Add or update a project. New entries default to cwd;
                                   updates keep the original path unless a path is given.
  cnav projects remove <name>      Remove a project (alias: rm/delete)
  Put flags before `--` when a project name starts with `-`.

Index lookup order: CNAV_PROJECTS → $XDG_CONFIG_HOME/cnav/projects.yaml → ~/.agents/resources/projects.yaml (if present)
Set CNAV_PROJECTS=off to disable the index; add/remove will then fail."#
            .as_bytes(),
    );
}

/// TAB 补全三类候选各自的输出上限。分来源限额：本层子目录再多，也不会把项目和
/// 常去目录挤出列表（旧版全局 50 行，项目按字母序排在后面先被截掉）。
const COMPLETE_MAX_LOCAL: usize = 50;
const COMPLETE_MAX_PROJECTS: usize = 20;
const COMPLETE_MAX_HISTORY: usize = 12;

/// 补全里的项目顺序：目录常去的在前（frecency），再按匹配分数，最后按名字——
/// 空前缀时 `c<TAB>` 先看到常用项目，没有历史时与搜索的相关度顺序一致。
fn rank_projects_for_completion(
    mut projects: Vec<projects::Project>,
    hist: &History,
) -> Vec<projects::Project> {
    let now = history::now_secs_pub();
    let frec = |p: &projects::Project| p.path.as_ref().map_or(0, |d| hist.frec_key_path_at(d, now));
    projects.sort_by(|a, b| {
        frec(b)
            .cmp(&frec(a))
            .then(b.score.total_cmp(&a.score))
            .then(a.name.cmp(&b.name))
    });
    projects
}

/// TAB 补全候选：当前层子目录（本地最高频）→ 项目索引 → 常去历史目录，
/// 前缀过滤 + 去重，每行一个（zsh/bash/fish 的 `cnav init` 脚本消费）。
/// 支持 `apps/fo`、`./fo`、`../fo`、`~/fo`、绝对路径等分层补全。
fn run_complete(prefix: &str) -> ExitCode {
    let cwd = walk::current_cwd();
    let (search_dir, display_prefix, base_prefix) = completion_target(prefix, &cwd);
    let mut out: Vec<OsString> = Vec::new();
    if let Ok(rd) = std::fs::read_dir(&search_dir) {
        for e in rd.flatten() {
            let name = e.file_name();
            let name_lossy = name.to_string_lossy();
            // Hidden dirs only when the user explicitly starts the segment with '.'
            if name_lossy.starts_with('.') && !base_prefix.starts_with('.') {
                continue;
            }
            if e.path().is_dir() && name_lossy.starts_with(&base_prefix) {
                let mut candidate = OsString::from(&display_prefix);
                candidate.push(name);
                out.push(candidate);
            }
        }
        // 稳定排序：同层目录按名字排序
        out.sort_by(|a, b| a.to_string_lossy().cmp(&b.to_string_lossy()));
        out.truncate(COMPLETE_MAX_LOCAL);
    }
    // 项目/历史只参与顶层补全，避免 `apps/fo<TAB>` 混入项目名
    if display_prefix.is_empty() {
        let ps = projects::find_projects(prefix).unwrap_or_default();
        // 常去历史目录：短前缀不算（候选爆炸），basename 前缀命中才补
        let want_history = prefix.chars().count() >= 3;
        if !ps.is_empty() || want_history {
            let hist = History::load();
            out.extend(
                rank_projects_for_completion(ps, &hist)
                    .into_iter()
                    .take(COMPLETE_MAX_PROJECTS)
                    .map(|p| OsString::from(p.name)),
            );
            if want_history {
                let plc = prefix.to_lowercase();
                for bn in hist.basenames_starting_with(&plc, COMPLETE_MAX_HISTORY) {
                    out.push(OsString::from(bn));
                }
            }
        }
    }
    // 全局去重（按显示字符串，保留先出现者），并跳过会破坏按行补全协议的候选
    let mut seen = std::collections::HashSet::new();
    out.retain(|name| {
        let s = name.to_string_lossy();
        if s.contains('\n') || s.contains('\r') || s.chars().any(|c| c.is_control()) {
            return false;
        }
        seen.insert(s.into_owned())
    });
    // 一次 write 写完：补全每次 TAB 都会触发，几十个候选不必各发一次系统调用
    let mut stdout = std::io::BufWriter::new(std::io::stdout().lock());
    for name in out.iter() {
        if write_os_bytes(&mut stdout, name).is_err() || stdout.write_all(b"\n").is_err() {
            break;
        }
    }
    let _ = stdout.flush();
    ExitCode::SUCCESS
}

/// 把当前补全词拆成：实际读取目录、要保留的显示前缀、当前段前缀。
fn completion_target(prefix: &str, cwd: &Path) -> (PathBuf, String, String) {
    // On Unix, backslash is a regular filename character, not a path separator.
    let cut = if cfg!(windows) {
        prefix.rfind(['/', '\\'])
    } else {
        prefix.rfind('/')
    };
    let Some(i) = cut else {
        return (cwd.to_path_buf(), String::new(), prefix.to_string());
    };
    let display_prefix = prefix[..=i].to_string();
    let base_prefix = prefix[i + 1..].to_string();
    let raw_dir = &prefix[..=i];
    let tilde_root = if cfg!(windows) {
        raw_dir == "~/" || raw_dir == "~\\"
    } else {
        raw_dir == "~/"
    };
    let expanded = if tilde_root {
        walk::home_dir()
    } else if let Some(rest) = if cfg!(windows) {
        raw_dir
            .strip_prefix("~/")
            .or_else(|| raw_dir.strip_prefix("~\\"))
    } else {
        raw_dir.strip_prefix("~/")
    } {
        walk::home_dir().join(rest)
    } else {
        PathBuf::from(raw_dir)
    };
    let dir = if expanded.is_absolute() {
        expanded
    } else {
        cwd.join(expanded)
    };
    (dir, display_prefix, base_prefix)
}

fn print_help() {
    let _ = std::io::Write::write_all(
        &mut std::io::stdout().lock(),
        format!(
            r#"cnav {version} — fast TUI directory navigator (path on stdout, TUI on stderr)

Usage:
  cnav [--base cwd|home] [--] [<query>...]
                  Filter directories up to 4 levels deep; jump if the match is unique.
                  A same-name project bookmark pointing elsewhere is listed first instead.
                  Optional project index fallback when the tree has no match.
  cnav <path>     Jump directly to an existing path
  cnav --complete <prefix>
                  Print TAB-completion candidates (one per line)
  cnav --json [--limit N] [--base cwd|home] <query>
                  Non-interactive search as JSON (default limit: 200)
  cnav --print0   Terminate the selected path with NUL instead of newline
  cnav doctor     Self-check JSON (same as --doctor)
  cnav init [zsh|bash|fish]
                  Print shell wrapper + completion script (eval or source)
  cnav projects [list|path|add|remove]
                  Manage the optional project bookmark index (see cnav projects --help)

Keys (mobile-first):
  ⏎        Browse: open highlighted item (empty list = stay) / Search: jump to highlighted
  number+⏎ Browse: open nth item; Search: jump by number if no exact name
  name+/   Open highlighted directory in search mode
  ⌫        Delete char; when query is empty = go up
  ..+⏎     Go up
  Esc      Stay in the current virtual directory   ^C cancel
  ↑↓/Tab/Ctrl-N/P move highlight (desktop convenience)

Environment:
  CNAV_SEARCH_BASE=cwd|home   Search base (default: cwd)
  CNAV_THEME=auto|dark|light|ansi|mono   dark/light follow the terminal; mono is monochrome
  CNAV_ACCENT=#RRGGBB         Accent color (default blue #60A5FA)
  CNAV_DEPTH=1..8             Maximum scan depth (default: 4)
  CNAV_SKIP_NAMES=a,b         Extra directory names to prune
  CNAV_PROJECTS=<path>|off    Project index YAML (default: $XDG_CONFIG_HOME/cnav/projects.yaml)
  CNAV_CONFIG=<path>          Config file (default: $XDG_CONFIG_HOME/cnav/config.toml)

Config file keys (flat key = value; env overrides config):
  search_base, theme, accent, depth, skip_names, projects

Other:
  cnav --doctor   Self-check JSON
  cnav --version
"#,
            version = env!("CARGO_PKG_VERSION")
        )
        .as_bytes(),
    );
}

// ---------- doctor（自检契约：tool/ok/version/checks[]）----------

#[derive(serde::Serialize)]
struct Check {
    name: &'static str,
    ok: Option<bool>,
    status: &'static str, // ok | warn | fail | skip
    detail: String,
}

impl Check {
    fn ok(name: &'static str, detail: String) -> Self {
        Self {
            name,
            ok: Some(true),
            status: "ok",
            detail,
        }
    }
    fn warn(name: &'static str, detail: String) -> Self {
        Self {
            name,
            ok: None,
            status: "warn",
            detail,
        }
    }
    fn skip(name: &'static str, detail: String) -> Self {
        Self {
            name,
            ok: None,
            status: "skip",
            detail,
        }
    }
    fn fail(name: &'static str, detail: String) -> Self {
        Self {
            name,
            ok: Some(false),
            status: "fail",
            detail,
        }
    }
}

fn run_doctor() -> ExitCode {
    let mut checks = vec![Check::ok(
        "version",
        format!("cnav {}", env!("CARGO_PKG_VERSION")),
    )];

    if projects::available() {
        checks.push(Check::ok(
            "projects-yaml",
            projects::state_file().display().to_string(),
        ));
    } else if projects::configured() {
        let idx = projects::state_file();
        let detail = if idx.is_dir() {
            format!("project index path is a directory: {}", idx.display())
        } else {
            format!("project index file not found: {}", idx.display())
        };
        checks.push(Check::warn("projects-yaml", detail));
    } else {
        checks.push(Check::skip(
            "projects-yaml",
            "optional project index not configured (CNAV_PROJECTS or ~/.config/cnav/projects.yaml)"
                .into(),
        ));
    }

    // history 状态文件可写：检查真实目标、读取权限、锁和所在目录写入
    let state = History::state_file();
    let target = crate::fsutil::resolve_target(&state);
    let parent = target
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    match std::fs::create_dir_all(parent) {
        Ok(()) => {
            let mut failure: Option<String> = None;
            if target.is_dir() {
                failure = Some("is a directory".to_string());
            } else if target.exists() {
                if let Err(e) = std::fs::File::open(&target) {
                    failure = Some(format!("cannot read: {e}"));
                }
            }
            if failure.is_none() {
                match crate::fsutil::lock_exclusive(&state) {
                    Err(e) => failure = Some(format!("cannot lock: {e}")),
                    Ok(_lock) => {
                        let probe = parent.join(format!(".history.probe-{}", std::process::id()));
                        match std::fs::write(&probe, b"ok") {
                            Ok(()) => {
                                let _ = std::fs::remove_file(&probe);
                            }
                            Err(e) => failure = Some(e.to_string()),
                        }
                    }
                }
            }
            match failure {
                Some(msg) => checks.push(Check::fail(
                    "history-writable",
                    format!("{}: {msg}", state.display()),
                )),
                None => checks.push(Check::ok("history-writable", state.display().to_string())),
            }
        }
        Err(e) => checks.push(Check::fail(
            "history-writable",
            format!("{}: {e}", state.display()),
        )),
    }

    // 项目索引真实探一发（未配置则 skip）
    if projects::available() {
        match projects::find_projects("cnav") {
            Ok(ps) => checks.push(Check::ok(
                "projects-find",
                format!("index OK, {} projects matched", ps.len()),
            )),
            Err(e) => checks.push(Check::warn(
                "projects-find",
                format!("project index parse error: {e}"),
            )),
        }
    } else if projects::configured() {
        checks.push(Check::warn(
            "projects-find",
            "not checked (index unavailable)".into(),
        ));
    } else {
        checks.push(Check::skip(
            "projects-find",
            "optional project index not configured".into(),
        ));
    }

    let any_fail = checks.iter().any(|c| c.status == "fail");
    let any_real = checks.iter().any(|c| c.status == "ok");
    let ok: Option<bool> = if any_fail {
        Some(false)
    } else if any_real {
        Some(true)
    } else {
        None
    };

    let out = serde_json::json!({
        "tool": "cnav",
        "ok": ok,
        "version": env!("CARGO_PKG_VERSION"),
        "checks": checks,
    });
    out_line(&out.to_string());
    if any_fail {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| (*s).to_string()).collect()
    }

    #[test]
    fn parses_subcommands_and_flags() {
        assert!(parse_args(&args(&["doctor"])).unwrap().doctor);
        assert!(parse_args(&args(&["--doctor"])).unwrap().doctor);
        let o = parse_args(&args(&["--json", "--base", "home", "foo", "bar"])).unwrap();
        assert!(o.json);
        assert_eq!(o.base, Some(SearchBase::Home));
        assert_eq!(o.query, ["foo", "bar"]);
        let o = parse_args(&args(&["--base=cwd", "--", "--doctor"])).unwrap();
        assert_eq!(o.base, Some(SearchBase::Cwd));
        assert_eq!(o.query, ["--doctor"]);
        let o = parse_args(&args(&["--json", "--limit", "5", "foo"])).unwrap();
        assert_eq!(o.limit, Some(5));
        assert!(parse_args(&args(&["--limit", "0", "foo"])).is_err());
        let o = parse_args(&args(&["init", "fish"])).unwrap();
        assert_eq!(o.init.as_deref(), Some("fish"));
        let o = parse_args(&args(&["--complete", "foo"])).unwrap();
        assert_eq!(o.complete.as_deref(), Some("foo"));
        let o = parse_args(&args(&["projects", "add", "demo"])).unwrap();
        assert_eq!(
            o.projects.as_deref(),
            Some(&["add".to_string(), "demo".to_string()][..])
        );
    }

    #[test]
    fn rejects_unknown_flags_and_bad_base() {
        assert!(parse_args(&args(&["--nope"])).is_err());
        assert!(parse_args(&args(&["-z"])).is_err());
        assert!(parse_args(&args(&["--base", "root"])).is_err());
        assert!(parse_args(&args(&["init", "zsh", "extra"])).is_err());
        assert!(parse_args(&args(&["doctor", "extra"])).is_err());
    }

    #[test]
    fn normalizes_logical_paths() {
        assert_eq!(normalize_path(Path::new("/a/./b/")), PathBuf::from("/a/b"));
        assert_eq!(
            normalize_path(Path::new("/a/b/../c")),
            PathBuf::from("/a/c")
        );
        assert_eq!(normalize_path(Path::new("/..")), PathBuf::from("/"));
        assert_eq!(normalize_path(Path::new("/a/../../b")), PathBuf::from("/b"));
        assert_eq!(normalize_path(Path::new("a/./b/..")), PathBuf::from("a"));
        assert_eq!(normalize_path(Path::new(".")), PathBuf::from("."));
        assert_eq!(normalize_path(Path::new("../a")), PathBuf::from("../a"));
        assert_eq!(
            normalize_path(Path::new("../../a")),
            PathBuf::from("../../a")
        );
    }
}
