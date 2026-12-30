//! Markdown 文档模型与解析（块树 + 行内节点）。
//!
//! 使用 pulldown-cmark 的偏移迭代器，把源文解析成带 UTF-8 字节范围 `[start, end)`
//! 的块树。字节范围用于：
//! - 用户滚动时回报可见块起点（`WM_APP + 41`，wParam 为块起点字节）；
//! - 父窗调用 `scroll_to(offset)` 时按字节定位块；
//! - 任务复选框点击时回报 `[` 的字节位置（`WM_APP + 40`）。
//!
//! 块与行内都保留源码位置，但只在 `Task` 上精确记录 `[` 的偏移。

use pulldown_cmark::{
    Alignment, BlockQuoteKind, CodeBlockKind, Event, Options, Parser, Tag, TagEnd,
};
use std::ops::Range;

/// 表格列对齐方式。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Align {
    None,
    Left,
    Center,
    Right,
}

/// 一段文本的累积样式（由强调、链接、内联 HTML 标签叠加而成）。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct InlineStyle {
    /// 位于链接内时附带的链接地址（不在链接内为 None）。
    pub link_url: Option<String>,
    pub bold: bool,
    pub italic: bool,
    pub strike: bool,
    pub underline: bool,
    pub sup: bool,
    pub sub: bool,
    /// 等宽字体（`<kbd>`、`<code>` 等）
    pub mono: bool,
    /// `<code>` / `<kbd>` 一类的浅底色块
    pub code: bool,
    /// `<mark>` 高亮底色
    pub mark: bool,
    pub background: Option<u32>,
    /// 文字颜色（`0xRRGGBB`）；None 使用主题默认色
    pub color: Option<u32>,
    /// 链接内文字（链接色 + 下划线）
    pub link: bool,
}

impl InlineStyle {
    /// 是否与默认正文样式有区别（用于布局层快速判断）。
    pub fn is_plain(&self) -> bool {
        *self == InlineStyle::default()
    }
}

/// 行内节点。
#[derive(Clone, Debug)]
pub enum Inline {
    SummaryMarker,
    /// 普通文本（带叠加后的样式）。
    Text { text: String, style: InlineStyle },
    /// 任务标记：`offset` 为源文中 `[` 的字节位置，`checked` 为当前是否勾选。
    Task { offset: usize, checked: bool },
    /// 行内公式（LaTeX 源码，已去掉定界符）。
    Math { tex: String, display: Option<Range<usize>> },
    /// HTML 内部可折叠的空白，按空格处理。
    SoftBreak,
    /// 硬换行。
    HardBreak,
    /// 图片。
    Image {
        src: String,
        link: Option<String>,
        alt: String,
        /// HTML `<img width>` 给出的宽度（逻辑像素）。
        width: Option<u32>,
    },
    /// 脚注引用。
    FootnoteRef(String),
}

/// GFM 提醒块类型。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AlertKind {
    Note,
    Tip,
    Important,
    Warning,
    Caution,
}

impl AlertKind {
    /// 小写英文名称（与网页原版 `data-alert-type` 一致）。
    pub fn name(self) -> &'static str {
        match self {
            AlertKind::Note => "note",
            AlertKind::Tip => "tip",
            AlertKind::Important => "important",
            AlertKind::Warning => "warning",
            AlertKind::Caution => "caution",
        }
    }
}

/// 列表项。
#[derive(Clone, Debug)]
pub struct ListItem {
    /// 列表项内容起始字节。
    pub start: usize,
    /// 列表项内部块。
    pub blocks: Vec<Block>,
}

/// 块级节点。
#[derive(Clone, Debug)]
pub enum BlockKind {
    /// 段落。
    Para(Vec<Inline>),
    /// 标题（1..=6）。
    Heading { level: u8, id: Option<String>, inlines: Vec<Inline> },
    /// 围栏或缩进代码块。
    Code { lang: String, text: String, line_offsets: Vec<usize> },
    /// 引用块；`alert` 非空时为提醒块。
    Quote {
        alert: Option<AlertKind>,
        blocks: Vec<Block>,
    },
    /// 列表。
    List {
        ordered: bool,
        start: u64,
        items: Vec<ListItem>,
    },
    /// 表格：`head` 为表头单元格，`rows` 为数据行。
    Table {
        aligns: Vec<Align>,
        head: Vec<Vec<Inline>>,
        rows: Vec<Vec<Vec<Inline>>>,
        row_offsets: Vec<usize>,
    },
    /// 分隔线。
    Rule,
    /// 块级公式（LaTeX 源码，已去掉定界符）。
    Math { tex: String },
    /// 脚注定义。
    Footnote { label: String, blocks: Vec<Block> },
    /// HTML 块：未开启 HTML 清理时按原文显示，开启后由 `html` 子模块转换。
    RawHtml(String),
}

