// 候选打分与排序。分层沿用旧 c 的语义：basename 精确 > 前缀 > 其余；
// 「其余」从旧版的「包含」放宽为「子序列模糊」（包含是子序列的子集，超集只会多给候选，
// 精确/前缀仍压在前面），模糊命中带字符下标供 TUI 高亮。
// 同层内：路径浅的优先，再按 frecency 加成，最后字典序——保证结果稳定可预期。
// 路径全程用 PathBuf 保存；匹配/高亮用 lossy 显示字符串，真实跳转不丢非 UTF-8 字节。

use std::borrow::Cow;
use std::path::{Path, PathBuf};

use crate::history::History;
use crate::walk::Pool;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hit {
    /// 相对 base 的路径（原始 OsString）
    pub rel: PathBuf,
    /// 0 精确 / 1 前缀 / 2 子序列
    pub tier: u8,
    /// 路径层数（1 起）
    pub depth: usize,
    /// frecency 加成（×100 取整，越大越常用）
    pub frec: u32,
    /// basename 内命中的字符下标（按 lossy 显示字符串的 char 计），供高亮
    pub mark: Vec<usize>,
}

/// basename 的 lossy 字符串（display/匹配用）。
pub fn basename_str(rel: &Path) -> String {
    rel.file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// 相对路径的 lossy 字符串（display/匹配用）。
pub fn rel_str(rel: &Path) -> Cow<'_, str> {
    rel.to_string_lossy()
}

pub fn depth(rel: &Path) -> usize {
    rel.components().count()
}

/// 逐字符小写化（每个 char 只取小写首字符，保证与原串下标 1:1，
/// 避免 ß→ss 这类 to_lowercase 展开把高亮下标挤错位）
fn lower_chars(s: &str) -> Vec<char> {
    s.chars()
        .map(|c| c.to_lowercase().next().unwrap_or(c))
        .collect()
}

/// 小写子序列匹配，返回 needle 各字符在 hay 中按序命中的下标
fn subsequence(hay: &[char], needle: &[char]) -> Option<Vec<usize>> {
    let mut idx = Vec::with_capacity(needle.len());
    let mut hi = 0usize;
    for &nc in needle {
        let mut found = None;
        while hi < hay.len() {
            if hay[hi] == nc {
                found = Some(hi);
                break;
            }
            hi += 1;
        }
        idx.push(found?);
        hi += 1;
    }
    Some(idx)
}

fn tier_of(name_lc: &[char], query_lc: &[char]) -> Option<u8> {
    if name_lc.len() == query_lc.len() && name_lc.iter().zip(query_lc).all(|(a, b)| a == b) {
        Some(0)
    } else if name_lc.starts_with(query_lc) {
        Some(1)
    } else if subsequence(name_lc, query_lc).is_some() {
        Some(2)
    } else {
        None
    }
}

fn ascii_subsequence(hay: &[u8], needle: &[u8]) -> bool {
    let mut hi = 0usize;
    for &nc in needle {
        let ncl = nc.to_ascii_lowercase();
        let mut found = false;
        while hi < hay.len() {
            if hay[hi].to_ascii_lowercase() == ncl {
                found = true;
                hi += 1;
                break;
            }
            hi += 1;
        }
        if !found {
            return false;
        }
    }
    true
}

/// ASCII 路径走无分配快路径；非 ASCII 才落回小写 Vec<char>。
fn tier_for(name: &str, query: &str, query_lc: &[char]) -> Option<u8> {
    if name.is_ascii() && query.is_ascii() {
        let n = name.as_bytes();
        let q = query.as_bytes();
        if n.len() == q.len() && n.eq_ignore_ascii_case(q) {
            Some(0)
        } else if n.len() >= q.len() && n[..q.len()].eq_ignore_ascii_case(q) {
            Some(1)
        } else if ascii_subsequence(n, q) {
            Some(2)
        } else {
            None
        }
    } else {
        let nlc = lower_chars(name);
        tier_of(&nlc, query_lc)
    }
}

fn mark_for(name_lc: &[char], query_lc: &[char], tier: u8) -> Vec<usize> {
    match tier {
        0 => (0..name_lc.len()).collect(),
        1 => (0..query_lc.len()).collect(),
        _ => subsequence(name_lc, query_lc).unwrap_or_default(),
    }
}

fn mark_ascii(name: &[u8], query: &[u8], tier: u8) -> Vec<usize> {
    match tier {
        0 => (0..name.len()).collect(),
        1 => (0..query.len()).collect(),
        _ => {
            let mut idx = Vec::with_capacity(query.len());
            let mut hi = 0usize;
            for &nc in query {
                let ncl = nc.to_ascii_lowercase();
                while hi < name.len() {
                    if name[hi].to_ascii_lowercase() == ncl {
                        idx.push(hi);
                        hi += 1;
                        break;
                    }
                    hi += 1;
                }
            }
            idx
        }
    }
}

