// 配色主题。四版设计（luna / haiku / glm-flash / deepseek-flash）收敛的共识：
// - 正文一律 Reset（跟随终端前景），深浅色终端都成立
// - 高亮行统一 REVERSED + BOLD：终端自己做 fg/bg 交换，反相后 8-14:1 是结构性
//   对比保证，不需要知道终端背景是什么（luna/glm/deepseek 三家共同结论）
// - 反白行内命中字符只用 BOLD(+UNDERLINED)，不设前景色——强调色压在反白底上
//   只在单一主题下成立（deepseek 的警告）
// - 避开 Yellow / Blue / Light*：单边主题不可读（deepseek 禁用清单）
// - 降级链：RGB 真彩 → ANSI16 → mono(NO_COLOR)，CNAV_THEME / CNAV_ACCENT 可强制
// - CNAV_THEME=auto|dark|light 都跟随终端前景（不预设背景）；ansi/16 强制 ANSI16；
//   mono/none 或 NO_COLOR 纯单色

use ratatui::style::{Color, Modifier, Style};

#[derive(Debug, Clone, Copy)]
pub struct Palette {
    /// 强调色：标题模式标签 / 命中字符 / ◆ / 光标
    pub accent: Color,
    /// 是否真彩：false 时命中字符叠加 UNDERLINED 补偿颜色损失
    pub rgb: bool,
}

fn parse_hex(s: &str) -> Option<Color> {
    let s = s.strip_prefix('#')?;
    // 外部输入（环境变量）：先卡 ASCII 再切片，避免非 ASCII 串 panic（glm 评审）
    if s.len() != 6 || !s.is_ascii() {
        return None;
    }
    let r = u8::from_str_radix(s.get(0..2)?, 16).ok()?;
    let g = u8::from_str_radix(s.get(2..4)?, 16).ok()?;
    let b = u8::from_str_radix(s.get(4..6)?, 16).ok()?;
    Some(Color::Rgb(r, g, b))
}

impl Palette {
    /// 主题检测：CNAV_THEME=mono|none / ansi|16 强制；auto/dark/light 跟随终端
    /// → CNAV_ACCENT 强制强调色（mono 下不生效）→ NO_COLOR → COLORTERM=truecolor → ANSI16
    pub fn detect() -> Self {
        let mut rgb = false;
        let theme = std::env::var("CNAV_THEME")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| crate::config::get("theme"))
            .unwrap_or_default()
            .to_lowercase();
        let accent_cfg = std::env::var("CNAV_ACCENT")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| crate::config::get("accent"));
        let accent = match theme.as_str() {
            "mono" | "none" => {
                return Self {
                    accent: Color::Reset,
                    rgb: false,
                };
            }
            "ansi" | "16" => Some(Color::LightBlue),
            _ => {
                let forced = std::env::var("NO_COLOR")
                    .map(|v| !v.is_empty())
                    .unwrap_or(false);
                if forced {
                    return Self {
                        accent: Color::Reset,
                        rgb: false,
                    };
                }
                rgb = std::env::var("COLORTERM")
                    .map(|v| v.contains("truecolor") || v.contains("24bit"))
                    .unwrap_or(false);
                if rgb {
                    Some(Self::default_accent())
                } else {
                    Some(Color::LightBlue)
                }
            }
        };
        let accent = accent_cfg
            .and_then(|v| parse_hex(&v))
            .or(accent)
            .unwrap_or(Color::LightBlue);
        Self { accent, rgb }
    }

    /// 默认强调色：蓝 #60A5FA（深底 ≈8.3:1，真彩档首选）
    fn default_accent() -> Color {
        Color::Rgb(96, 165, 250)
    }

    pub fn accent_bold(&self) -> Style {
        Style::new().fg(self.accent).add_modifier(Modifier::BOLD)
    }

    /// 次要文字（前缀/摘要/计数）：真彩用中灰，降级用 DIM
    pub fn muted(&self) -> Style {
        if self.rgb {
            Style::new().fg(Color::Rgb(140, 140, 152))
        } else {
            Style::new().add_modifier(Modifier::DIM)
        }
    }

    pub fn faint(&self) -> Style {
        self.muted()
    }

    pub fn alert(&self) -> Style {
        Style::new()
            .fg(Color::Red)
            .add_modifier(Modifier::BOLD | Modifier::UNDERLINED)
    }

    /// 命中字符（普通行）：accent + BOLD；非真彩加 UNDERLINED 补偿
    pub fn hit_char(&self) -> Style {
        let s = Style::new().fg(self.accent).add_modifier(Modifier::BOLD);
        if self.rgb {
            s
        } else {
            s.add_modifier(Modifier::UNDERLINED)
        }
    }

    /// 反白行内的命中字符：只加修饰、绝不设前景色（继承反白，deepseek）
    pub fn hit_char_in_sel(&self) -> Style {
        Style::new().add_modifier(Modifier::BOLD | Modifier::UNDERLINED)
    }

    /// 当前高亮行：统一 REVERSED + BOLD（结构性对比，深浅通吃）
    pub fn sel_row(&self) -> Style {
        Style::new().add_modifier(Modifier::REVERSED | Modifier::BOLD)
    }

    /// 光标块：REVERSED 空格 = 终端自身前景色的实心块
    pub fn cursor(&self) -> Style {
        Style::new().add_modifier(Modifier::REVERSED)
    }

    pub fn cursor_char(&self) -> &'static str {
        " "
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn palette_invariants() {
        // 高亮行必须是结构性 REVERSED，不依赖背景色假设
        assert!(
            Palette {
                accent: Color::Cyan,
                rgb: true
            }
            .sel_row()
            .add_modifier
            .contains(Modifier::REVERSED)
        );
        // 反白行内命中不设 fg（避免强调色压反白底）
        let s = Palette {
            accent: Color::Cyan,
            rgb: true,
        }
        .hit_char_in_sel();
        assert_eq!(s.fg, None);
        assert!(s.add_modifier.contains(Modifier::UNDERLINED));
        // 普通行的命中才有 accent
        assert_ne!(
            Palette {
                accent: Color::Cyan,
                rgb: true
            }
            .hit_char()
            .fg,
            None
        );
        // hex 解析
        assert_eq!(parse_hex("#60a5fa"), Some(Color::Rgb(96, 165, 250)));
        assert_eq!(parse_hex("#xyz"), None);
    }
}
