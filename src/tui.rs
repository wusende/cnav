// 全屏 TUI（ratatui）。渲染走 stderr，stdout 留给最终选中的路径——
// 这是外部进程改不了 shell cwd 的解法：打印路径，zsh 包装函数负责 cd。
//
// 性能设计：
// - 秒开：main 只同步扫 depth-1（~1ms），全树后台线程扫描，就绪后自动合并进列表
// - 项目索引兜底异步化：后台查，到了自动上屏，UI 不冻结
// - 事件循环 poll(120ms)：后台结果到达时无需按键也会重绘
//
// 交互语义（保留旧 c 的肌肉记忆）：
//   浏览模式（无参数）：空查询列表 = 当前层子目录，字典序，带序号
//     ⏎ 停在此层（旧「回车停在这里」）· 数字+⏎ 下钻第 n 项（旧编号下钻）
//     敲名字 → 切搜索 · ⌫（空查询时）/「..」+⏎ 上一级
//   搜索模式（带关键词或敲了名字）：实时过滤打分列表，无序号（数字此时是查询字符）
//     ⏎ 跳高亮项 · 名字+/ 下钻该项
//     树内 0 命中且全树就绪 → 自动切可选项目索引兜底
//   Esc = 停在当前虚拟目录；Ctrl-C = 取消不动；? = 键位帮助层

use std::io::{IsTerminal, Write, stderr};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, channel};
use std::sync::{Arc, Once};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Clear, List, ListState, Paragraph};

use crate::history::History;
use crate::projects::{self, Project};
use crate::score;
use crate::theme::Palette;
use crate::walk::{self, Pool};

pub enum Outcome {
    /// 选中的绝对路径（跳转目标或「停在此处」的虚拟目录）
    Path(PathBuf),
    Cancel,
}

#[derive(Clone)]
enum Row {
    /// 目录候选；rel 保留原始字节，mark = basename 显示串内命中下标，frec = 常用加成分
    Dir {
        rel: PathBuf,
        mark: Vec<usize>,
        frec: u32,
        drillable: bool,
    },
    Res(Project),
}

fn is_digit_query(q: &str) -> bool {
    !q.is_empty() && q.chars().all(|c| c.is_ascii_digit())
}

/// 高亮身份比较：后台数据到达重建列表后按身份恢复定位（Dir=rel，Res=id）
fn same_row(a: &Row, b: &Row) -> bool {
    match (a, b) {
        (Row::Dir { rel: r1, .. }, Row::Dir { rel: r2, .. }) => r1 == r2,
        (Row::Res(p1), Row::Res(p2)) => p1.id == p2.id,
        _ => false,
    }
}

/// 两条绝对路径是否同一目录：字面相同即可；否则比物理路径
/// （搜索基点可能是 symlink 视角，书签里存的却是真实路径）。
fn same_dir(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(x), Ok(y)) => x == y,
        _ => false,
    }
}

pub fn run(
    base: PathBuf,
    pool: Pool,
    query: String,
    hist: History,
    pool_is_full: bool,
) -> Result<Outcome> {
    let browsing = query.is_empty(); // 无参数启动 → 浏览模式
    let mut app = App {
        base,
        pool,
        query,
        hist,
        browsing,
        query_touched: false,
        rows: Vec::new(),
        sel: 0,
        res_cache: Default::default(),
        res_active: false,
        res_pending: None,
        status: None,
        help_open: false,
        scanning: !pool_is_full,
        pool_complete: pool_is_full,
        walk_rx: None,
        res_rx: None,
        drillable: Default::default(),
        pal: Palette::detect(), // 主题只探测一次（deepseek 评审）
        walk_gen: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
        total_hits: 0,
        tree_empty: false,
        pending_auto: None,
        empty_note: None,
        background_changed: false,
        state: ListState::default(),
    };
    if !pool_is_full {
        // main 已经同步读过当前层：后台只补全树，不重复读根目录
        app.spawn_full_walk(true);
    }
    // 带查询启动：项目索引提前在后台查，全树就绪时才能立刻裁决「同名书签 vs 树内目录」
    if !app.query.is_empty() && projects::available() {
        let q = app.scored_query().to_string();
        app.spawn_res(&q);
    }
    app.refresh();
    if let Some(outcome) = app.wait_briefly_for_auto_jump() {
        return Ok(outcome);
    }
    // cwd 已被删（物理 getcwd 失败回落 home）：让用户知道为什么不在原目录
    if std::env::current_dir().is_err() {
        app.set_status("original directory no longer exists; starting from HOME".into());
    }

    install_panic_hook();
    let interrupted = Arc::new(AtomicBool::new(false));
    for sig in [
        signal_hook::consts::signal::SIGTERM,
        signal_hook::consts::signal::SIGHUP,
        signal_hook::consts::signal::SIGINT,
    ] {
        let _ = signal_hook::flag::register(sig, Arc::clone(&interrupted));
    }

    let mut guard = TermGuard::enter()?;
    let mut terminal = Terminal::new(CrosstermBackend::new(stderr()))?;

    let mut dirty = true;
    loop {
        if interrupted.load(Ordering::Relaxed) {
            guard.finish(&mut terminal)?;
            return Ok(Outcome::Cancel);
        }
        if dirty {
            terminal.draw(|f| ui(f, &app))?;
            dirty = false;
        }
        // 有后台任务在途时 30ms 节拍收结果（自动跳转不被轮询节拍拖慢）；
        // 仅有瞬时提示时 120ms 足够；纯等按键 1s 一次，顺便检查信号标志。
        let timeout = if app.scanning || app.res_rx.is_some() {
            Duration::from_millis(30)
        } else if app.status.is_some() {
            Duration::from_millis(120)
        } else {
            // Short poll cap so SIGTERM/SIGHUP/SIGINT flags are noticed promptly
            // even when no terminal input arrives (signals may restart poll).
            Duration::from_millis(100)
        };
        if crossterm::event::poll(timeout).context("failed to poll terminal event")? {
            match crossterm::event::read()? {
                crossterm::event::Event::Key(k) => {
                    if k.kind == crossterm::event::KeyEventKind::Press {
                        if let Some(outcome) = app.on_key(k.code, k.modifiers) {
                            guard.finish(&mut terminal)?;
                            return Ok(outcome);
                        }
                        dirty = true;
                    }
                }
                crossterm::event::Event::Resize(_, _) => dirty = true,
                _ => {}
            }
        }
        if interrupted.load(Ordering::Relaxed) {
            guard.finish(&mut terminal)?;
            return Ok(Outcome::Cancel);
        }
        if let Some(outcome) = app.absorb_background() {
            guard.finish(&mut terminal)?;
            return Ok(outcome);
        }
        if app.background_changed {
            dirty = true;
            app.background_changed = false;
        }
        // 瞬时提示 4s 到期：清掉并重画一次（不依赖 status_fresh 每帧过滤）
        if let Some((_, t)) = &app.status {
            if t.elapsed() >= Duration::from_secs(4) {
                app.status = None;
                dirty = true;
            }
        }
    }
}