fn mark_for_name(name: &str, query: &str, query_lc: &[char], tier: u8) -> Vec<usize> {
    if name.is_ascii() && query.is_ascii() {
        mark_ascii(name.as_bytes(), query.as_bytes(), tier)
    } else {
        let nlc = lower_chars(name);
        mark_for(&nlc, query_lc, tier)
    }
}

/// 排序阶段只保留轻量索引，避免为每个命中 clone PathBuf + 分配 mark。
struct Ranked {
    idx: usize,
    tier: u8,
    depth: usize,
    frec: u32,
}

fn rank_cmp(a: &Ranked, b: &Ranked, dirs: &[PathBuf]) -> std::cmp::Ordering {
    let a_hist = a.frec > 0;
    let b_hist = b.frec > 0;
    b_hist
        .cmp(&a_hist)
        .then(a.tier.cmp(&b.tier))
        .then(a.depth.cmp(&b.depth))
        .then(b.frec.cmp(&a.frec))
        .then(dirs[a.idx].cmp(&dirs[b.idx]))
}

/// 对整个池子打分排序。allow_hidden=false 时含隐藏成分的条目直接不参与。
/// limit=Some(n) 时只返回前 n 个候选，但仍然返回完整命中总数。
pub fn score_all_with_total(
    pool: &Pool,
    query: &str,
    hist: &History,
    limit: Option<usize>,
) -> (Vec<Hit>, usize) {
    let query_lc: Vec<char> = lower_chars(query);
    if query_lc.is_empty() {
        return (Vec::new(), 0);
    }
    let allow_hidden = pool.include_hidden && query.starts_with('.');
    let now = crate::history::now_secs_pub();
    let has_hist = !hist.is_empty();
    let base_str = pool.base.to_string_lossy();
    let base_utf8 = pool.base.to_str().is_some();
    let sep = std::path::MAIN_SEPARATOR;
    let mut abs_buf = String::with_capacity(base_str.len() + 64);
    let mut ranked: Vec<Ranked> = Vec::new();

    for (idx, rel) in pool.dirs.iter().enumerate() {
        if !allow_hidden && Pool::has_hidden(rel) {
            continue;
        }
        let basename = rel
            .file_name()
            .map(|s| s.to_string_lossy())
            .unwrap_or_default();
        let Some(tier) = tier_for(&basename, query, &query_lc) else {
            continue;
        };
        let frec = if has_hist {
            if base_utf8 {
                if let Some(rel_str) = rel.to_str() {
                    abs_buf.clear();
                    abs_buf.push_str(&base_str);
                    if !base_str.ends_with(sep) {
                        abs_buf.push(sep);
                    }
                    abs_buf.push_str(rel_str);
                    hist.frec_key_at(&abs_buf, now)
                } else {
                    hist.frec_key_path_at(&pool.base.join(rel), now)
                }
            } else {
                hist.frec_key_path_at(&pool.base.join(rel), now)
            }
        } else {
            0
        };
        ranked.push(Ranked {
            idx,
            tier,
            depth: depth(rel),
            frec,
        });
    }

    let total = ranked.len();
    if let Some(limit) = limit {
        if limit == 0 {
            ranked.clear();
        } else if ranked.len() > limit {
            ranked.select_nth_unstable_by(limit, |a, b| rank_cmp(a, b, &pool.dirs));
            ranked.truncate(limit);
        }
    }
    ranked.sort_by(|a, b| rank_cmp(a, b, &pool.dirs));

    let mut hits = Vec::with_capacity(ranked.len());
    for r in ranked {
        let rel = &pool.dirs[r.idx];
        let basename = rel
            .file_name()
            .map(|s| s.to_string_lossy())
            .unwrap_or_default();
        hits.push(Hit {
            rel: rel.clone(),
            tier: r.tier,
            depth: r.depth,
            frec: r.frec,
            mark: mark_for_name(&basename, query, &query_lc, r.tier),
        });
    }
    (hits, total)
}

#[allow(dead_code)] // 保留无 limit 的便捷接口，供测试和外部复用
pub fn score_all(pool: &Pool, query: &str, hist: &History) -> Vec<Hit> {
    score_all_with_total(pool, query, hist, None).0
}

