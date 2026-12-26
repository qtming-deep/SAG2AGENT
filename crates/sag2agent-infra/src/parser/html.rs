//! HTML 正文提取与 Markdown 转换。

use htmd::HtmlToMarkdownBuilder;
use sag2agent_core::error::ProcessingError;
use scraper::{ElementRef, Html, Selector};

use super::markdown::collapse_whitespace;

/// 需要从 HTML 正文中移除的非正文标签（导航、页脚、脚本等）。
const SKIPPED_TAGS: [&str; 12] = [
    "head", "nav", "footer", "aside", "script", "style", "noscript", "svg", "iframe", "form",
    "button", "header",
];

/// rustdoc 生成的非正文辅助元素。
///
/// 注意不能整块移除 `<details class="toggle ...">`：rustdoc 的顶层文档正文就位于
/// `<details class="toggle top-doc"><div class="docblock">…</div></details>` 中，
/// 只应移除其 `<summary class="hideme">` 展开标签；同理 `section-header` 是章节标题的类名，
/// 必须保留，否则会丢失 “Implementations / Required Methods” 等标题与正文。
///
/// `a.anchor` 是 rustdoc 标题旁的 `§` 锚点，`#rustdoc-toc` 是页内目录，二者都不属于正文，
/// 保留会把 `§` 带进章节路径并产生重复的目录文本。
const SKIPPED_SELECTORS: [&str; 6] = [
    "[class~=\"hideme\"]",
    "[class~=\"out-of-band\"]",
    "[class~=\"sidebar-elems\"]",
    "a.doc-anchor",
    "a.anchor",
    "#rustdoc-toc",
];

/// 正文容器选择器，按优先级从高到低排列。
const CONTENT_SELECTORS: [&str; 3] = ["main", "[role=\"main\"]", "article"];

/// 允许的 HTML 元素最大嵌套深度。
///
/// `htmd` 的 DOM 遍历器按元素深度递归；外部输入若包含上千层嵌套标签会耗尽调用栈导致进程崩溃。
/// 因此在交给转换器之前用非递归方式校验嵌套深度，超限时报业务可识别的解析错误。
const MAX_HTML_DEPTH: usize = 200;

/// 将 HTML 转换为 Markdown，并返回 `<title>` 文本（若存在）。
pub(crate) fn html_to_markdown(content: &str) -> Result<(String, Option<String>), ProcessingError> {
    let mut document = Html::parse_document(content);
    ensure_max_depth(&document, MAX_HTML_DEPTH)?;
    // 先移除辅助元素，再选择正文容器，避免导航/锚点/折叠模板污染章节路径。
    for selector_source in SKIPPED_SELECTORS {
        let Ok(selector) = Selector::parse(selector_source) else {
            continue;
        };
        let targets: Vec<_> = document
            .select(&selector)
            .map(|element| element.id())
            .collect();
        for node_id in targets {
            if let Some(mut node) = document.tree.get_mut(node_id) {
                node.detach();
            }
        }
    }
    let fragment = content_fragments(&document).unwrap_or_else(|| {
        let body_selector = Selector::parse("body").ok();
        body_selector
            .as_ref()
            .and_then(|selector| document.select(selector).next())
            .map_or_else(|| document.root_element().html(), |element| element.html())
    });
    let converter = HtmlToMarkdownBuilder::new()
        .skip_tags(SKIPPED_TAGS.to_vec())
        .build();
    let mut markdown = converter.convert(fragment.as_str()).map_err(|error| {
        ProcessingError::InvalidContent(format!("HTML conversion failed: {error}"))
    })?;
    // YAML frontmatter 只应在文档最开头出现；正文中真实的 `---` 分隔线或集合项不受影响。
    if markdown.starts_with("---")
        && let Some(end) = markdown
            .split_once('\n')
            .and_then(|(_, rest)| rest.find("\n---"))
    {
        let cut = markdown.find('\n').unwrap_or(0) + 1 + end + 4;
        let remainder = markdown[cut..].trim_start_matches(['\r', '\n']);
        markdown = remainder.to_string();
    }
    let html_title = Selector::parse("title").ok().and_then(|selector| {
        document
            .select(&selector)
            .next()
            .map(|element| collapse_whitespace(&element.text().collect::<String>()))
            .filter(|title| !title.is_empty())
    });
    Ok((markdown, html_title))
}

/// 按优先级选择正文容器，并返回其 HTML 片段。
///
/// 只保留“顶层”匹配元素：若某个 `article` 嵌套在 `main` 或另一个 `article` 内，它是外层容器的
/// 一部分，重复输出会导致正文成倍膨胀（例如文档站页脚里的 `<article>` 卡片）。因此对每个
/// 候选选择器，先过滤掉存在同类祖先的元素，再按 `main` → `[role="main"]` → `article` 的优先级
/// 取第一组非空结果。
fn content_fragments(document: &Html) -> Option<String> {
    for source in CONTENT_SELECTORS {
        let Ok(selector) = Selector::parse(source) else {
            continue;
        };
        let fragments: Vec<_> = document
            .select(&selector)
            .filter(|element| {
                element
                    .ancestors()
                    .filter_map(ElementRef::wrap)
                    .all(|ancestor| !selector.matches(&ancestor))
            })
            .map(|element| element.html())
            .collect();
        if !fragments.is_empty() {
            return Some(fragments.join("\n"));
        }
    }
    None
}

/// 非递归地计算 DOM 树中元素节点的最大嵌套深度，超过上限时返回错误。
fn ensure_max_depth(document: &Html, max_depth: usize) -> Result<(), ProcessingError> {
    // 用显式栈记录“待访问节点及其深度”，避免依赖递归调用。
    let mut stack = Vec::new();
    for child in document.tree.root().children() {
        let depth = usize::from(child.value().is_element());
        stack.push((child.id(), depth));
    }
    while let Some((node_id, depth)) = stack.pop() {
        if depth > max_depth {
            return Err(ProcessingError::InvalidContent(format!(
                "HTML nesting depth exceeds the maximum of {max_depth} levels"
            )));
        }
        let Some(node) = document.tree.get(node_id) else {
            continue;
        };
        let child_depth = if node.value().is_element() {
            depth + 1
        } else {
            depth
        };
        for child in node.children() {
            stack.push((child.id(), child_depth));
        }
    }
    Ok(())
}