fn install_panic_hook() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let prev = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            let _ = crossterm::terminal::disable_raw_mode();
            let _ = crossterm::execute!(
                std::io::stderr(),
                crossterm::terminal::LeaveAlternateScreen,
                crossterm::cursor::Show
            );
            let _ = std::io::stderr().flush();
            prev(info);
        }));
    });
}

/// 浏览模式当前层是否展示该目录：只看直接子目录，且排除隐藏目录
fn is_visible_top_dir(rel: &Path) -> bool {
    rel.components().count() == 1
        && rel
            .file_name()
            .is_some_and(|n| !n.to_string_lossy().starts_with('.'))
}

/// 单字符替换控制字符（保持 char 数不变，命中下标仍对齐），避免目录名里的控制序列污染终端。
fn sanitize_display(s: &str) -> String {
    s.chars()
        .map(|c| if c.is_control() { '?' } else { c })
        .collect()
}

/// raw mode / alternate screen 的进出场管理，提前返回或 panic 也能恢复终端
struct TermGuard {
    done: bool,
}

impl TermGuard {
    fn enter() -> Result<Self> {
        use crossterm::terminal::{EnterAlternateScreen, enable_raw_mode};
        if !stderr().is_terminal() {
            anyhow::bail!("stderr is not a TTY; refusing to start the TUI");
        }
        enable_raw_mode()?;
        crossterm::execute!(stderr(), EnterAlternateScreen)?;
        Ok(Self { done: false })
    }

    fn finish(&mut self, terminal: &mut Terminal<CrosstermBackend<std::io::Stderr>>) -> Result<()> {
        // 清理步骤互不短路：SSH 抖动时写失败也要把 raw mode 恢复掉，最后才置 done
        // （glm 评审：先置 done 再清理，失败时 Drop 兜底被跳过，终端泄漏 raw mode）
        let mut first_err = None;
        if let Err(e) = terminal.show_cursor() {
            first_err = Some(e);
        }
        let _ = crossterm::execute!(stderr(), crossterm::terminal::LeaveAlternateScreen);
        if let Err(e) = crossterm::terminal::disable_raw_mode() {
            first_err.get_or_insert(e);
        }
        let _ = stderr().flush();
        self.done = true;
        match first_err {
            Some(e) => Err(e.into()),
            None => Ok(()),
        }
    }
}

impl Drop for TermGuard {
    fn drop(&mut self) {
        if self.done {
            return;
        }
        use crossterm::terminal::disable_raw_mode;
        let _ = crossterm::execute!(stderr(), crossterm::terminal::LeaveAlternateScreen);
        let _ = disable_raw_mode();
    }
}

type ResRx = Receiver<anyhow::Result<Vec<Project>>>;

enum WalkMsg {
    /// depth-1 快照，先让界面有列表
    Partial(Pool),
    /// 全树完成
    Full(Pool),
}

type WalkRx = Receiver<(u64, WalkMsg)>;

struct App {
    base: PathBuf,
    pool: Pool,
    query: String,
    hist: History,
    /// 无参数启动的会话；纯数字查询在此模式下保留浏览列表、按序号下钻。
    /// 搜索会话里把查询删空 = 回到浏览会话（显示与行为一致，luna/haiku 评审）
    browsing: bool,
    /// 用户改过查询词 → 后台全树就绪后不自动秒跳
    query_touched: bool,
    rows: Vec<Row>,
    sel: usize,
    res_cache: std::collections::HashMap<String, Vec<Project>>,
    res_active: bool,
    /// 当前有项目索引查询在飞时，只记住最新待查 query，最多一个后台查询并发
    res_pending: Option<String>,
    status: Option<(String, Instant)>,
    help_open: bool,
    /// 全树后台扫描进行中（depth-1 候选先上屏）
    scanning: bool,
    /// pool 是否是完整的全树（用于下钻时安全复用已知子树）
    pool_complete: bool,
    walk_rx: Option<WalkRx>,
    res_rx: Option<(String, ResRx)>,
    /// 全树里哪些目录有孩子（决定 › 标记）；depth-1 阶段为空
    drillable: std::collections::HashSet<PathBuf>,
    /// 主题：启动时探测一次
    pal: Palette,
    /// 全树扫描 generation：新扫描启动作废旧线程
    walk_gen: std::sync::Arc<std::sync::atomic::AtomicU64>,
    /// 打分总命中数（rows 截断到 MAX_ROWS 后标题仍显示全量）
    total_hits: usize,
    /// 最近一次刷新时树内候选为空（「项目索引里只有一个项目就直跳」只在树内确实没有时成立）
    tree_empty: bool,
    /// 全树就绪后挂起的秒跳候选：等项目索引裁决同名书签（见 decide_auto_jump）再决定跳还是列出来
    pending_auto: Option<PathBuf>,
    /// 空态持久说明（双零/项目索引失败），画在列表区，直到查询变化才消失
    empty_note: Option<String>,
    /// absorb 是否带来了新数据（驱动 dirty 重绘）
    background_changed: bool,
    state: ListState,
}

/// 候选渲染上限：ratatui 只画可见行，但 items 全量构建是浪费；打分候选可能上万（deepseek P0-1）
const MAX_ROWS: usize = 200;
/// 项目索引查询结果缓存上限，防止长会话随便记下所有 query。
const MAX_RES_CACHE: usize = 64;
/// 查询模式下进入 TUI 前短暂等待全树扫描的宽限期：
/// 能在宽限内完成就自动跳转/带着完整结果开界面，避免进入 alternate screen 又立刻退出闪一下；
/// 超过宽限仍未扫完则先开 TUI，后台扫描继续。
const PRE_TUI_SCAN_GRACE: Duration = Duration::from_millis(200);

impl App {
    // ---------- 后台任务 ----------