/// 精确匹配（basename == query，不分大小写）里取最浅的一层；
/// 这一层唯一时旧版会直接跳过去，多层时只把这一层列出来。
pub fn shallowest_exact<'a>(pool: &'a Pool, query: &str) -> Vec<&'a Path> {
    let exacts: Vec<&Path> = pool
        .dirs
        .iter()
        .map(|p| p.as_path())
        .filter(|rel| {
            rel.file_name()
                .map(|n| n.to_string_lossy().eq_ignore_ascii_case(query))
                .unwrap_or(false)
        })
        .collect();
    if exacts.is_empty() {
        return exacts;
    }
    let min = exacts.iter().map(|rel| depth(rel)).min().unwrap();
    exacts.into_iter().filter(|rel| depth(rel) == min).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pool_with(dirs: &[&str]) -> Pool {
        Pool {
            base: PathBuf::from("/tmp/fake"),
            include_hidden: false,
            dirs: dirs.iter().map(PathBuf::from).collect(),
        }
    }

    fn rels(hits: &[Hit]) -> Vec<String> {
        hits.iter()
            .map(|h| h.rel.to_string_lossy().into_owned())
            .collect()
    }

    #[test]
    fn tier_ordering() {
        let p = pool_with(&["apps/watch", "vendor/watch", "watch", "deep/nest/watcher"]);
        let hist = History::default();
        let hits = score_all(&p, "watch", &hist);
        // tier 0 精确（浅优先：watch → apps/watch → vendor/watch）→ tier 1 前缀
        assert_eq!(
            rels(&hits),
            ["watch", "apps/watch", "vendor/watch", "deep/nest/watcher"]
        );
        assert_eq!(hits[0].tier, 0);
        assert_eq!(hits[3].tier, 1);
        assert_eq!(hits.len(), 4);
    }

    #[test]
    fn exact_beats_subsequence() {
        let p = pool_with(&["swatch", "wa"]);
        let hits = score_all(&p, "wa", &History::default());
        // "swatch" 只是子序列命中，精确匹配的 "wa" 压过它
        assert_eq!(rels(&hits), ["wa", "swatch"]);
        assert_eq!(hits[0].tier, 0);
        assert_eq!(hits[1].tier, 2);
    }

    #[test]
    fn frecency_floats_within_tier_and_depth() {
        let p = pool_with(&["aa/cad", "aa/cab"]);
        let mut hist = History::default();
        hist.record("/tmp/fake/aa/cab");
        hist.record("/tmp/fake/aa/cab");
        let hits = score_all(&p, "ca", &hist);
        // 同 tier 同深度：常用的 aa/cab 排到未访问过的 aa/cad 前面
        assert_eq!(rels(&hits), ["aa/cab", "aa/cad"]);
    }

    #[test]
    fn visited_dirs_float_above_unvisited_across_tiers() {
        let p = pool_with(&["watcher", "apps/watch-scheduler"]);
        let mut hist = History::default();
        hist.record("/tmp/fake/apps/watch-scheduler"); // tier2 子序列命中 + 去过
        let hits = score_all(&p, "watch", &hist);
        // 常用直达：去过的子序列命中压过没去过的前缀命中（zoxide 心智）
        assert_eq!(rels(&hits), ["apps/watch-scheduler", "watcher"]);
    }

    #[test]
    fn subsequence_marks_indices() {
        let name_lc: Vec<char> = "watch".chars().collect();
        let q: Vec<char> = "wt".chars().collect();
        assert_eq!(tier_of(&name_lc, &q), Some(2));
        assert_eq!(mark_for(&name_lc, &q, 2), vec![0, 2]);
        // 不按序的不给过
        assert_eq!(tier_of(&name_lc, &"hc".chars().collect::<Vec<_>>()), None);
    }

    #[test]
    fn hidden_filtered_unless_dot_query() {
        let mut p = pool_with(&[".config", "foo"]);
        p.include_hidden = true;
        let hist = History::default();
        assert!(score_all(&p, "config", &hist).is_empty()); // 非 . 查询不放行
        assert_eq!(score_all(&p, ".config", &hist).len(), 1); // . 查询放行
        p.include_hidden = false;
        assert!(score_all(&p, ".config", &hist).is_empty()); // 池子里根本没有
    }

    #[test]
    fn shallowest_exact_picks_single_shallow() {
        let p = pool_with(&["a/watch", "b/c/watch", "apps/watch"]);
        let got: Vec<String> = shallowest_exact(&p, "watch")
            .into_iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect();
        assert_eq!(got, ["a/watch", "apps/watch"]);
        let single = pool_with(&["a/watch", "watcher"]);
        assert_eq!(shallowest_exact(&single, "watch").len(), 1);
    }

    #[test]
    fn depth_uses_path_components() {
        assert_eq!(depth(Path::new("watch")), 1);
        assert_eq!(depth(Path::new("a/b/c")), 3);
    }
}