/// 带源码范围的块。
#[derive(Clone, Debug)]
pub struct Block {
    /// 源码起始字节（含）。
    pub start: usize,
    /// 源码结束字节（不含）。
    pub end: usize,
    pub kind: BlockKind,
}

/// 解析 Markdown 为块列表。
///
/// 启用与网页原版等价的一组扩展：表格、删除线、任务列表、脚注、公式、GFM 提醒块。
/// `allow_html` 为 true 时，HTML 块与内联 HTML 交给 `html` 子模块按安全白名单转换。
pub fn parse_markdown(source: &str, allow_html: bool) -> Vec<Block> {
    let opts = Options::ENABLE_TABLES
        | Options::ENABLE_STRIKETHROUGH
        | Options::ENABLE_TASKLISTS
        | Options::ENABLE_FOOTNOTES
        | Options::ENABLE_MATH
        | Options::ENABLE_GFM
        | Options::ENABLE_HEADING_ATTRIBUTES;
    let events: Vec<(Event, Range<usize>)> =
        Parser::new_ext(source, opts).into_offset_iter().collect();
    let mut parser = EventParser {
        source,
        allow_html,
        events: &events,
        pos: 0,
    };
    parser.blocks(Stop::Root)
}

fn paragraph(start: usize, end: usize, inlines: Vec<Inline>) -> Vec<Block> {
    if !inlines.iter().any(|i| matches!(i, Inline::Math { display: Some(_), .. })) {
        return vec![Block { start, end, kind: BlockKind::Para(inlines) }];
    }
    let mut blocks = Vec::new();
    let mut text = Vec::new();
    let mut cursor = start;
    for inline in inlines {
        match inline {
            Inline::Math { tex, display: Some(range) } => {
                if matches!(text.last(), Some(Inline::HardBreak)) {
                    text.pop();
                }
                if !text.is_empty() {
                    blocks.push(Block {
                        start: cursor,
                        end: range.start,
                        kind: BlockKind::Para(std::mem::take(&mut text)),
                    });
                }
                cursor = range.end;
                blocks.push(Block { start: range.start, end: cursor, kind: BlockKind::Math { tex } });
            }
            Inline::HardBreak if text.is_empty() => {}
            other => text.push(other),
        }
    }
    if !text.is_empty() {
        blocks.push(Block { start: cursor, end, kind: BlockKind::Para(text) });
    }
    blocks
}

/// 解析停止条件。
#[derive(Clone, Copy, PartialEq, Eq)]
enum Stop {
    Root,
    Item,
    Quote,
    Footnote,
    Table,
    TableHead,
    TableRow,
    Cell,
    Paragraph,
    Heading,
    Inline,
    /// 强调 `*...*` / `_..._`
    Emphasis,
    /// 加粗 `**...**` / `__...__`
    Strong,
    /// 删除线 `~~...~~`
    Strikethrough,
    /// 上标 `^...^`
    Superscript,
    /// 下标 `~...~`
    Subscript,
    Link,
    Image,
}

impl Stop {
    fn matches(self, end: &TagEnd) -> bool {
        match self {
            Stop::Item => matches!(end, TagEnd::Item),
            Stop::Quote => matches!(end, TagEnd::BlockQuote(_)),
            Stop::Footnote => matches!(end, TagEnd::FootnoteDefinition),
            Stop::Table => matches!(end, TagEnd::Table),
            Stop::TableHead => matches!(end, TagEnd::TableHead),
            Stop::TableRow => matches!(end, TagEnd::TableRow),
            Stop::Cell => matches!(end, TagEnd::TableCell),
            Stop::Paragraph => matches!(end, TagEnd::Paragraph),
            Stop::Heading => matches!(end, TagEnd::Heading(_)),
            Stop::Emphasis => matches!(end, TagEnd::Emphasis),
            Stop::Strong => matches!(end, TagEnd::Strong),
            Stop::Strikethrough => matches!(end, TagEnd::Strikethrough),
            Stop::Superscript => matches!(end, TagEnd::Superscript),
            Stop::Subscript => matches!(end, TagEnd::Subscript),
            Stop::Link => matches!(end, TagEnd::Link),
            Stop::Image => matches!(end, TagEnd::Image),
            Stop::Inline | Stop::Root => false,
        }
    }
}