    /// `shallow_ready`：调用方手里的 pool 已是当前层的完整列表（main 同步读过、下钻时从
    /// 全树切出），后台只补全树；否则先发一份 depth-1 快照让界面有列表可画。
    fn spawn_full_walk(&mut self, shallow_ready: bool) {
        // generation 取消：新扫描启动作废旧线程，连续换目录不再叠加 IO（deepseek 评审）
        self.pool_complete = false;
        self.walk_gen
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let my_gen = self.walk_gen.load(std::sync::atomic::Ordering::Relaxed);
        let (tx, rx) = channel();
        let base = self.base.clone();
        let walk_gen = std::sync::Arc::clone(&self.walk_gen);
        self.walk_rx = Some(rx);
        std::thread::spawn(move || {
            if !shallow_ready {
                // 先发 depth-1 快照，界面无需在按键路径同步 readdir；随后补全树。
                let quick = walk::shallow(&base, true);
                if walk_gen.load(std::sync::atomic::Ordering::Relaxed) == my_gen {
                    let _ = tx.send((my_gen, WalkMsg::Partial(quick)));
                }
            }
            // 全树一律含隐藏目录（剪枝名单挡大头），放不放行由打分按查询词决定
            let full = walk::walk_cancellable(
                &base,
                true,
                walk::configured_max_depth(),
                &walk_gen,
                my_gen,
            );
            let _ = tx.send((my_gen, WalkMsg::Full(full)));
        });
    }

    fn spawn_res(&mut self, q: &str) {
        // 缓存命中不重发
        if self.res_cache.contains_key(q) {
            return;
        }
        // 已有查询在飞：只记最新 pending，避免逐键并发线程/解析
        if let Some((q0, _)) = &self.res_rx {
            if q0 != q {
                self.res_pending = Some(q.to_string());
            }
            return;
        }
        let (tx, rx) = channel();
        self.res_rx = Some((q.to_string(), rx));
        let q = q.to_string();
        std::thread::spawn(move || {
            let out = if projects::available() {
                projects::find_projects(&q)
            } else {
                Ok(Vec::new())
            };
            let _ = tx.send(out);
        });
    }

    /// 进入 TUI 前短暂等待后台扫描/项目查询；若在这段宽限内已经可以自动秒跳，
    /// 直接返回跳转结果（不进入 alternate screen，不闪屏）。
    fn wait_briefly_for_auto_jump(&mut self) -> Option<Outcome> {
        if self.pool_complete || self.query.is_empty() {
            return None;
        }
        let deadline = Instant::now() + PRE_TUI_SCAN_GRACE;
        loop {
            if let Some(outcome) = self.absorb_background() {
                return Some(outcome);
            }
            // 全树就绪、且没有挂着等项目索引裁决的秒跳 → 可以开界面了
            if self.pool_complete && self.pending_auto.is_none() {
                return None;
            }
            let now = Instant::now();
            if now >= deadline {
                return None;
            }
            // 阻塞在通道上等结果到达，而不是睡一小段再轮询：秒跳不必多等一个节拍
            if let Some(outcome) =
                self.wait_background((deadline - now).min(Duration::from_millis(50)))
            {
                return Some(outcome);
            }
        }
    }

