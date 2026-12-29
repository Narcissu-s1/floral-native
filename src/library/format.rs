//! Markdown 格式工具：对应原版 `applyFormat` 的十种格式化动作。
//!
//! 输入为当前正文、选区（UTF-8 字节）与动作，输出新正文、新选区与新光标行偏移；
//! 纯函数，不触碰窗口，便于在正文 RichEdit 上设置新文本后再恢复选区。

use super::model::FormatAction;

/// 格式化结果。
#[derive(Debug, Clone)]
pub struct FormatResult {
    pub text: String,
    /// 新选区起止（UTF-8 字节，按 选区起始→结束 方向规范化）
    pub sel_start: usize,
    pub sel_end: usize,
}

/// 把 UTF-8 字节位置夹到合法字符边界。
fn clamp_boundary(text: &str, mut byte: usize) -> usize {
    byte = byte.min(text.len());
    while byte > 0 && !text.is_char_boundary(byte) {
        byte -= 1;
    }
    byte
}

/// 对文本执行一次格式化动作。
pub fn apply_format(text: &str, sel_start: usize, sel_end: usize, action: FormatAction) -> FormatResult {
    let start = clamp_boundary(text, sel_start.min(sel_end));
    let end = clamp_boundary(text, sel_start.max(sel_end));
    let selected = &text[start..end];
    let before = &text[..start];
    let after = &text[end..];
    let line_start = before.rfind('\n').map(|i| i + 1).unwrap_or(0);
    let current_line = &text[line_start..start];

    // 按原版逻辑计算结果与新选区
    let (result, cursor_start, cursor_end) = match action {
        FormatAction::Bold => {
            let inner = if selected.is_empty() { "粗体文本" } else { selected };
            let wrapped = format!("**{inner}**");
            let cs = before.len() + 2;
            (format!("{before}{wrapped}{after}"), cs, cs + inner.len())
        }
        FormatAction::Italic => {
            let inner = if selected.is_empty() { "斜体文本" } else { selected };
            let wrapped = format!("*{inner}*");
            let cs = before.len() + 1;
            (format!("{before}{wrapped}{after}"), cs, cs + inner.len())
        }
        FormatAction::Heading => {
            // 当前行已有 1~5 级标题则升级，5 级循环回 1 级
            let hashes = current_line.chars().take_while(|c| *c == '#').count();
            let has_heading = (1..=5).contains(&hashes) && current_line[hashes..].starts_with(' ');
            if has_heading {
                let new_level = if hashes < 5 {
                    "#".repeat(hashes + 1)
                } else {
                    "#".to_string()
                };
                let prefix_len = hashes + 1; // 含空格
                let prefix = format!("{new_level} ");
                let body_after_prefix = &text[line_start + prefix_len..];
                let rebuilt = format!("{}{}{}", &text[..line_start], prefix, body_after_prefix);
                let offset = prefix.len() as isize - prefix_len as isize;
                let cs = (before.len() as isize + offset).max(0) as usize;
                let ce = (end as isize + offset).max(0) as usize;
                (rebuilt, cs, ce)
            } else if !current_line.is_empty() && start == end {
                (format!("{}## {}", &text[..line_start], &text[line_start..]), before.len() + 3, before.len() + 3)
            } else if !selected.is_empty() {
                (format!("{before}## {selected}{after}"), before.len() + 3, before.len() + 3 + selected.len())
            } else {
                (format!("{before}## 标题{after}"), before.len() + 3, before.len() + 3 + 2)
            }
        }
        FormatAction::Hr => {
            let newline_before = if before.ends_with('\n') || before.is_empty() { "" } else { "\n" };
            let newline_after = if after.starts_with('\n') || after.is_empty() { "" } else { "\n" };
            let insert = format!("{newline_before}---{newline_after}");
            let cs = before.len() + newline_before.len() + 3;
            (format!("{before}{insert}{after}"), cs, cs)
        }
        FormatAction::Ul => {
            if selected.contains('\n') {
                let lines: Vec<String> = selected.split('\n').map(|l| format!("- {l}")).collect();
                let joined = lines.join("\n");
                (format!("{before}{joined}{after}"), before.len(), before.len() + joined.len())
            } else {
                let inner = if selected.is_empty() { "列表项" } else { selected };
                let item = format!("- {inner}");
                let cs = before.len() + 2;
                (format!("{before}{item}{after}"), cs, cs + inner.len())
            }
        }
        FormatAction::Ol => {
            if selected.contains('\n') {
                let lines: Vec<String> = selected
                    .split('\n')
                    .enumerate()
                    .map(|(i, l)| format!("{}. {l}", i + 1))
                    .collect();
                let joined = lines.join("\n");
                (format!("{before}{joined}{after}"), before.len(), before.len() + joined.len())
            } else {
                let inner = if selected.is_empty() { "列表项" } else { selected };
                let item = format!("1. {inner}");
                let cs = before.len() + 3;
                (format!("{before}{item}{after}"), cs, cs + inner.len())
            }
        }
        FormatAction::Code => {
            if selected.contains('\n') {
                let wrapped = format!("```\n{selected}\n```");
                let cs = before.len() + 4;
                (format!("{before}{wrapped}{after}"), cs, cs + selected.len())
            } else {
                let inner = if selected.is_empty() { "代码" } else { selected };
                let wrapped = format!("`{inner}`");
                let cs = before.len() + 1;
                (format!("{before}{wrapped}{after}"), cs, cs + inner.len())
            }
        }
        FormatAction::Quote => {
            if selected.contains('\n') {
                let lines: Vec<String> = selected.split('\n').map(|l| format!("> {l}")).collect();
                let joined = lines.join("\n");
                (format!("{before}{joined}{after}"), before.len(), before.len() + joined.len())
            } else {
                let inner = if selected.is_empty() { "引用文本" } else { selected };
                let item = format!("> {inner}");
                let cs = before.len() + 2;
                (format!("{before}{item}{after}"), cs, cs + inner.len())
            }
        }
        FormatAction::InlineMath => {
            if selected.is_empty() {
                (format!("{before}$${after}"), before.len() + 1, before.len() + 1)
            } else {
                let wrapped = format!("${selected}$");
                let cs = before.len() + 1;
                (format!("{before}{wrapped}{after}"), cs, cs + selected.len())
            }
        }
        FormatAction::BlockMath => {
            if selected.is_empty() {
                (format!("{before}$$$${after}"), before.len() + 2, before.len() + 2)
            } else {
                let newline_before = if before.ends_with('\n') || before.is_empty() { "" } else { "\n" };
                let newline_after = if after.starts_with('\n') || after.is_empty() { "" } else { "\n" };
                let wrapped = format!("{newline_before}$$\n{selected}\n$${newline_after}");
                let cs = before.len() + newline_before.len() + 3;
                (format!("{before}{wrapped}{after}"), cs, cs + selected.len())
            }
        }
    };
    // 结果文本长度可能短于游标（例如删掉多余前缀），统一夹到合法边界
    let len = result.len();
    FormatResult {
        sel_start: clamp_boundary(&result, cursor_start.min(len)),
        sel_end: clamp_boundary(&result, cursor_end.min(len)),
        text: result,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bold_wraps_selection() {
        let r = apply_format("hello", 0, 5, FormatAction::Bold);
        assert_eq!(r.text, "**hello**");
        assert_eq!((r.sel_start, r.sel_end), (2, 7));
    }

    #[test]
    fn heading_cycles() {
        // 光标位于该行末尾时识别为五级标题，循环回到一级
        let r = apply_format("##### title", 11, 11, FormatAction::Heading);
        assert_eq!(r.text, "# title");
    }

    #[test]
    fn list_prefixes_lines() {
        let r = apply_format("a\nb", 0, 3, FormatAction::Ul);
        assert_eq!(r.text, "- a\n- b");
    }
}