/// 块级解析器。
struct EventParser<'a> {
    source: &'a str,
    allow_html: bool,
    events: &'a [(Event<'a>, Range<usize>)],
    pos: usize,
}

impl<'a> EventParser<'a> {
    fn peek(&self) -> Option<&(Event<'a>, Range<usize>)> {
        self.events.get(self.pos)
    }

    /// 解析块级内容直到匹配 `stop` 的结束事件（并消费它；Root 解析到末尾）。
    fn blocks(&mut self, stop: Stop) -> Vec<Block> {
        let mut out: Vec<Block> = Vec::new();
        while let Some((event, range)) = self.peek().cloned() {
            match event {
                Event::End(end) => {
                    if stop.matches(&end) {
                        self.pos += 1;
                        break;
                    }
                    // 外层容器的结束事件：留给调用者消费
                    break;
                }
                Event::Start(tag) => {
                    if let Some(block) = self.start_to_block(&tag, &range, stop) {
                        out.extend(block);
                    }
                }
                Event::Rule => {
                    out.push(Block {
                        start: range.start,
                        end: range.end,
                        kind: BlockKind::Rule,
                    });
                    self.pos += 1;
                }
                Event::Html(_) => {
                    // 不在 HtmlBlock 容器内的独立 Html 事件（少见）：按 HTML 块处理
                    let (raw, end) = self.collect_html_run();
                    out.extend(self.html_block(raw, range.start, end));
                }
                // tight 列表项内部的松散行内事件：包成一个隐式段落
                _ => {
                    let start = self.peek().map(|e| e.1.start).unwrap_or(0);
                    let inlines = self.inlines(Stop::Inline, InlineStyle::default());
                    if !inlines.is_empty() {
                        let end = self.prev_end();
                        out.extend(paragraph(start, end, inlines));
                    }
                    if self.pos == self.events.len() {
                        break;
                    }
                }
            }
        }
        out
    }