    /// 阻塞等任一后台结果，最多 `max`；到了就直接吸收（返回值含义同 absorb_background）。
    /// 全树在途先等全树；全树已就绪、秒跳还挂着时等的就是项目索引结果。
    fn wait_background(&mut self, max: Duration) -> Option<Outcome> {
        if let Some(rx) = self.walk_rx.as_ref() {
            return match rx.recv_timeout(max) {
                Ok(msg) => self.absorb_walk(msg),
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => self.walk_gone(),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => None,
            };
        }
        if let Some((q, rx)) = self.res_rx.as_ref() {
            let (q, rx) = (q.clone(), rx);
            return match rx.recv_timeout(max) {
                Ok(result) => {
                    self.res_rx = None;
                    self.absorb_res(q, result)
                }
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                    self.res_rx = None;
                    self.res_gone(&q)
                }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => None,
            };
        }
        // 两路都没有在途的结果（下一轮 absorb 会补发挂起的索引查询）：别空转
        std::thread::sleep(max.min(Duration::from_millis(1)));
        None
    }

    /// 吸收后台结果；全树就绪且查询未动过时按旧语义自动秒跳。
    /// 自动跳规则：精确匹配最浅层唯一 → 跳；无精确且打分候选唯一 → 跳（旧 cands==1）。
    /// 候选要先过项目索引这一关：有同名书签指向别处就不跳，列出来让用户挑（decide_auto_jump）。
    fn absorb_background(&mut self) -> Option<Outcome> {
        match self.walk_rx.as_ref().map(|rx| rx.try_recv()) {
            Some(Ok(msg)) => {
                if let Some(outcome) = self.absorb_walk(msg) {
                    return Some(outcome);
                }
            }
            Some(Err(std::sync::mpsc::TryRecvError::Disconnected)) => {
                self.walk_gone();
            }
            Some(Err(std::sync::mpsc::TryRecvError::Empty)) | None => {}
        }
        match self
            .res_rx
            .as_ref()
            .map(|(q, rx)| (q.clone(), rx.try_recv()))
        {
            Some((q, Ok(result))) => {
                self.res_rx = None;
                if let Some(outcome) = self.absorb_res(q, result) {
                    return Some(outcome);
                }
            }
            Some((q, Err(std::sync::mpsc::TryRecvError::Disconnected))) => {
                self.res_rx = None;
                self.res_gone(&q);
            }
            Some((_, Err(std::sync::mpsc::TryRecvError::Empty))) | None => {}
        }
        // 上一次项目索引查询结束后，如果还有最新 pending 且没有缓存，再补发一次
        if self.res_rx.is_none() {
            if let Some(pq) = self.res_pending.take() {
                if pq == self.scored_query() && !self.res_cache.contains_key(&pq) {
                    self.spawn_res(&pq);
                }
            }
        }
        None
    }

    /// 处理扫描线程的一条消息；generation 已过期（期间换了目录）的直接丢弃。
    fn absorb_walk(&mut self, (generation, msg): (u64, WalkMsg)) -> Option<Outcome> {
        if generation != self.walk_gen.load(std::sync::atomic::Ordering::Relaxed) {
            return None;
        }
        match msg {
            WalkMsg::Partial(pool) => {
                self.pool = pool;
                self.drillable.clear();
                self.scanning = true;
                self.refresh_keep_sel();
                self.background_changed = true;
            }
            WalkMsg::Full(pool) => {
                self.walk_rx = None;
                self.scanning = false;
                self.pool_complete = true;
                self.drillable = pool
                    .dirs
                    .iter()
                    .filter_map(|rel| {
                        rel.parent()
                            .filter(|p| !p.as_os_str().is_empty())
                            .map(Path::to_path_buf)
                    })
                    .collect();
                self.pool = pool;
                // 查询没动过：全树里的唯一候选可以秒跳；项目索引结果未到就先挂起
                self.pending_auto = if self.query_touched || self.query.is_empty() {
                    None
                } else {
                    self.unique_tree_match()
                };
                if let Some(p) = self.decide_auto_jump() {
                    return Some(Outcome::Path(p));
                }
                // 命令行带来的查询（没动过）：高亮回到最佳候选；用户动过：保留其高亮项
                if self.query_touched {
                    self.refresh_keep_sel();
                } else {
                    self.refresh();
                }
                self.background_changed = true;
            }
        }
        None
    }

    /// 扫描线程没了（panic）：把「静默卡死」变成「可见降级」（glm 评审）
    fn walk_gone(&mut self) -> Option<Outcome> {
        self.walk_rx = None;
        self.scanning = false;
        self.pool_complete = false;
        self.pending_auto = None;
        self.set_status("full-tree scan interrupted; keeping current level".into());
        self.refresh_keep_sel();
        self.background_changed = true;
        None
    }

    /// 项目索引查询结果落库。结果属于当前查询时才裁决秒跳 / 刷新列表。
    fn absorb_res(&mut self, q: String, result: anyhow::Result<Vec<Project>>) -> Option<Outcome> {
        let current = q == self.scored_query();
        match result {
            Ok(projects) => {
                while self.res_cache.len() >= MAX_RES_CACHE {
                    let Some(k) = self.res_cache.keys().next().cloned() else {
                        break;
                    };
                    self.res_cache.remove(&k);
                }
                self.res_cache.insert(q.clone(), projects);
                if !current {
                    return None;
                }
                // 挂起的秒跳：索引结果到了，现在能裁决
                if let Some(p) = self.decide_auto_jump() {
                    return Some(Outcome::Path(p));
                }
                // 旧 _c_from_res 语义：树内确实没有候选，且索引里只有一个项目 →
                // 直接跳，不问（查询没动过时）
                let single = !self.query_touched
                    && self.pool_complete
                    && self.tree_empty
                    && self.res_cache.get(&q).is_some_and(|ps| ps.len() == 1);
                if single {
                    if let Some(path) = self.res_cache.get(&q).and_then(|ps| ps[0].path.clone()) {
                        return Some(Outcome::Path(path));
                    }
                }
                if self.query_touched {
                    self.refresh_keep_sel();
                } else {
                    self.refresh();
                }
                self.background_changed = true;
            }
            Err(e) => {
                if !current {
                    return None;
                }
                let msg = format!("project index query failed: {e}");
                self.empty_note = Some(msg.clone());
                self.set_status(msg);
                self.background_changed = true;
                // 索引读不了就无从裁决同名书签：挂起的秒跳按旧语义照常跳
                return self.jump_pending_without_index();
            }
        }
        None
    }

    /// 项目索引查询线程没了（panic）：可见降级；属于当前查询时，挂起的秒跳按旧语义照常跳。
    fn res_gone(&mut self, q: &str) -> Option<Outcome> {
        if q != self.scored_query() {
            return None;
        }
        let msg = "project index query interrupted".to_string();
        self.empty_note = Some(msg.clone());
        self.set_status(msg);
        self.background_changed = true;
        self.jump_pending_without_index()
    }

    /// 没有项目索引可用（未配置 / 读不了）时的秒跳：无从裁决同名书签，按旧语义直接跳。
    fn jump_pending_without_index(&mut self) -> Option<Outcome> {
        self.pending_auto.take().map(Outcome::Path)
    }

    /// 参与打分的查询词：「名字+/」的尾部 / 只是 Enter 的下钻信号，不参与打分
    fn scored_query(&self) -> &str {
        self.query.strip_suffix('/').unwrap_or(&self.query)
    }

    /// 全树里的唯一秒跳候选（旧语义还原，haiku 评审：规则别只看总候选数）：
    /// 精确匹配最浅层唯一 → 它；无精确匹配且打分候选唯一 → 它。
    fn unique_tree_match(&self) -> Option<PathBuf> {
        match score::shallowest_exact(&self.pool, &self.query) {
            exacts if exacts.len() == 1 => Some(self.base.join(exacts[0])),
            exacts if exacts.is_empty() => {
                // 无精确匹配 → 打分候选唯一 → 跳
                let (hits, total) =
                    score::score_all_with_total(&self.pool, &self.query, &self.hist, Some(1));
                (total == 1 && hits.len() == 1).then(|| self.base.join(&hits[0].rel))
            }
            _ => None, // 精确多层 → 列表里挑（浅层在前）
        }
    }

    /// 项目索引里与查询同名（不分大小写）的可用书签；索引结果还没到则返回 None，并保证查询已发出。
    fn exact_name_projects(&mut self, q: &str) -> Option<Vec<Project>> {
        if !projects::available() {
            return Some(Vec::new());
        }
        if let Some(ps) = self.res_cache.get(q) {
            let ql = q.to_lowercase();
            return Some(
                ps.iter()
                    .filter(|p| p.name.to_lowercase() == ql)
                    .cloned()
                    .collect(),
            );
        }
        self.spawn_res(q);
        None
    }

    /// 裁决挂起的秒跳。项目索引里若有与查询同名、却指向别处的书签，树里那个唯一候选就不该
    /// 悄悄赢：不跳，留在列表里让用户挑（书签排最前）。索引结果未到 → 继续挂起，返回 None。
    fn decide_auto_jump(&mut self) -> Option<PathBuf> {
        let target = self.pending_auto.clone()?;
        let q = self.scored_query().to_string();
        // 索引结果未到（None）→ 继续挂起
        let bookmarks = self.exact_name_projects(&q)?;
        self.pending_auto = None;
        let conflict = bookmarks
            .iter()
            .filter_map(|p| p.path.as_ref())
            .any(|b| !same_dir(b, &target));
        if conflict {
            self.set_status(
                "this name matches both a project bookmark and a directory; pick one".into(),
            );
            return None;
        }
        Some(target)
    }

    // ---------- 状态刷新 ----------

    fn refresh(&mut self) {
        self.refresh_inner(true)
    }

    /// 后台数据到达用：保留用户当前高亮项（按身份定位），不跳回第一行
    /// （glm/luna/haiku 三家共识：静默换选中违反「Enter 作用于高亮」）
    fn refresh_keep_sel(&mut self) {
        self.refresh_inner(false)
    }

    fn refresh_inner(&mut self, reset_sel: bool) {
        // 高亮身份快照：恢复定位用（Dir 按 rel，Res 按 id）
        let prev = if reset_sel {
            None
        } else {
            self.rows.get(self.sel).cloned()
        };

        self.res_active = false;
        self.rows.clear();
        self.empty_note = None;
        self.total_hits = 0;
        self.tree_empty = false;

        let digit_browse = self.browsing && is_digit_query(&self.query);
        if self.query.is_empty() || digit_browse {
            // 浏览：当前层子目录，字典序（pool 已排序）；
            // 隐藏目录不列（旧 _c_browse 的 -not -name '.*' 语义），想进就用直接路径
            let mut browsed = 0usize;
            for rel in &self.pool.dirs {
                if browsed >= MAX_ROWS {
                    break;
                }
                if is_visible_top_dir(rel) {
                    let frec = self.hist.frec_key(&self.base.join(rel).to_string_lossy());
                    self.rows.push(Row::Dir {
                        rel: rel.clone(),
                        mark: Vec::new(),
                        frec,
                        drillable: self.drillable.contains(rel),
                    });
                    browsed += 1;
                }
            }
            self.total_hits = browsed;
            // 有截断时说明还有更多：以非隐藏 depth-1 总数为准
            if browsed >= MAX_ROWS {
                self.total_hits = self
                    .pool
                    .dirs
                    .iter()
                    .filter(|r| is_visible_top_dir(r))
                    .count();
            }
            if browsed == 0 {
                self.empty_note =
                    Some("no subdirectories here (hidden entries are not shown)".to_string());
            }
        } else {
            // 「名字+/」下钻：尾部 / 不参与打分，只作为 Enter 的下钻信号（luna 评审）
            let scored_query = self.query.strip_suffix('/').unwrap_or(&self.query);
            let (hits, total) =
                score::score_all_with_total(&self.pool, scored_query, &self.hist, Some(MAX_ROWS));
            self.total_hits = total;
            self.tree_empty = hits.is_empty();
            if hits.is_empty() {
                if self.scanning {
                    self.empty_note =
                        Some("scanning full tree... (filtering current level first)".to_string());
                } else {
                    // 可选项目索引兜底（异步，到货自动上屏）
                    let q = scored_query.to_string();
                    if projects::available() {
                        self.spawn_res(&q);
                        if let Some(cached) = self.res_cache.get(&q) {
                            if cached.is_empty() {
                                // 双零：持久说明画在列表区，不靠 4s status
                                self.empty_note =
                                    Some(format!("no match for \"{q}\" in tree or project index"));
                            } else {
                                self.res_active = true;
                                for p in cached.clone().into_iter().take(MAX_ROWS) {
                                    self.rows.push(Row::Res(p));
                                }
                            }
                        } else {
                            self.empty_note = Some(format!(
                                "no match for \"{q}\" in tree; querying project index..."
                            ));
                        }
                    } else {
                        self.empty_note = Some(format!("no match for \"{q}\" in tree"));
                    }
                }
            } else {
                // 与查询同名的项目书签排最前：书签是用户显式标的，不该被某个恰好同名的
                // 下级目录悄悄压掉（秒跳同理，见 decide_auto_jump）。
                // 书签指向的就是树里那条时不重复列。
                let q = scored_query.to_string();
                let bookmarks = self.exact_name_projects(&q).unwrap_or_default();
                for p in &bookmarks {
                    self.rows.push(Row::Res(p.clone()));
                }
                for h in hits.into_iter().take(MAX_ROWS) {
                    let is_bookmarked = h.tier == 0 && !bookmarks.is_empty() && {
                        let path = self.base.join(&h.rel);
                        bookmarks
                            .iter()
                            .filter_map(|p| p.path.as_ref())
                            .any(|b| same_dir(b, &path))
                    };
                    if is_bookmarked {
                        continue;
                    }
                    let drillable = self.drillable.contains(&h.rel);
                    self.rows.push(Row::Dir {
                        rel: h.rel,
                        mark: h.mark,
                        frec: h.frec,
                        drillable,
                    });
                }
            }
        }

        // 恢复或重置高亮
        self.sel = match prev {
            Some(p) => self.rows.iter().position(|r| same_row(r, &p)).unwrap_or(0),
            None => 0,
        };
        if self.rows.is_empty() {
            self.sel = 0;
        }
    }

    fn set_status(&mut self, msg: String) {
        self.status = Some((msg, Instant::now()));
    }

    fn status_fresh(&self) -> Option<&str> {
        self.status
            .as_ref()
            .filter(|(_, t)| t.elapsed() < Duration::from_secs(4))
            .map(|(m, _)| m.as_str())
    }

    // ---------- 目录导航 ----------

    fn drill_into(&mut self, rel: &Path) {
        let new_base = self.base.join(rel);
        // 全树已就绪且目标还没到深度上限：直接从已知池里切出直接子目录，
        // 避免在按键路径同步 readdir 宽目录；随后后台扫描补新基点的全树。
        let can_reuse = self.pool_complete
            && self.walk_rx.is_none()
            && score::depth(rel) < walk::configured_max_depth();
        self.base = new_base;
        if can_reuse {
            let direct: Vec<PathBuf> = self
                .pool
                .dirs
                .iter()
                .filter_map(|p| p.strip_prefix(rel).ok())
                .filter(|rest| rest.components().count() == 1)
                .map(Path::to_path_buf)
                .collect();
            self.pool = Pool {
                base: self.base.clone(),
                include_hidden: true,
                dirs: direct,
            };
            self.drillable.clear();
            self.scanning = true;
            // 列表已从全树切出，后台只补新基点的全树
            self.spawn_full_walk(true);
        } else {
            self.restart_walk();
        }
        self.query.clear();
        // 下钻 = 浏览会话：搜索会话「名字+/」下钻后界面显示浏览态，Enter 语义必须一致
        self.browsing = true;
        self.refresh();
    }

    /// 换目录后：清空旧 base 的相对路径，由后台先发 depth-1 快照再补全树。
    fn restart_walk(&mut self) {
        self.pool = Pool {
            base: self.base.clone(),
            include_hidden: true,
            dirs: Vec::new(),
        };
        self.drillable.clear();
        self.scanning = true;
        self.spawn_full_walk(false);
    }

    fn go_up(&mut self) {
        let Some(parent) = self.base.parent().map(PathBuf::from) else {
            self.set_status("already at the filesystem root".into());
            return;
        };
        self.base = parent;
        self.restart_walk();
        self.query.clear();
        // 到上一级后界面就是浏览态，Enter 语义也必须回到浏览（搜索会话「..」/退格同路径）
        self.browsing = true;
        self.refresh();
    }

    // ---------- 交互 ----------

    fn on_key(
        &mut self,
        code: crossterm::event::KeyCode,
        mods: crossterm::event::KeyModifiers,
    ) -> Option<Outcome> {
        use crossterm::event::{KeyCode as K, KeyModifiers as M};
        // Any key interaction cancels a pending background auto-jump.
        self.query_touched = true;
        self.pending_auto = None;
        // 帮助层优先吃按键
        if self.help_open {
            match (code, mods) {
                (K::Char('c'), M::CONTROL) => return Some(Outcome::Cancel),
                (K::Char('?'), _) | (K::Esc, _) | (K::Enter, _) | (K::Char('q'), M::NONE) => {
                    self.help_open = false;
                }
                _ => {}
            }
            return None;
        }
        match (code, mods) {
            (K::Char('c'), M::CONTROL) => return Some(Outcome::Cancel),
            (K::Esc, _) => return Some(Outcome::Path(self.base.clone())),
            (K::Char('?'), M::NONE) => self.help_open = true,
            (K::Char('u'), M::CONTROL) => {
                self.query.clear();
                self.query_touched = true;
                if !self.browsing {
                    // 与 Backspace 删空一致：清空搜索回到浏览会话
                    self.browsing = true;
                }
                self.refresh();
            }
            (K::Char('n'), M::CONTROL) | (K::Down, _) | (K::Tab, _) => self.move_sel(1),
            (K::Char('p'), M::CONTROL) | (K::Up, _) | (K::BackTab, _) => self.move_sel(-1),
            (K::Enter, _) => return self.on_enter(),
            (K::Backspace, _) => {
                if self.query.pop().is_some() {
                    self.query_touched = true;
                    if self.query.is_empty() && !self.browsing {
                        // 搜索会话删空 = 回到浏览会话：显示与行为保持一致（luna/haiku 评审）
                        self.browsing = true;
                    }
                    self.refresh();
                } else {
                    self.go_up(); // 空查询退格 = 上一级
                }
            }
            (K::Char(c), m) if m.is_empty() || m == M::SHIFT => {
                self.query.push(c);
                self.query_touched = true;
                self.refresh();
            }
            _ => {}
        }
        None
    }

    fn move_sel(&mut self, delta: i32) {
        let len = self.rows.len();
        if len == 0 {
            return;
        }
        let cur = self.sel as i32 + delta;
        self.sel = cur.clamp(0, len as i32 - 1) as usize;
    }

    fn on_enter(&mut self) -> Option<Outcome> {
        if self.query == ".." {
            self.go_up();
            return None;
        }

        // 浏览模式：⏎ = 下钻进高亮项（直觉：选中了就确认）；空列表无处下钻 = 停在此层。
        // 纯数字查询保留旧编号交互：⏎ 下钻第 n 项。「停在此层」统一是 Esc。
        if self.browsing && (self.query.is_empty() || is_digit_query(&self.query)) {
            if self.query.is_empty() {
                return match self.rows.get(self.sel).cloned() {
                    Some(Row::Dir { rel, .. }) => {
                        self.drill_into(&rel);
                        None
                    }
                    _ => Some(Outcome::Path(self.base.clone())),
                };
            }
            let n: usize = self.query.parse().unwrap_or(0);
            if n == 0 || n > self.rows.len() {
                self.set_status(format!("no item {n} (total {} items)", self.rows.len()));
                return None;
            }
            if let Some(Row::Dir { rel, .. }) = self.rows.get(n - 1).cloned() {
                self.drill_into(&rel);
            }
            return None;
        }

        // 搜索模式：名字+/ 下钻该项
        if self.query.ends_with('/') {
            if let Some(Row::Dir { rel, .. }) = self.rows.get(self.sel).cloned() {
                self.drill_into(&rel);
            }
            return None;
        }

        // 纯数字且没有同名精确目录：按序号跳（兜底，和浏览列表编号一致）
        if is_digit_query(&self.query) {
            let n: usize = self.query.parse().unwrap_or(0);
            let has_exact_name = self.rows.iter().any(
                |r| matches!(r, Row::Dir { rel, .. } if score::basename_str(rel) == self.query),
            );
            if !has_exact_name && n >= 1 && n <= self.rows.len() {
                self.sel = n - 1;
            }
        }

        self.jump_highlighted()
    }

    fn jump_highlighted(&mut self) -> Option<Outcome> {
        match self.rows.get(self.sel).cloned() {
            Some(Row::Dir { rel, .. }) => Some(Outcome::Path(self.base.join(&rel))),
            Some(Row::Res(p)) => match &p.path {
                Some(path) => Some(Outcome::Path(path.clone())),
                None => {
                    self.set_status(format!("{} has no usable path field", p.id));
                    None
                }
            },
            None => {
                if self.query.is_empty() {
                    Some(Outcome::Path(self.base.clone()))
                } else {
                    self.set_status("no candidate to open".into());
                    None
                }
            }
        }
    }
}

