//! 安全 HTML 子集转换（仅当 `allow_html == true` 时启用）。
//!
//! 与网页原版 `rehype-raw + rehype-sanitize` 后的白名单一致：
//! - 内联标签：`b/strong`、`i/em`、`u/ins`、`s/del/strike`、`sub`、`sup`、`kbd`、`code`、
//!   `mark`、`span`（仅 `style` 的颜色/背景/粗细/斜体/下划线/删除线）、`font`（`color`）、
//!   `abbr`、`a`（受限链接）、`br`、`img`（`src`/`alt`/`width`）。
//! - 块级标签：`details/summary`、`p`、`div`、`center`、`h1`..`h6`、`hr`、`img`。
//! - 危险标签（`script`、`iframe`、`style`、`object`、`embed`、`form`、`input`、`svg`、
//!   `video`、`audio`、`canvas` 等）整段跳过，不输出任何内容；
//!   不认识的标签只忽略标签本身，保留其中文字。

use super::block::{Block, BlockKind, Inline, InlineStyle};

/// 会被整段跳过（连内容一起丢弃）的标签名。
const DROP_TAGS: &[&str] = &[
    "script",
    "style",
    "iframe",
    "object",
    "embed",
    "applet",
    "form",
    "input",
    "textarea",
    "button",
    "select",
    "option",
    "svg",
    "math",
    "video",
    "audio",
    "canvas",
    "template",
    "noscript",
    "link",
    "meta",
    "base",
    "title",
    "head",
    "frame",
    "frameset",
    "noframes",
    "xmp",
    "plaintext",
];

/// 解析出的单个 HTML 标签。
#[derive(Debug, Clone)]
pub struct HtmlTag {
    /// 小写标签名；注释时为 `!`。
    pub name: String,
    /// 属性列表（属性名小写）。
    pub attrs: Vec<(String, String)>,
    /// 是否闭合标签（`</x>`）。
    pub closing: bool,
    /// 是否自闭合（`<br/>` 或以 void 标签出现）。
    pub self_closing: bool,
}

impl HtmlTag {
    /// 取属性值。
    pub fn attr(&self, key: &str) -> Option<&str> {
        self.attrs
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_str())
    }
}

/// 解析一个以 `<` 开头的 HTML 片段，返回标签与消耗的字节数；不是合法标签返回 None。
pub fn parse_tag(input: &str) -> Option<(HtmlTag, usize)> {
    let bytes = input.as_bytes();
    if bytes.first() != Some(&b'<') {
        return None;
    }
    // 注释 <!-- ... -->
    if input.starts_with("<!--") {
        let end = input.find("-->").map(|i| i + 3).unwrap_or(input.len());
        return Some((
            HtmlTag {
                name: "!".into(),
                attrs: Vec::new(),
                closing: false,
                self_closing: true,
            },
            end,
        ));
    }
    let mut i = 1;
    let closing = bytes.get(i) == Some(&b'/');
    if closing {
        i += 1;
    }
    let name_start = i;
    while i < bytes.len()
        && (bytes[i].is_ascii_alphanumeric()
            || bytes[i] == b'-'
            || bytes[i] == b':'
            || bytes[i] == b'_')
    {
        i += 1;
    }
    if i == name_start {
        return None;
    }
    let name = input[name_start..i].to_ascii_lowercase();
    let mut attrs: Vec<(String, String)> = Vec::new();
    let mut self_closing = false;
    loop {
        while i < bytes.len() && (bytes[i] as char).is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() {
            // 未闭合的标签：按到末尾处理
            break;
        }
        if bytes[i] == b'>' {
            i += 1;
            break;
        }
        if bytes[i] == b'/' {
            self_closing = true;
            i += 1;
            continue;
        }
        // 属性名
        let key_start = i;
        while i < bytes.len()
            && !(bytes[i] as char).is_ascii_whitespace()
            && bytes[i] != b'='
            && bytes[i] != b'>'
            && bytes[i] != b'/'
        {
            i += 1;
        }
        let key = input[key_start..i].to_ascii_lowercase();
        if key.is_empty() {
            i += 1;
            continue;
        }
        while i < bytes.len() && (bytes[i] as char).is_ascii_whitespace() {
            i += 1;
        }
        let mut value = String::new();
        if i < bytes.len() && bytes[i] == b'=' {
            i += 1;
            while i < bytes.len() && (bytes[i] as char).is_ascii_whitespace() {
                i += 1;
            }
            if i < bytes.len() && (bytes[i] == b'"' || bytes[i] == b'\'') {
                let quote = bytes[i];
                i += 1;
                let v_start = i;
                while i < bytes.len() && bytes[i] != quote {
                    i += 1;
                }
                value = decode_entities(&input[v_start..i]);
                if i < bytes.len() {
                    i += 1;
                }
            } else {
                let v_start = i;
                while i < bytes.len()
                    && !(bytes[i] as char).is_ascii_whitespace()
                    && bytes[i] != b'>'
                {
                    i += 1;
                }
                value = decode_entities(&input[v_start..i]);
            }
        }
        attrs.push((key, value));
    }
    Some((
        HtmlTag {
            name,
            attrs,
            closing,
            self_closing,
        },
        i,
    ))
}