    /// 把一个块级 `Start` 事件展开为 0 个或多个块，并推进游标到其结束之后。
    fn start_to_block(
        &mut self,
        tag: &Tag<'a>,
        range: &Range<usize>,
        _parent: Stop,
    ) -> Option<Vec<Block>> {
        match tag {
            Tag::Paragraph => {
                let inlines = self.inlines(Stop::Paragraph, InlineStyle::default());
                let end = self.prev_end();
                Some(paragraph(range.start, end, inlines))
            }
            Tag::Heading { level, id, .. } => {
                let inlines = self.inlines(Stop::Heading, InlineStyle::default());
                let end = self.prev_end();
                Some(vec![Block {
                    start: range.start,
                    end,
                    kind: BlockKind::Heading {
                        level: *level as u8,
                        id: id.as_ref().map(|v| v.to_string()),
                        inlines,
                    },
                }])
            }
            Tag::CodeBlock(kind) => {
                let lang = match kind {
                    CodeBlockKind::Fenced(info) => {
                        info.split_whitespace().next().unwrap_or("").to_string()
                    }
                    CodeBlockKind::Indented => String::new(),
                };
                self.pos += 1;
                let mut text = String::new();
                let mut line_offsets = Vec::new();
                let mut end = range.end;
                while let Some((event, r)) = self.peek() {
                    end = r.end;
                    match event {
                        Event::Text(chunk) => {
                            let mut offset = r.start;
                            for part in chunk.split_inclusive('\n') {
                                if text.is_empty() || text.ends_with('\n') {
                                    line_offsets.push(offset);
                                }
                                text.push_str(part);
                                offset += part.len();
                            }
                        }
                        Event::End(TagEnd::CodeBlock) => {
                            self.pos += 1;
                            break;
                        }
                        _ => {}
                    }
                    self.pos += 1;
                }
                Some(vec![Block {
                    start: range.start,
                    end,
                    kind: BlockKind::Code { lang, text, line_offsets },
                }])
            }
            Tag::BlockQuote(kind) => {
                self.pos += 1;
                let inner = self.blocks(Stop::Quote);
                let end = self.prev_end();
                let alert = kind.map(|k| match k {
                    BlockQuoteKind::Note => AlertKind::Note,
                    BlockQuoteKind::Tip => AlertKind::Tip,
                    BlockQuoteKind::Important => AlertKind::Important,
                    BlockQuoteKind::Warning => AlertKind::Warning,
                    BlockQuoteKind::Caution => AlertKind::Caution,
                });
                Some(vec![Block {
                    start: range.start,
                    end,
                    kind: BlockKind::Quote {
                        alert,
                        blocks: inner,
                    },
                }])
            }
            Tag::List(start_num) => {
                let (ordered, number) = match start_num {
                    Some(n) => (true, *n),
                    None => (false, 1),
                };
                self.pos += 1;
                let mut items: Vec<ListItem> = Vec::new();
                while let Some((event, r)) = self.peek() {
                    match event {
                        Event::Start(Tag::Item) => {
                            let item_start = r.start;
                            self.pos += 1;
                            let blocks = self.blocks(Stop::Item);
                            items.push(ListItem {
                                start: item_start,
                                blocks,
                            });
                        }
                        Event::End(TagEnd::List(_)) => {
                            self.pos += 1;
                            break;
                        }
                        // 容错：列表内出现非 Item 内容时跳过
                        _ => self.pos += 1,
                    }
                }
                let end = self.prev_end();
                Some(vec![Block {
                    start: range.start,
                    end,
                    kind: BlockKind::List {
                        ordered,
                        start: number,
                        items,
                    },
                }])
            }
            Tag::Table(aligns) => {
                let aligns: Vec<Align> = aligns
                    .iter()
                    .map(|a| match a {
                        Alignment::Left => Align::Left,
                        Alignment::Center => Align::Center,
                        Alignment::Right => Align::Right,
                        Alignment::None => Align::None,
                    })
                    .collect();
                self.pos += 1;
                let mut head: Vec<Vec<Inline>> = Vec::new();
                let mut rows: Vec<Vec<Vec<Inline>>> = Vec::new();
                let mut row_offsets = Vec::new();
                while let Some((event, r)) = self.peek() {
                    match event {
                        Event::Start(Tag::TableHead) => {
                            self.pos += 1;
                            head = self.table_cells(Stop::TableHead);
                        }
                        Event::Start(Tag::TableRow) => {
                            row_offsets.push(r.start);
                            self.pos += 1;
                            let row = self.table_cells(Stop::TableRow);
                            rows.push(row);
                        }
                        Event::End(TagEnd::Table) => {
                            self.pos += 1;
                            break;
                        }
                        _ => self.pos += 1,
                    }
                }
                let end = self.prev_end();
                Some(vec![Block {
                    start: range.start,
                    end,
                    kind: BlockKind::Table { aligns, head, rows, row_offsets },
                }])
            }
            Tag::FootnoteDefinition(label) => {
                self.pos += 1;
                let inner = self.blocks(Stop::Footnote);
                let end = self.prev_end();
                Some(vec![Block {
                    start: range.start,
                    end,
                    kind: BlockKind::Footnote {
                        label: label.to_string(),
                        blocks: inner,
                    },
                }])
            }
            Tag::HtmlBlock => {
                self.pos += 1;
                let mut raw = String::new();
                let mut end = range.end;
                while let Some((event, r)) = self.peek() {
                    end = r.end;
                    match event {
                        Event::Html(chunk) => raw.push_str(chunk),
                        Event::End(TagEnd::HtmlBlock) => {
                            self.pos += 1;
                            break;
                        }
                        _ => {}
                    }
                    self.pos += 1;
                }
                Some(self.html_block(raw, range.start, end))
            }
            _ => {
                // 行内级标签出现在块级位置（异常情况）：按隐式段落处理
                let start = range.start;
                let inlines = self.inlines(Stop::Inline, InlineStyle::default());
                let end = self.prev_end();
                if inlines.is_empty() {
                    None
                } else {
                    Some(paragraph(start, end, inlines))
                }
            }
        }
    }

    /// 收集表格中一行（表头或数据行）的单元格，直到对应的结束事件。
    fn table_cells(&mut self, stop: Stop) -> Vec<Vec<Inline>> {
        let mut cells = Vec::new();
        while let Some((event, _)) = self.peek() {
            match event {
                Event::Start(Tag::TableCell) => {
                    self.pos += 1;
                    let inlines = self.inlines(Stop::Cell, InlineStyle::default());
                    cells.push(inlines);
                }
                Event::End(end) if stop.matches(end) => {
                    self.pos += 1;
                    break;
                }
                _ => self.pos += 1,
            }
        }
        cells
    }