// ---------- 渲染 ----------

fn ui(f: &mut ratatui::Frame, app: &App) {
    let pal = &app.pal;
    let area = f.area();
    let [title, input, list_area, footer] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Min(1),
        Constraint::Length(1),
    ])
    .areas(area);

    render_title(f, title, app, pal);
    render_input(f, input, app, pal);
    if app.help_open {
        render_help(f, list_area, pal);
    } else {
        render_list(f, list_area, app, pal);
    }
    render_footer(f, footer, app, pal);
}

/// 终端单元格宽度（CJK 全宽=2）；chars().count() 会低估导致反白条断裂（glm 评审）
fn display_width(s: &str) -> usize {
    use unicode_width::UnicodeWidthStr;
    s.width()
}

fn home_display() -> String {
    crate::walk::home_dir().to_string_lossy().into_owned()
}

fn base_display(base: &Path) -> String {
    let home = home_display();
    let raw = base
        .strip_prefix(&home)
        .map(|r| format!("~{}", Path::new("/").join(r).display()))
        .unwrap_or_else(|_| base.display().to_string());
    sanitize_display(&raw)
}

fn render_title(f: &mut ratatui::Frame, area: Rect, app: &App, pal: &Palette) {
    let mode = if app.res_active {
        "projects"
    } else if app.scanning {
        "scanning"
    } else if app.query.is_empty() || (app.browsing && is_digit_query(&app.query)) {
        "browse"
    } else {
        "search"
    };
    // 候选被截断时显示 200/4521（deepseek P0-1 配套）
    let count = if app.total_hits > app.rows.len() {
        format!("{}/{}", app.rows.len(), app.total_hits)
    } else {
        app.rows.len().to_string()
    };
    let base_disp = base_display(&app.base);
    let left = format!(" cnav {base_disp} · {mode}");
    let right = format!("{count} items ");
    let w = area.width as usize;
    let used = display_width(&left) + display_width(&right);
    let fill_len = w.saturating_sub(used).max(2);
    let line = Line::from(vec![
        Span::styled(" cnav", pal.accent_bold()),
        Span::styled(format!(" {base_disp} · "), pal.muted()),
        Span::styled(mode, pal.muted()),
        Span::styled(" ".to_string() + &"─".repeat(fill_len - 2), pal.faint()),
        Span::styled(right, pal.muted()),
    ]);
    f.render_widget(Paragraph::new(line), area);
}