/// 解析常见 HTML 实体（&amp; &lt; &gt; &quot; &#39; &nbsp; 及数字实体）。
pub fn decode_entities(text: &str) -> String {
    if !text.contains('&') {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(pos) = rest.find('&') {
        out.push_str(&rest[..pos]);
        let after = &rest[pos..];
        if let Some(semi) = after.find(';').filter(|&e| e <= 12) {
            let ent = &after[1..semi];
            let decoded = match ent {
                "amp" => Some('&'),
                "lt" => Some('<'),
                "gt" => Some('>'),
                "quot" => Some('"'),
                "apos" | "#39" => Some('\''),
                "nbsp" => Some('\u{00A0}'),
                _ if ent.starts_with("#x") || ent.starts_with("#X") => {
                    u32::from_str_radix(&ent[2..], 16)
                        .ok()
                        .and_then(char::from_u32)
                }
                _ if ent.starts_with('#') => ent[1..].parse::<u32>().ok().and_then(char::from_u32),
                _ => None,
            };
            if let Some(ch) = decoded {
                out.push(ch);
                rest = &after[semi + 1..];
                continue;
            }
        }
        out.push('&');
        rest = &after[1..];
    }
    out.push_str(rest);
    out
}

/// 解析 CSS 颜色值（`#rgb`、`#rrggbb`、`rgb(...)` 与常见颜色名），返回 `0xRRGGBB`。
pub fn parse_css_color(value: &str) -> Option<u32> {
    let v = value.trim().to_ascii_lowercase();
    if let Some(hex) = v.strip_prefix('#') {
        return parse_hex_color(hex);
    }
    if let Some(inner) = v.strip_prefix("rgb(").and_then(|s| s.strip_suffix(')')) {
        let parts: Vec<&str> = inner.split(',').map(|s| s.trim()).collect();
        if parts.len() == 3 {
            let r = parts[0].parse::<u8>().ok()? as u32;
            let g = parts[1].parse::<u8>().ok()? as u32;
            let b = parts[2].parse::<u8>().ok()? as u32;
            return Some((r << 16) | (g << 8) | b);
        }
    }
    named_color(&v)
}

/// 解析 3/6 位十六进制颜色。
pub fn parse_hex_color(hex: &str) -> Option<u32> {
    let hex = hex.trim().trim_start_matches('#');
    match hex.len() {
        3 => {
            let r = u8::from_str_radix(&hex[0..1], 16).ok()?;
            let g = u8::from_str_radix(&hex[1..2], 16).ok()?;
            let b = u8::from_str_radix(&hex[2..3], 16).ok()?;
            Some(((r as u32 * 17) << 16) | ((g as u32 * 17) << 8) | (b as u32 * 17))
        }
        6 => u32::from_str_radix(hex, 16).ok(),
        _ => None,
    }
}

/// 常见 CSS 颜色名。
fn named_color(name: &str) -> Option<u32> {
    Some(match name {
        "black" => 0x000000,
        "white" => 0xffffff,
        "red" => 0xff0000,
        "green" => 0x008000,
        "blue" => 0x0000ff,
        "yellow" => 0xffff00,
        "orange" => 0xffa500,
        "purple" => 0x800080,
        "gray" | "grey" => 0x808080,
        "silver" => 0xc0c0c0,
        "maroon" => 0x800000,
        "olive" => 0x808000,
        "lime" => 0x00ff00,
        "aqua" | "cyan" => 0x00ffff,
        "teal" => 0x008080,
        "navy" => 0x000080,
        "fuchsia" | "magenta" => 0xff00ff,
        "pink" => 0xffc0cb,
        "brown" => 0xa52a2a,
        "gold" => 0xffd700,
        "indigo" => 0x4b0082,
        "violet" => 0xee82ee,
        "coral" => 0xff7f50,
        "crimson" => 0xdc143c,
        "darkred" => 0x8b0000,
        "darkblue" => 0x00008b,
        "darkgreen" => 0x006400,
        "darkgray" | "darkgrey" => 0xa9a9a9,
        "lightgray" | "lightgrey" => 0xd3d3d3,
        "skyblue" => 0x87ceeb,
        "steelblue" => 0x4682b4,
        "tomato" => 0xff6347,
        "seagreen" => 0x2e8b57,
        "sienna" => 0xa0522d,
        "salmon" => 0xfa8072,
        "chocolate" => 0xd2691e,
        "darkorange" => 0xff8c00,
        _ => return None,
    })
}

/// 解析内联 `style` 属性，把支持的颜色/字重/字形/装饰应用到样式上。
pub fn apply_style_attr(style: &mut InlineStyle, css: &str) {
    for decl in css.split(';') {
        let Some((prop, value)) = decl.split_once(':') else {
            continue;
        };
        let prop = prop.trim().to_ascii_lowercase();
        let value = value.trim();
        match prop.as_str() {
            "color" => {
                if let Some(c) = parse_css_color(value) {
                    style.color = Some(c);
                }
            }
            "background" | "background-color" => {
                // 只接受纯色：带 gradient/url 的值忽略
                if !value.contains("gradient") && !value.contains("url(") {
                    if let Some(color) = parse_css_color(value) {
                        style.background = Some(color);
                    }
                }
            }
            "font-weight" => {
                let v = value.to_ascii_lowercase();
                if v == "bold"
                    || v == "bolder"
                    || v.parse::<u32>().map(|n| n >= 600).unwrap_or(false)
                {
                    style.bold = true;
                }
            }
            "font-style" => {
                if value.to_ascii_lowercase().contains("italic") {
                    style.italic = true;
                }
            }
            "text-decoration" | "text-decoration-line" => {
                let v = value.to_ascii_lowercase();
                if v.contains("underline") {
                    style.underline = true;
                }
                if v.contains("line-through") {
                    style.strike = true;
                }
            }
            _ => {}
        }
    }
}

/// 处理一个内联 HTML 标签事件，更新样式栈与跳过状态，或直接产出图片/换行节点。
///
/// 参数语义：
/// - `base`：当前行内上下文的外层样式（强调、链接等已叠加）；
/// - `html_stack`：打开中的内联 HTML 标签栈（标签名, 打开前的样式）；
/// - `skip`：正在跳过的危险标签及其嵌套深度；
/// - `out`：行内节点输出。
pub fn apply_inline_tag(
    raw: &str,
    base: &InlineStyle,
    html_stack: &mut Vec<(String, InlineStyle)>,
    skip: &mut Option<(String, usize)>,
    out: &mut Vec<Inline>,
) {
    let mut rest = raw.trim();
    // 一个事件中可能拼了多个标签（少见），逐个处理
    while let Some(lt) = rest.find('<') {
        let chunk = &rest[lt..];
        let Some((tag, consumed)) = parse_tag(chunk) else {
            rest = &chunk[1..];
            continue;
        };
        rest = &chunk[consumed..];

        // 处理跳过状态
        if let Some((name, depth)) = skip.clone() {
            if tag.name == name {
                if tag.closing {
                    if depth <= 1 {
                        *skip = None;
                    } else {
                        *skip = Some((name, depth - 1));
                    }
                } else if !tag.self_closing {
                    *skip = Some((name, depth + 1));
                }
            }
            continue;
        }
        if tag.name == "!" {
            // 注释：忽略
            continue;
        }
        if DROP_TAGS.contains(&tag.name.as_str()) {
            if !tag.closing && !tag.self_closing {
                *skip = Some((tag.name.clone(), 1));
            }
            continue;
        }
        if tag.closing {
            // 弹出到最近一个同名标签（容错不匹配的闭合）
            if let Some(pos) = html_stack.iter().rposition(|(n, _)| *n == tag.name) {
                html_stack.truncate(pos);
            }
            continue;
        }
        // 自闭合/空元素
        match tag.name.as_str() {
            "br" => {
                out.push(Inline::HardBreak);
                continue;
            }
            "img" => {
                let src = tag.attr("src").unwrap_or("").to_string();
                let alt = tag.attr("alt").unwrap_or("").to_string();
                let width = tag.attr("width").and_then(|w| w.trim().parse::<u32>().ok());
                if !src.is_empty() {
                    let link = html_stack.last().map_or(base, |(_, s)| s).link_url.clone();
                    out.push(Inline::Image { src, alt, width, link });
                }
                continue;
            }
            "wbr" => continue,
            _ => {}
        }
        // 打开一个样式标签：计算新样式并压栈
        let current = html_stack
            .last()
            .map(|(_, s)| s.clone())
            .unwrap_or_else(|| base.clone());
        let mut next = current;
        match tag.name.as_str() {
            "b" | "strong" => next.bold = true,
            "i" | "em" | "cite" | "var" => next.italic = true,
            "u" | "ins" => next.underline = true,
            "s" | "del" | "strike" => next.strike = true,
            "sub" => next.sub = true,
            "sup" => next.sup = true,
            "kbd" | "samp" | "tt" => {
                next.mono = true;
                next.code = true;
            }
            "code" => {
                next.mono = true;
                next.code = true;
            }
            "mark" => next.mark = true,
            "a" => {
                next.link_url = tag.attr("href").map(str::to_owned);
                next.link = next.link_url.is_some();
            }
            "span" | "font" | "abbr" | "small" | "big" | "center" | "p" | "div" | "summary" => {
                if tag.name == "font" {
                    if let Some(c) = tag.attr("color").and_then(parse_css_color) {
                        next.color = Some(c);
                    }
                }
                if tag.name == "summary" {
                    next.bold = true;
                }
                if let Some(css) = tag.attr("style") {
                    apply_style_attr(&mut next, css);
                }
            }
            _ => {
                // 未知标签：忽略标签，不改变样式
            }
        }
        if tag.name == "img" {
            continue;
        }
        if tag.self_closing {
            continue;
        }
        html_stack.push((tag.name.clone(), next));
    }
}

/// 把一段 HTML 块转换为块列表。
///
/// 处理 `<details>/<summary>`（summary 显示为带展开图标的粗体行）、`<p>`、`<div>`、
/// `<center>`、`<h1>`..`<h6>`、`<hr>`、`<img>` 与行内标签的组合。
/// 没有任何可见内容的块（例如单独的 `</details>`）返回空列表。
pub fn convert_html_block(raw: &str, _start: usize, _end: usize) -> Vec<Block> {
    let mut blocks: Vec<Block> = Vec::new();
    let mut inlines: Vec<Inline> = Vec::new();
    let mut style_stack: Vec<(String, InlineStyle)> = Vec::new();
    let mut skip: Option<(String, usize)> = None;
    // 当前行内片段对应的块类型：None=普通段落，Some(level)=标题
    let mut heading: Option<u8> = None;
    let mut has_summary_marker = false;

    let flush = |blocks: &mut Vec<Block>, inlines: &mut Vec<Inline>, heading: &mut Option<u8>| {
        if inlines.is_empty() {
            return;
        }
        let items = std::mem::take(inlines);
        let kind = match heading.take() {
            Some(level) => BlockKind::Heading {
                level,
                id: None,
                inlines: items,
            },
            None => BlockKind::Para(items),
        };
        blocks.push(Block {
            start: 0,
            end: 0,
            kind,
        });
    };

    let mut rest = raw;
    while !rest.is_empty() {
        let Some(lt) = rest.find('<') else {
            let text = decode_entities(rest);
            if skip.is_none() && !text.trim().is_empty() {
                emit_html_text(&mut inlines, &style_stack, &text);
            }
            break;
        };
        if lt > 0 {
            let text = decode_entities(&rest[..lt]);
            if skip.is_none() && !text.trim().is_empty() {
                emit_html_text(&mut inlines, &style_stack, &text);
            }
            rest = &rest[lt..];
            continue;
        }
        let Some((tag, consumed)) = parse_tag(rest) else {
            // 不是合法标签：当作文本
            if skip.is_none() {
                emit_html_text(&mut inlines, &style_stack, "<");
            }
            rest = &rest[1..];
            continue;
        };
        rest = &rest[consumed..];

        // 跳过危险标签
        if let Some((name, depth)) = skip.clone() {
            if tag.name == name {
                if tag.closing {
                    skip = if depth <= 1 {
                        None
                    } else {
                        Some((name, depth - 1))
                    };
                } else if !tag.self_closing {
                    skip = Some((name, depth + 1));
                }
            }
            continue;
        }
        if tag.name == "!" {
            continue;
        }
        if DROP_TAGS.contains(&tag.name.as_str()) {
            if !tag.closing && !tag.self_closing {
                skip = Some((tag.name.clone(), 1));
            }
            continue;
        }
        match tag.name.as_str() {
            "details" => {
                // 折叠面板：原生不折叠，直接展开显示内容；忽略开合标签
            }
            "summary" => {
                if !tag.closing {
                    flush(&mut blocks, &mut inlines, &mut heading);
                    has_summary_marker = true;
                    let mut s = InlineStyle::default();
                    s.bold = true;
                    inlines.push(Inline::SummaryMarker);
                    // 把后续到 </summary> 的文本按粗体输出
                    style_stack.clear();
                    style_stack.push(("summary".to_string(), s));
                } else {
                    if has_summary_marker {
                        flush(&mut blocks, &mut inlines, &mut heading);
                        has_summary_marker = false;
                    }
                    style_stack.clear();
                }
            }
            "p" | "div" | "center" | "section" | "article" | "blockquote" => {
                if tag.closing {
                    flush(&mut blocks, &mut inlines, &mut heading);
                } else {
                    flush(&mut blocks, &mut inlines, &mut heading);
                    if tag.name == "blockquote" {
                        style_stack.push(("blockquote".to_string(), InlineStyle::default()));
                    }
                }
            }
            "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => {
                if tag.closing {
                    flush(&mut blocks, &mut inlines, &mut heading);
                    heading = None;
                } else {
                    flush(&mut blocks, &mut inlines, &mut heading);
                    heading = Some(tag.name[1..].parse::<u8>().unwrap_or(1));
                }
            }
            "hr" => {
                flush(&mut blocks, &mut inlines, &mut heading);
                blocks.push(Block {
                    start: 0,
                    end: 0,
                    kind: BlockKind::Rule,
                });
            }
            "br" => {
                if skip.is_none() && !inlines.is_empty() {
                    inlines.push(Inline::HardBreak);
                }
            }
            "img" => {
                let src = tag.attr("src").unwrap_or("").to_string();
                let alt = tag.attr("alt").unwrap_or("").to_string();
                let width = tag.attr("width").and_then(|w| w.trim().parse::<u32>().ok());
                if !src.is_empty() {
                    let link = style_stack.last().and_then(|(_, s)| s.link_url.clone());
                    inlines.push(Inline::Image { src, alt, width, link });
                }
            }
            _ => {
                // 其余标签按内联样式处理：维护样式栈的压栈/弹栈
                let base = InlineStyle::default();
                if tag.closing {
                    if let Some(pos) = style_stack.iter().rposition(|(n, _)| *n == tag.name) {
                        style_stack.truncate(pos);
                    }
                } else if !tag.self_closing {
                    let current = style_stack
                        .last()
                        .map(|(_, s)| s.clone())
                        .unwrap_or_else(|| base.clone());
                    let mut next = current;
                    match tag.name.as_str() {
                        "b" | "strong" => next.bold = true,
                        "i" | "em" | "cite" | "var" => next.italic = true,
                        "u" | "ins" => next.underline = true,
                        "s" | "del" | "strike" => next.strike = true,
                        "sub" => next.sub = true,
                        "sup" => next.sup = true,
                        "kbd" | "samp" | "tt" | "code" => {
                            next.mono = true;
                            next.code = true;
                        }
                        "mark" => next.mark = true,
                        "a" => {
                            next.link_url = tag.attr("href").map(str::to_owned);
                            next.link = next.link_url.is_some();
                        }
                        "font" => {
                            if let Some(c) = tag.attr("color").and_then(parse_css_color) {
                                next.color = Some(c);
                            }
                        }
                        "span" => {
                            if let Some(css) = tag.attr("style") {
                                apply_style_attr(&mut next, css);
                            }
                        }
                        _ => {}
                    }
                    style_stack.push((tag.name.clone(), next));
                }
            }
        }
    }
    flush(&mut blocks, &mut inlines, &mut heading);
    // 上面用 0..0 占位，调用方会补上原始 HTML 块的起止范围
    blocks
}

/// 按当前样式栈把一段纯文本写入行内输出。
fn emit_html_text(out: &mut Vec<Inline>, style_stack: &[(String, InlineStyle)], text: &str) {
    if text.trim().is_empty() {
        // 纯空白：HTML 块中的换行/缩进不产生可见内容
        return;
    }
    let style = style_stack
        .last()
        .map(|(_, s)| s.clone())
        .unwrap_or_default();
    // 折叠跨行空白（HTML 默认行为），但保留行内普通空格
    for (idx, line) in text.split('\n').enumerate() {
        if idx > 0 {
            out.push(Inline::SoftBreak);
        }
        let line = line.trim_matches(|c: char| c == '\r' || c == '\t');
        if !line.is_empty() {
            out.push(Inline::Text {
                text: line.to_string(),
                style: style.clone(),
            });
        }
    }
}