    /// 收集连续的 `Event::Html` 事件（独立 Html 事件不在 HtmlBlock 内时）。
    fn collect_html_run(&mut self) -> (String, usize) {
        let mut raw = String::new();
        let mut end = 0usize;
        while let Some((event, r)) = self.peek() {
            match event {
                Event::Html(chunk) => {
                    raw.push_str(chunk);
                    end = r.end;
                    self.pos += 1;
                }
                _ => break,
            }
        }
        (raw, end)
    }

    /// 处理一个 HTML 块：未开启 HTML 时按原文显示；开启时交给 `html` 子模块。
    fn html_block(&self, raw: String, start: usize, end: usize) -> Vec<Block> {
        if !self.allow_html {
            return vec![Block {
                start,
                end,
                kind: BlockKind::RawHtml(raw),
            }];
        }
        let mut blocks = super::html::convert_html_block(&raw, start, end);
        // convert 返回的块带上原始范围，保证滚动/定位与源文一致
        for b in blocks.iter_mut() {
            b.start = start;
            b.end = end;
        }
        blocks
    }

    /// 解析行内内容。`style` 为外层累积样式；`stop` 指明停止条件。
    ///
    /// 递归处理强调、链接、图片与内联 HTML 标签，保证样式只作用于对应范围。
    fn inlines(&mut self, stop: Stop, style: InlineStyle) -> Vec<Inline> {
        let mut out: Vec<Inline> = Vec::new();
        // 内联 HTML 样式栈（每项记录标签名与此前的样式），用于配对闭合标签
        let mut html_stack: Vec<(String, InlineStyle)> = Vec::new();
        // 正在跳过的危险标签名与嵌套计数
        let mut skip: Option<(String, usize)> = None;

        while let Some((event, range)) = self.peek().cloned() {
            match event {
                Event::End(end) => {
                    if stop.matches(&end) {
                        self.pos += 1;
                        break;
                    }
                    // 行内标签的结束事件（由递归调用消费，正常不会走到这里）
                    if matches!(
                        end,
                        TagEnd::Emphasis
                            | TagEnd::Strong
                            | TagEnd::Strikethrough
                            | TagEnd::Superscript
                            | TagEnd::Subscript
                            | TagEnd::Link
                            | TagEnd::Image
                    ) {
                        self.pos += 1;
                        continue;
                    }
                    // 块级结束事件：留给外层块解析器
                    if stop == Stop::Inline {
                        break;
                    }
                    // 在 Paragraph/Heading/Cell 等内部不应出现其他块级结束，容错消费
                    self.pos += 1;
                }
                Event::Start(tag) => match tag {
                    Tag::Emphasis => {
                        self.pos += 1;
                        let mut s = style.clone();
                        s.italic = true;
                        // 递归到对应闭合标签为止，避免样式泄漏到后续文本
                        out.extend(self.inlines(Stop::Emphasis, s));
                    }
                    Tag::Strong => {
                        self.pos += 1;
                        let mut s = style.clone();
                        s.bold = true;
                        out.extend(self.inlines(Stop::Strong, s));
                    }
                    Tag::Strikethrough => {
                        self.pos += 1;
                        let mut s = style.clone();
                        s.strike = true;
                        out.extend(self.inlines(Stop::Strikethrough, s));
                    }
                    Tag::Superscript => {
                        self.pos += 1;
                        let mut s = style.clone();
                        s.sup = true;
                        out.extend(self.inlines(Stop::Superscript, s));
                    }
                    Tag::Subscript => {
                        self.pos += 1;
                        let mut s = style.clone();
                        s.sub = true;
                        out.extend(self.inlines(Stop::Subscript, s));
                    }
                    Tag::Link { dest_url, .. } => {
                        self.pos += 1;
                        let mut s = style.clone();
                        s.link = true;
                        s.underline = true;
                        // 地址必须跟随样式递归传入，否则磁贴只能画出下划线，点击却会变成拖动。
                        s.link_url = Some(dest_url.to_string());
                        out.extend(self.inlines(Stop::Link, s));
                    }
                    Tag::Image { dest_url, .. } => {
                        let src = dest_url.to_string();
                        self.pos += 1;
                        // 收集 alt 文本（图片内部只有文本类事件）
                        let mut alt = String::new();
                        let mut depth = 1usize;
                        while let Some((ev, _)) = self.peek() {
                            match ev {
                                Event::Start(Tag::Image { .. }) => depth += 1,
                                Event::End(TagEnd::Image) => {
                                    depth -= 1;
                                    if depth == 0 {
                                        self.pos += 1;
                                        break;
                                    }
                                }
                                Event::Text(t) | Event::Code(t) => alt.push_str(t),
                                Event::SoftBreak | Event::HardBreak => alt.push(' '),
                                _ => {}
                            }
                            self.pos += 1;
                        }
                        if skip.is_none() {
                            out.push(Inline::Image {
                                src,
                                alt,
                                width: None,
                                link: html_stack.last().map_or(&style, |(_, s)| s).link_url.clone(),
                            });
                        }
                    }
                    // 块级开始标签出现在行内位置：停止（交给外层块解析）
                    _ => {
                        if stop == Stop::Inline {
                            break;
                        }
                        self.pos += 1;
                    }
                },
                Event::Text(text) => {
                    self.pos += 1;
                    if skip.is_some() {
                        continue;
                    }
                    // 内联 HTML 可覆盖文字样式，外层 Markdown 链接的命中地址仍然保留。
                    let mut styled = html_stack
                        .last()
                        .map(|x| x.1.clone())
                        .unwrap_or_else(|| style.clone());
                    if style.link {
                        styled.link = true;
                        styled.underline = true;
                        styled.link_url = style.link_url.clone();
                    }
                    out.push(Inline::Text {
                        text: text.to_string(),
                        style: styled,
                    });
                }
                Event::Code(code) => {
                    self.pos += 1;
                    if skip.is_none() {
                        let mut code_style = html_stack.last().map_or(&style, |(_, s)| s).clone();
                        code_style.code = true;
                        out.push(Inline::Text { text: code.to_string(), style: code_style });
                    }
                }
                Event::InlineMath(ref tex) | Event::DisplayMath(ref tex) => {
                    self.pos += 1;
                    if skip.is_none() {
                        out.push(Inline::Math {
                            tex: tex.to_string(),
                            display: matches!(event, Event::DisplayMath(_)).then_some(range),
                        });
                    }
                }
                // 笔记中一次回车即可换行。保留解析器产生的源偏移，任务勾选仍写回原位置。
                Event::SoftBreak | Event::HardBreak => {
                    self.pos += 1;
                    if skip.is_none() {
                        out.push(Inline::HardBreak);
                    }
                }
                Event::TaskListMarker(checked) => {
                    self.pos += 1;
                    // 事件范围通常就是 `[x]` 三个字节；用源文片段找 `[` 保证准确
                    let slice = self.source.get(range.start..range.end).unwrap_or("");
                    let offset = range.start + slice.find('[').unwrap_or(0);
                    out.push(Inline::Task { offset, checked });
                }
                Event::FootnoteReference(label) => {
                    self.pos += 1;
                    if skip.is_none() {
                        out.push(Inline::FootnoteRef(label.to_string()));
                    }
                }
                Event::InlineHtml(html) => {
                    self.pos += 1;
                    if !self.allow_html {
                        // 未开启 HTML：原样作为文本显示
                        if skip.is_none() {
                            out.push(Inline::Text {
                                text: html.to_string(),
                                style: style.clone(),
                            });
                        }
                        continue;
                    }
                    super::html::apply_inline_tag(
                        &html,
                        &style,
                        &mut html_stack,
                        &mut skip,
                        &mut out,
                    );
                }
                Event::Html(html) => {
                    // 段落中的 Html 事件（极少见）：同 InlineHtml 处理
                    self.pos += 1;
                    if !self.allow_html {
                        if skip.is_none() {
                            out.push(Inline::Text {
                                text: html.to_string(),
                                style: style.clone(),
                            });
                        }
                        continue;
                    }
                    super::html::apply_inline_tag(
                        &html,
                        &style,
                        &mut html_stack,
                        &mut skip,
                        &mut out,
                    );
                }
                Event::Rule => {
                    if stop == Stop::Inline {
                        break;
                    }
                    self.pos += 1;
                }
            }
        }
        out
    }

    /// 已消费事件的最后一个范围终点；若尚未消费任何事件返回 0。
    fn prev_end(&self) -> usize {
        if self.pos == 0 {
            0
        } else {
            self.events[self.pos - 1].1.end
        }
    }
}