fn render_input(f: &mut ratatui::Frame, area: Rect, app: &App, pal: &Palette) {
    // 前缀：搜 / 览 —— ❯ 只留给选中行，避免输入行被误认成选中项（haiku）
    let digit_browse = app.browsing && is_digit_query(&app.query);
    let (prefix, in_browse) = if app.query.is_empty() || digit_browse {
        (" browse ", true)
    } else {
        (" search ", false)
    };
    let mut spans = vec![
        Span::styled(prefix, pal.accent_bold()),
        Span::styled(" ", Style::new()),
    ];
    if app.query.is_empty() && in_browse {
        spans.push(Span::styled(
            "type to filter · Enter opens highlighted · Esc stays here",
            pal.muted(),
        ));
    } else {
        let prefix_w = display_width(prefix);
        let max_query_w = (area.width as usize).saturating_sub(prefix_w + 2);
        spans.push(Span::raw(tail_fitting(&app.query, max_query_w)));
        spans.push(Span::styled(pal.cursor_char(), pal.cursor()));
    }
    f.render_widget(Paragraph::new(Line::from(spans)), area);
}

/// Keep the tail of a too-long input visible (and the cursor on screen).
fn tail_fitting(s: &str, max_width: usize) -> String {
    use unicode_width::UnicodeWidthChar as _;
    if display_width(s) <= max_width {
        return s.to_string();
    }
    if max_width == 0 {
        return String::new();
    }
    let mut chars: Vec<char> = Vec::new();
    let mut used = 0usize;
    for ch in s.chars().rev() {
        let w = ch.width().unwrap_or(0);
        if used + w > max_width {
            break;
        }
        used += w;
        chars.push(ch);
    }
    chars.reverse();
    chars.into_iter().collect()
}

