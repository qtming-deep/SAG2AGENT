//! Markdown 章节解析：保留原始块文本，按标题层级构造章节路径。

use pulldown_cmark::{Event, HeadingLevel, Options, Parser, Tag, TagEnd};
use sag2agent_core::domain::document::{ParsedDocument, ParsedSection};

/// 顶层文档块：标题或正文内容。
struct Block {
    /// 用于规范化正文的原始块文本（保留代码块、表格与行内格式）。
    text: String,
    kind: BlockKind,
}

enum BlockKind {
    Heading { level: u8, text: String },
    Content,
}

struct HeadingBuilder {
    level: u8,
    source: String,
    text: String,
}

/// 解析 Markdown 文本为带章节结构的文档。
pub(crate) fn parse_markdown(
    content: &str,
    title_hint: Option<&str>,
    fallback_title: &str,
) -> ParsedDocument {
    let blocks = collect_blocks(content);
    build_document(&blocks, title_hint, fallback_title)
}

/// 将连续空白折叠为单个空格并去除首尾空白。
pub(crate) fn collapse_whitespace(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn collect_blocks(content: &str) -> Vec<Block> {
    let mut options = Options::empty();
    options.insert(Options::ENABLE_TABLES);
    options.insert(Options::ENABLE_STRIKETHROUGH);
    options.insert(Options::ENABLE_TASKLISTS);
    options.insert(Options::ENABLE_FOOTNOTES);
    // 文档站点的 YAML frontmatter 不是标题，不能成为章节路径的一部分。
    options.insert(Options::ENABLE_YAML_STYLE_METADATA_BLOCKS);

    let mut blocks = Vec::new();
    let mut depth = 0_usize;
    let mut heading: Option<HeadingBuilder> = None;
    let mut in_metadata = false;

    for (event, range) in Parser::new_ext(content, options).into_offset_iter() {
        match event {
            Event::Start(tag) => {
                if depth == 0 {
                    if matches!(tag, Tag::MetadataBlock(_)) {
                        in_metadata = true;
                        depth += 1;
                        continue;
                    }
                    let source = content
                        .get(range.start..range.end)
                        .unwrap_or_default()
                        .trim();
                    if let Tag::Heading { level, .. } = &tag {
                        heading = Some(HeadingBuilder {
                            level: heading_level(*level),
                            source: source.to_string(),
                            text: String::new(),
                        });
                    } else if !source.is_empty() {
                        blocks.push(Block {
                            text: source.to_string(),
                            kind: BlockKind::Content,
                        });
                    }
                }
                depth += 1;
            }
            Event::End(tag) => {
                depth = depth.saturating_sub(1);
                if matches!(tag, TagEnd::MetadataBlock(_)) {
                    in_metadata = false;
                    continue;
                }
                if depth == 0
                    && matches!(tag, TagEnd::Heading(_))
                    && let Some(builder) = heading.take()
                {
                    let text = if builder.text.trim().is_empty() {
                        builder.source.clone()
                    } else {
                        collapse_whitespace(&builder.text)
                    };
                    let source = if builder.source.is_empty() {
                        format!("{} {text}", "#".repeat(builder.level as usize))
                    } else {
                        builder.source
                    };
                    blocks.push(Block {
                        text: source,
                        kind: BlockKind::Heading {
                            level: builder.level,
                            text,
                        },
                    });
                }
            }
            Event::Rule if depth == 0 => {
                if let Some(source) = content
                    .get(range.start..range.end)
                    .map(str::trim)
                    .filter(|source| !source.is_empty())
                {
                    blocks.push(Block {
                        text: source.to_string(),
                        kind: BlockKind::Content,
                    });
                }
            }
            Event::Text(value)
            | Event::Code(value)
            | Event::InlineMath(value)
            | Event::DisplayMath(value) => {
                if !in_metadata && let Some(builder) = heading.as_mut() {
                    builder.text.push_str(&value);
                }
            }
            Event::SoftBreak | Event::HardBreak => {
                if !in_metadata && let Some(builder) = heading.as_mut() {
                    builder.text.push(' ');
                }
            }
            _ => {}
        }
    }
    blocks
}

fn heading_level(level: HeadingLevel) -> u8 {
    match level {
        HeadingLevel::H1 => 1,
        HeadingLevel::H2 => 2,
        HeadingLevel::H3 => 3,
        HeadingLevel::H4 => 4,
        HeadingLevel::H5 => 5,
        HeadingLevel::H6 => 6,
    }
}

fn build_document(
    blocks: &[Block],
    title_hint: Option<&str>,
    fallback_title: &str,
) -> ParsedDocument {
    let title = resolve_title(blocks, title_hint, fallback_title);
    let mut normalized = String::new();
    let mut sections: Vec<ParsedSection> = Vec::new();
    let mut heading_stack: Vec<(u8, String)> = Vec::new();
    let mut current_path = title.clone();
    let mut current_title = title.clone();
    let mut current_body = String::new();

    for block in blocks {
        match &block.kind {
            BlockKind::Heading { level, text } => {
                flush_section(
                    &mut sections,
                    &current_path,
                    &current_title,
                    &mut current_body,
                );
                while heading_stack
                    .last()
                    .is_some_and(|(stack_level, _)| *stack_level >= *level)
                {
                    heading_stack.pop();
                }
                heading_stack.push((*level, text.clone()));
                current_path = heading_stack
                    .iter()
                    .map(|(_, heading)| heading.as_str())
                    .collect::<Vec<_>>()
                    .join(" > ");
                current_title.clone_from(text);
                append_block(&mut normalized, &block.text);
            }
            BlockKind::Content => {
                append_block(&mut current_body, &block.text);
                append_block(&mut normalized, &block.text);
            }
        }
    }
    flush_section(
        &mut sections,
        &current_path,
        &current_title,
        &mut current_body,
    );

    let normalized_content = normalized.trim().to_string();
    if sections.is_empty() && !normalized_content.is_empty() {
        sections.push(ParsedSection {
            heading_path: title.clone(),
            section_title: title.clone(),
            content: normalized_content.clone(),
        });
    }

    ParsedDocument {
        title,
        normalized_content,
        sections,
    }
}

fn resolve_title(blocks: &[Block], title_hint: Option<&str>, fallback_title: &str) -> String {
    if let Some(hint) = title_hint.map(str::trim).filter(|hint| !hint.is_empty()) {
        return hint.to_string();
    }
    if let Some(first_h1) = blocks.iter().find_map(|block| match &block.kind {
        BlockKind::Heading { level: 1, text } if !text.is_empty() => Some(text.clone()),
        _ => None,
    }) {
        return first_h1;
    }
    let fallback = fallback_title.trim();
    if fallback.is_empty() {
        "Untitled".to_string()
    } else {
        fallback.to_string()
    }
}

fn append_block(target: &mut String, text: &str) {
    if !target.is_empty() {
        target.push_str("\n\n");
    }
    target.push_str(text);
}

fn flush_section(
    sections: &mut Vec<ParsedSection>,
    heading_path: &str,
    section_title: &str,
    body: &mut String,
) {
    let content = body.trim();
    if !content.is_empty() {
        sections.push(ParsedSection {
            heading_path: heading_path.to_string(),
            section_title: section_title.to_string(),
            content: content.to_string(),
        });
    }
    body.clear();
}