fn render_list(f: &mut ratatui::Frame, area: Rect, app: &App, pal: &Palette) {
    // 空态持久说明画在列表区（luna/glm 评审：绝不空白屏，不靠 4s status）
    if app.rows.is_empty() {
        if let Some(note) = &app.empty_note {
            let lines = vec![
                Line::from(""),
                Line::from(Span::styled(format!(" {note}"), pal.muted())),
                Line::from(Span::styled(
                    " ⌫ narrows · Esc stays here · ^C quits",
                    pal.faint(),
                )),
            ];
            f.render_widget(Paragraph::new(lines), area);
            return;
        }
    }
    let width = area.width as usize;
    let show_nums = app.query.is_empty() || (app.browsing && is_digit_query(&app.query));
    let items: Vec<Line> = app
        .rows
        .iter()
        .enumerate()
        .map(|(i, row)| render_row(row, i + 1, i == app.sel, show_nums, width, pal))
        .collect();
    let list = List::new(items)
        .highlight_style(pal.sel_row())
        .highlight_symbol("❯ ");
    let mut state = app.state;
    *state.selected_mut() = Some(app.sel.min(app.rows.len().saturating_sub(1)));
    f.render_stateful_widget(list, area, &mut state);
}

/// 搜索模式下序号不显示（数字键此时是查询字符，显示序号会误导）；浏览模式保留。
/// 选中行整行 REVERSED：行内去掉一切彩色 fg（继承反白），命中改用 BOLD+UNDERLINED，
/// 并把行尾 pad 到全宽让反白连成一条（deepseek）。
fn render_row(
    row: &Row,
    num: usize,
    is_sel: bool,
    show_nums: bool,
    width: usize,
    pal: &Palette,
) -> Line<'static> {
    use unicode_width::UnicodeWidthChar as _;
    let num_prefix = if show_nums {
        format!("{num:>3}) ")
    } else {
        "    ".to_string()
    };
    let base_span_style = |is_sel: bool, normal: Style| {
        if is_sel { Style::new() } else { normal }
    };
    let mut used = display_width(&num_prefix);
    let mut spans: Vec<Span> = Vec::with_capacity(8);
    match row {
        Row::Dir {
            rel,
            mark,
            frec,
            drillable,
        } => {
            let rel_disp = sanitize_display(&rel.to_string_lossy());
            let bn = sanitize_display(&score::basename_str(rel));
            let bn_byte_start = rel_disp.len().saturating_sub(bn.len());
            let bn_char_start = rel_disp
                .get(..bn_byte_start)
                .map(|s| s.chars().count())
                .unwrap_or_default();
            // 目录前缀中间截断：basename 永远完整；budget 按单元格宽计
            let budget = width.saturating_sub(used + 4);
            let prefix = truncate_middle_prefix(&rel_disp, bn_char_start, budget);
            spans.push(Span::styled(
                num_prefix.clone(),
                base_span_style(is_sel, pal.muted()),
            ));
            // run：前缀整段一个 span，不逐字符分配
            spans.push(Span::styled(
                prefix.clone(),
                base_span_style(is_sel, pal.muted()),
            ));
            // basename：连续未命中字符合并成段，命中字符单独 span
            let mut plain = String::new();
            for (i, ch) in rel_disp.chars().enumerate().skip(bn_char_start) {
                if mark.contains(&(i - bn_char_start)) {
                    if !plain.is_empty() {
                        spans.push(Span::styled(std::mem::take(&mut plain), Style::new()));
                    }
                    let style = if is_sel {
                        pal.hit_char_in_sel()
                    } else {
                        pal.hit_char()
                    };
                    spans.push(Span::styled(ch.to_string(), style));
                } else {
                    plain.push(ch);
                }
            }
            if !plain.is_empty() {
                spans.push(Span::styled(plain, Style::new()));
            }
            used += display_width(&prefix) + display_width(&bn);
            if *drillable && !mark.is_empty() {
                spans.push(Span::styled(" ›", base_span_style(is_sel, pal.faint())));
                used += 2;
            }
            if *frec > 0 {
                spans.push(Span::styled(" ★", base_span_style(is_sel, pal.faint())));
                used += 2;
            }
        }
        Row::Res(p) => {
            let name = sanitize_display(&p.name);
            spans.push(Span::styled(
                num_prefix.clone(),
                base_span_style(is_sel, pal.muted()),
            ));
            spans.push(Span::styled(
                "◆ ",
                if is_sel {
                    Style::new()
                } else {
                    pal.accent_bold()
                },
            ));
            used += 2 + display_width(&name);
            spans.push(Span::styled(name, Style::new()));
            // 摘要：宽屏才显示，窄屏省列；按单元格宽截断（CJK 摘要常见）
            if width >= 50 {
                let s = sanitize_display(p.summary.trim());
                if !s.is_empty() {
                    let budget = width.saturating_sub(used + 8);
                    let mut t = String::new();
                    let mut tw = 0usize;
                    for ch in s.chars() {
                        let cw = ch.width().unwrap_or(0);
                        if budget > 0 && tw + cw > budget {
                            t.push('…');
                            tw += 1;
                            break;
                        }
                        t.push(ch);
                        tw += cw;
                    }
                    used += 2 + tw;
                    spans.push(Span::styled(
                        format!("  {t}"),
                        base_span_style(is_sel, pal.muted()),
                    ));
                }
            }
        }
    }
    if is_sel {
        let pad = width.saturating_sub(used);
        spans.push(Span::styled(" ".repeat(pad), pal.sel_row()));
    }
    Line::from(spans)
}

/// 目录前缀超宽时中间截断，保留末段（辨识度最高的部分）：a/b/c/d/e → …/c/d。
/// 省略号在头（表达「上面还有层级被省略」），末段贴近 basename；按显示宽度（CJK 全宽=2）算预算。
fn truncate_middle_prefix(rel: &str, bn_char_start: usize, budget: usize) -> String {
    let prefix: String = rel.chars().take(bn_char_start).collect();
    if display_width(&prefix) <= budget {
        return prefix;
    }
    // 尾段单独收集，最后统一加 "…/" 头，保证省略号永远在最左
    let sep = std::path::MAIN_SEPARATOR;
    let sep_s = sep.to_string();
    let segs: Vec<&str> = prefix.split(sep).collect();
    let mut tail = String::new();
    let mut used = display_width("…/");
    for seg in segs.iter().rev().skip(1) {
        let l = display_width(seg) + display_width(&sep_s);
        if used + l > budget {
            break;
        }
        tail = format!("{seg}{sep}{tail}");
        used += l;
    }
    format!("…/{tail}")
}

fn render_footer(f: &mut ratatui::Frame, area: Rect, app: &App, pal: &Palette) {
    let line = if let Some(msg) = app.status_fresh() {
        Line::from(Span::styled(format!(" ⚠ {msg}"), pal.alert()))
    } else {
        Line::from(Span::styled(
            footer_hint(app, area.width as usize),
            pal.faint(),
        ))
    };
    f.render_widget(Paragraph::new(line), area);
}

/// 底栏按宽度降级：宽屏全量、中屏只留核心、窄屏极短（haiku #4）
fn footer_hint(app: &App, width: usize) -> &'static str {
    let (full, mid, tiny) = if app.help_open {
        ("? close help · ⏎/Esc close help", "? close help", "? close")
    } else if app.res_active {
        (
            " ⏎ open project · Esc stays here · ? help · ^C quit",
            " ⏎ open project · Esc stays · ? help",
            " ⏎ open · Esc stay · ?",
        )
    } else if app.query.is_empty() || (app.browsing && is_digit_query(&app.query)) {
        (
            " ⏎ open highlighted · Esc stays · number+⏎ opens nth · type to search · ⌫/.. up · ? help · ^C quit",
            " ⏎ open highlighted · Esc stays · number+⏎ open · ⌫ up · ? help",
            " ⏎ open · Esc stay · ?",
        )
    } else {
        (
            " ⏎ open · name+/ opens · Esc stays · ⌫ delete · ? help · ^C quit",
            " ⏎ open · name+/ opens · Esc stays · ? help",
            " ⏎ open · name/ opens · ?",
        )
    };
    if width >= 64 {
        full
    } else if width >= 34 {
        mid
    } else {
        tiny
    }
}

fn render_help(f: &mut ratatui::Frame, area: Rect, pal: &Palette) {
    let text = vec![
        Line::from(Span::styled(" key help", pal.accent_bold())),
        Line::from(""),
        Line::from(vec![
            Span::styled("⏎", Style::new().bold()),
            Span::raw("        Browse: open highlighted / Search: jump to highlighted"),
        ]),
        Line::from("  number+⏎  Browse: open nth item; Search: jump by number if no exact name"),
        Line::from("  name+/    Open highlighted directory in search mode"),
        Line::from("  ⌫        Delete char; when empty = go up"),
        Line::from("  ..+⏎    Go up"),
        Line::from("  Esc      Stay in current virtual directory"),
        Line::from("  ^C       Cancel (do not change cwd)"),
        Line::from("  ↑↓/Tab   Move highlight (desktop/Termius)"),
        Line::from("  ?        Toggle this help"),
        Line::from(""),
        Line::from(Span::styled(
            " ◆ project index · ★ frequent · › has subdirectories",
            pal.muted(),
        )),
    ];
    f.render_widget(Clear, area);
    let block = ratatui::widgets::Block::bordered()
        .border_style(pal.muted())
        .title(Span::styled(" cnav help ", pal.accent_bold()));
    f.render_widget(Paragraph::new(text).block(block), area);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn digit_query_detection() {
        assert!(is_digit_query("12"));
        assert!(is_digit_query("0"));
        assert!(!is_digit_query(""));
        assert!(!is_digit_query("8086a"));
        assert!(!is_digit_query("1.5"));
    }

    #[test]
    fn basename_consistent_with_score() {
        assert_eq!(score::basename_str(Path::new("a/b/c")), "c");
        assert_eq!(score::basename_str(Path::new("c")), "c");
    }

    #[test]
    fn middle_truncation_keeps_tail() {
        // 不超预算：原样返回
        assert_eq!(truncate_middle_prefix("a/b/", 4, 10), "a/b/");
        // 超预算：省略号在头 + 保留紧邻 basename 的末段
        let out = truncate_middle_prefix("a/b/c/", 6, 5);
        assert!(out.starts_with("…/"), "省略号必须在头部: {out}");
        assert!(out == "…/c/" || out == "…/", "保留最末段: {out}");
        // 深前缀只留一段
        let out = truncate_middle_prefix("aa/bb/cc/", 9, 5);
        assert!(out.starts_with("…/"));
        assert!(out.contains("cc/") || out == "…/");
        // 极小预算：只剩省略号
        assert_eq!(truncate_middle_prefix("a/b/", 4, 2), "…/");
    }

    #[test]
    fn middle_truncation_respects_display_width_for_cjk() {
        let out = truncate_middle_prefix("中文/中文/", 6, 5);
        assert!(out.starts_with("…/"));
        assert!(
            display_width(&out) <= 5,
            "CJK 截断结果超宽: {out:?} width={}",
            display_width(&out)
        );
        let out = truncate_middle_prefix("中文/中文/", 6, 7);
        assert_eq!(out, "…/中文/");
        assert!(display_width(&out) <= 7);
    }

    #[test]
    fn sanitize_display_preserves_char_count() {
        let s = "a\x1b[31mb\nc";
        let out = sanitize_display(s);
        assert_eq!(out.chars().count(), s.chars().count());
        assert!(!out.chars().any(|c| c.is_control()));
    }

    #[test]
    fn tail_fitting_keeps_tail_and_width() {
        assert_eq!(tail_fitting("abcdef", 10), "abcdef");
        assert_eq!(tail_fitting("abcdef", 3), "def");
        assert_eq!(tail_fitting("abcdef", 0), "");
        let out = tail_fitting("中文abc", 6);
        assert!(display_width(&out) <= 6);
        assert!(out.ends_with("abc"));
    }
}
