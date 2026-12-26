//! 检索相关的文本处理工具：查询词项提取与标识符驼峰拆分。

/// 查询中保留的最大词项数。
pub const MAX_QUERY_TERMS: usize = 16;

/// 触发 CJK 双字词项兜底补充的最低技术词项数。
///
/// 技术词项（ASCII 标识符与术语表扩展）已经足够多时不再补充双字词项，
/// 避免高噪声的 CJK 二元词占用词项预算。
const CJK_BIGRAM_FALLBACK_THRESHOLD: usize = 4;

/// 兜底补充的 CJK 双字词项数量上限。
const CJK_BIGRAM_FALLBACK_LIMIT: usize = 4;

/// 英文停用词表，仅在提取查询词项时过滤，不影响索引内容。
const STOPWORDS: &[&str] = &[
    "a", "an", "and", "are", "as", "at", "be", "by", "for", "from", "how", "in", "is", "it", "of",
    "on", "or", "that", "the", "this", "to", "was", "what", "when", "where", "which", "who", "why",
    "will", "with",
];

/// 将查询文本拆分为去重后的检索词项。
///
/// 按非字母数字字符切分后，按以下优先级收集词项，避免 CJK 二元词占满词项预算
/// 而挤出真正有区分度的技术标识符与术语表扩展：
///
/// 1. ASCII 标识符原文及 CamelCase 子词；
/// 2. 连续 CJK 片段在受控术语表中的英文扩展；
/// 3. 仅当以上词项不足 [`CJK_BIGRAM_FALLBACK_THRESHOLD`] 个时，补充至多
///    [`CJK_BIGRAM_FALLBACK_LIMIT`] 个 CJK 双字词项，用于匹配中文文档正文。
///
/// 丢弃长度小于 2 的词项和英文停用词，按首次出现顺序保留，最多返回 `max_terms` 个词项。
#[must_use]
pub fn query_terms(query: &str, max_terms: usize) -> Vec<String> {
    collect_query_terms(query, max_terms, true)
}

/// 供消融评测关闭术语表，其他分词规则与产品路径保持一致。
#[must_use]
pub fn plain_query_terms(query: &str, max_terms: usize) -> Vec<String> {
    collect_query_terms(query, max_terms, false)
}

fn collect_query_terms(query: &str, max_terms: usize, expand_glossary: bool) -> Vec<String> {
    let raws: Vec<&str> = query
        .split(|c: char| !c.is_alphanumeric())
        .filter(|raw| raw.chars().count() >= 2)
        .collect();
    let mut terms: Vec<String> = Vec::new();
    // 第一优先级：ASCII 标识符原文与驼峰子词。
    for raw in &raws {
        for segment in ascii_segments(raw) {
            push_query_term(&mut terms, segment.to_lowercase(), max_terms);
            for part in split_camel_case(segment) {
                push_query_term(&mut terms, part.to_lowercase(), max_terms);
            }
        }
    }
    // 第二优先级：受控术语表的英文扩展词。
    if expand_glossary {
        for raw in &raws {
            for term in glossary_expansions(raw) {
                push_query_term(&mut terms, term, max_terms);
            }
        }
    }
    // 第三优先级：缺少技术词项时，用少量 CJK 双字词项兜底匹配中文文档。
    if terms.len() < CJK_BIGRAM_FALLBACK_THRESHOLD {
        let mut added = 0_usize;
        for raw in &raws {
            for phrase in cjk_bigrams(raw) {
                if added >= CJK_BIGRAM_FALLBACK_LIMIT {
                    break;
                }
                let before = terms.len();
                push_query_term(&mut terms, phrase, max_terms);
                if terms.len() > before {
                    added += 1;
                }
            }
        }
    }
    terms
}

/// 用户以代码格式明确点名的技术实体数量上限。
pub const MAX_FOCUS_TERMS: usize = 6;

/// 提取问题中显式点名的 API/选项/组件实体（反引号代码、CLI `--flag`、`Type::method`、`z.fn()`、`<Component>`）。
///
/// 仅接受含 ASCII 字母且长度不少于 3 的标识符，并按首次出现顺序去重；
/// 自然语言词与中文短语不会进入结果，用于区分「询问库中不存在的具体 API」
/// 与「缺少中文词汇的跨语言检索」。
#[must_use]
pub fn focus_terms(query: &str) -> Vec<String> {
    let mut terms: Vec<String> = Vec::new();
    let mut push = |candidate: &str| {
        if terms.len() >= MAX_FOCUS_TERMS {
            return;
        }
        let trimmed =
            candidate.trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != '_' && c != '-');
        if trimmed.chars().count() < 3
            || !trimmed.chars().any(|c| c.is_ascii_alphabetic())
            || !trimmed.chars().all(|c| {
                c.is_ascii_alphanumeric()
                    || matches!(
                        c,
                        '_' | '-'
                            | ':'
                            | '.'
                            | '<'
                            | '>'
                            | '#'
                            | '('
                            | ')'
                            | '\''
                            | '"'
                            | '/'
                            | '='
                    )
            })
        {
            return;
        }
        let normalized = trimmed.to_ascii_lowercase();
        if !terms.contains(&normalized) {
            terms.push(normalized);
        }
    };

    for capture in query.split('`').skip(1).step_by(2) {
        // 反引号内容可能含空格与调用参数，按空白/赋值拆出纯标识符候选（如 `lock_timeout`、`default_with`）。
        for part in capture
            .split(|c: char| c.is_whitespace() || matches!(c, '=' | '(' | ')' | ',' | '"' | '\''))
        {
            push(part);
        }
    }
    // 未加反引号的常见精确形态：限定命名空间路径、CLI 选项、方法调用、JSX 组件。
    for token in query.split(|c: char| {
        !(c.is_ascii_alphanumeric()
            || c == '_'
            || c == ':'
            || c == '-'
            || c == '.'
            || c == '<'
            || c == '>')
    }) {
        let qualified_path = token.contains("::")
            && token.len() >= 5
            && token
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == ':');
        let cli_flag = token.starts_with("--")
            && token.len() >= 5
            && token[2..]
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-');
        let method_call = token.len() >= 4
            && token.split('.').count() == 2
            && token.chars().any(char::is_uppercase)
            && token
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '.');
        if qualified_path || cli_flag || method_call {
            push(token);
        }
    }
    let mut rest = query;
    while let Some(start) = rest.find('<') {
        let after = &rest[start + 1..];
        let end = after.find('>').unwrap_or(after.len().min(40));
        let name = &after[..end];
        if name.len() >= 3
            && name.starts_with(|c: char| c.is_ascii_uppercase())
            && name.chars().all(|c| c.is_ascii_alphanumeric())
        {
            push(name);
        }
        rest = &after[end.min(after.len())..];
    }
    terms
}

/// 返回显式实体的核心标识符：取 `::`/`.` 末段并去掉调用括号与前缀符号。
///
/// 对 `left.right()` 形态保留 `left.right` 以区分实例方法（如 `.email()`）
/// 与顶层 API（如 `z.email()`），避免把相似方法当作证据充分的证明。
#[must_use]
pub fn focus_core(term: &str) -> &str {
    if let Some((left, right)) = term
        .strip_suffix("()")
        .and_then(|stem| stem.rsplit_once('.'))
    {
        let left = left.trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != '_');
        let right = right.trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != '_');
        if !left.is_empty() && !right.is_empty() {
            return &term[left.len()..term.len() - 2];
        }
    }
    let mut core = term.trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != '_' && c != '-');
    for sep in ["::", "."] {
        if let Some((_, tail)) = core.rsplit_once(sep) {
            core = tail;
        }
    }
    core.trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != '_' && c != '-')
}

/// 返回片段中连续的非 CJK 字符区间，避免中英混写（如 `zod的校验`）丢失英文标识符。
fn ascii_segments(raw: &str) -> Vec<&str> {
    let mut segments = Vec::new();
    let mut start: Option<usize> = None;
    for (index, ch) in raw.char_indices() {
        if is_cjk(ch) {
            if let Some(begin) = start.take() {
                segments.push(&raw[begin..index]);
            }
        } else if start.is_none() {
            start = Some(index);
        }
    }
    if let Some(begin) = start {
        segments.push(&raw[begin..]);
    }
    segments
}

/// 受控中英技术术语表：仅用于查询侧跨语言扩展，不改变索引内容。
///
/// 每项为 `(中文术语, 英文检索词)`；按最长匹配优先，避免短词覆盖长术语。
const CJK_TECH_GLOSSARY: &[(&str, &[&str])] = &[
    ("优雅关闭", &["graceful", "shutdown"]),
    ("取消令牌", &["cancellation", "token"]),
    ("线程安全", &["thread", "safe"]),
    ("环境变量", &["environment", "variable"]),
    ("命令行", &["cli", "command"]),
    ("版本控制", &["version"]),
    ("破坏性变更", &["breaking", "change"]),
    ("快速开始", &["quickstart", "getting", "started"]),
    ("常见问题", &["faq"]),
    ("故障排查", &["troubleshooting"]),
    ("健康检查", &["health", "check"]),
    ("依赖注入", &["dependency", "injection"]),
    ("连接池", &["connection", "pool"]),
    ("错误处理", &["error", "handling"]),
    ("异步运行时", &["async", "runtime"]),
    ("流式响应", &["streaming", "response"]),
    ("查询参数", &["query", "parameter"]),
    ("路径参数", &["path", "parameter"]),
    ("状态码", &["status", "code"]),
    ("请求头", &["request", "header"]),
    ("响应头", &["response", "header"]),
    ("超时时间", &["timeout"]),
    ("访问令牌", &["access", "token"]),
    ("刷新令牌", &["refresh", "token"]),
    ("权限控制", &["permission", "authorization"]),
    ("用户认证", &["authentication", "user"]),
    ("身份验证", &["authentication"]),
    ("授权", &["authorization"]),
    ("认证", &["authentication"]),
    ("取消", &["cancel", "cancellation"]),
    ("关闭", &["shutdown", "close"]),
    ("超时", &["timeout"]),
    ("并发", &["concurrency", "concurrent"]),
    ("并行", &["parallel"]),
    ("错误", &["error"]),
    ("异常", &["error", "exception"]),
    ("版本", &["version"]),
    ("配置", &["config", "configuration"]),
    ("安装", &["install", "installation"]),
    ("请求", &["request"]),
    ("响应", &["response"]),
    ("参数", &["parameter", "argument"]),
    ("返回", &["return"]),
    ("异步", &["async"]),
    ("线程", &["thread"]),
    ("锁", &["lock"]),
    ("内存", &["memory"]),
    ("缓存", &["cache"]),
    ("索引", &["index"]),
    ("检索", &["search", "retrieval"]),
    ("搜索", &["search"]),
    ("文档", &["document", "documentation"]),
    ("测试", &["test"]),
    ("编译", &["compile"]),
    ("构建", &["build"]),
    ("发布", &["release", "publish"]),
    ("权限", &["permission"]),
    ("重试", &["retry"]),
    ("连接", &["connection", "connect"]),
    ("解析", &["parse", "parser"]),
    ("序列化", &["serialize", "serialization"]),
    ("反序列化", &["deserialize", "deserialization"]),
    ("宏", &["macro"]),
    ("生命周期", &["lifetime"]),
    ("泛型", &["generic"]),
    ("闭包", &["closure"]),
    ("迭代器", &["iterator"]),
    ("枚举", &["enum"]),
    ("结构体", &["struct"]),
    ("模块", &["module"]),
    ("导入", &["import"]),
    ("导出", &["export"]),
    ("依赖", &["dependency"]),
    ("工作区", &["workspace"]),
    ("路由", &["route", "router"]),
    ("中间件", &["middleware"]),
    ("数据库", &["database"]),
    ("事务", &["transaction"]),
    ("查询", &["query"]),
    ("迁移", &["migration"]),
    ("快照", &["snapshot"]),
    ("回退", &["fallback"]),
    ("降级", &["fallback"]),
    ("限流", &["rate", "limit"]),
    ("重定向", &["redirect"]),
    ("证书", &["certificate"]),
    ("代理", &["proxy"]),
    ("日志", &["log", "logging"]),
    ("追踪", &["trace", "tracing"]),
    ("指标", &["metric"]),
    ("性能", &["performance"]),
    ("延迟", &["latency"]),
    ("吞吐", &["throughput"]),
    ("安全", &["security"]),
    ("加密", &["encrypt", "encryption"]),
    ("哈希", &["hash"]),
    ("签名", &["signature", "sign"]),
    ("校验", &["verify", "checksum"]),
    ("验证", &["validate", "verify"]),
    ("限制", &["limit"]),
    ("上限", &["limit"]),
    ("预算", &["budget"]),
    ("未找到", &["not", "found"]),
    ("无效", &["invalid"]),
    ("重复", &["duplicate"]),
    ("冲突", &["conflict"]),
    ("所有权", &["ownership"]),
    ("借用", &["borrow"]),
    ("可变", &["mutable"]),
    ("不可变", &["immutable"]),
    ("类型", &["type"]),
    ("接口", &["interface", "trait"]),
    ("函数", &["function"]),
    ("方法", &["method"]),
    ("运行时", &["runtime"]),
    ("任务", &["task"]),
    ("调度", &["schedule"]),
    ("信号", &["signal"]),
    ("通道", &["channel"]),
    ("队列", &["queue"]),
    ("指针", &["pointer"]),
    ("引用", &["reference"]),
    ("字符串", &["string"]),
    ("数组", &["array"]),
    ("切片", &["slice"]),
    ("元组", &["tuple"]),
    ("文件", &["file"]),
    ("目录", &["directory"]),
    ("路径", &["path"]),
    ("用户", &["user"]),
    ("角色", &["role"]),
    ("会话", &["session"]),
    ("令牌", &["token"]),
    ("密钥", &["key", "secret"]),
    ("压缩", &["compression", "compress"]),
    ("解压", &["decompress", "extract"]),
    ("归档", &["archive"]),
    ("部署", &["deploy", "deployment"]),
    ("兼容", &["compatible", "compatibility"]),
    ("废弃", &["deprecated", "deprecation"]),
    ("示例", &["example"]),
    ("用法", &["usage"]),
    ("教程", &["tutorial"]),
    ("指南", &["guide"]),
    ("参考", &["reference"]),
    ("初始化", &["init", "initialize"]),
    ("同步", &["sync"]),
    ("清理", &["clean"]),
    ("升级", &["upgrade"]),
    ("更新", &["update"]),
    ("删除", &["delete", "remove"]),
    ("创建", &["create"]),
    ("读取", &["read"]),
    ("写入", &["write"]),
    ("打开", &["open"]),
    ("启动", &["start"]),
    ("停止", &["stop"]),
    ("阻塞", &["block", "blocking"]),
    ("回调", &["callback"]),
    ("事件", &["event"]),
    ("循环", &["loop"]),
    ("匹配", &["match"]),
    ("模式", &["pattern", "mode"]),
    ("过滤", &["filter"]),
    ("排序", &["sort", "rank"]),
    ("分页", &["pagination", "page"]),
    ("分块", &["chunk", "chunking"]),
    ("向量", &["vector"]),
    ("语义", &["semantic"]),
    ("召回", &["recall"]),
    ("重排", &["rerank"]),
    ("相关性", &["relevance"]),
    ("精确", &["exact"]),
    ("模糊", &["fuzzy"]),
    ("大小写", &["case", "case-sensitive"]),
    ("转义", &["escape"]),
    ("编码", &["encode", "encoding"]),
    ("解码", &["decode", "decoding"]),
    ("格式", &["format"]),
    ("日期", &["date"]),
    ("时间", &["time"]),
    ("时区", &["timezone"]),
    ("持续时间", &["duration"]),
    ("毫秒", &["millisecond", "ms"]),
    ("整数", &["integer"]),
    ("浮点", &["float"]),
    ("布尔", &["boolean", "bool"]),
    ("字符", &["character", "char"]),
    ("字节", &["byte"]),
    ("协议", &["protocol"]),
    ("端口", &["port"]),
    ("地址", &["address"]),
    ("域名", &["domain"]),
    ("客户端", &["client"]),
    ("服务器", &["server"]),
    ("网络", &["network"]),
    ("上传", &["upload"]),
    ("下载", &["download"]),
    ("流式", &["stream", "streaming"]),
    ("缓冲区", &["buffer"]),
    ("读取器", &["reader"]),
    ("写入器", &["writer"]),
    ("适配器", &["adapter"]),
    ("提供者", &["provider"]),
    ("解析器", &["parser"]),
    ("序列化器", &["serializer"]),
    ("验证器", &["validator"]),
    ("处理器", &["handler"]),
    ("控制器", &["controller"]),
    ("服务", &["service"]),
    ("仓储", &["repository"]),
    ("领域", &["domain"]),
    ("应用", &["application"]),
    ("基础设施", &["infrastructure"]),
    ("端口与适配器", &["ports", "adapters"]),
    ("依赖倒置", &["dependency", "inversion"]),
    ("单一职责", &["single", "responsibility"]),
    ("接口隔离", &["interface", "segregation"]),
    ("控制反转", &["inversion", "control"]),
    ("建造者", &["builder"]),
    ("工厂", &["factory"]),
    ("观察者", &["observer"]),
    ("策略", &["strategy"]),
    ("装饰器", &["decorator"]),
    ("单例", &["singleton"]),
    ("门面", &["facade"]),
    ("模板方法", &["template", "method"]),
    ("责任链", &["chain", "responsibility"]),
    ("状态模式", &["state", "pattern"]),
    ("命令模式", &["command", "pattern"]),
    ("组合模式", &["composite"]),
    ("桥接", &["bridge"]),
    ("原型", &["prototype"]),
    // 常见通用技术词汇：需求、声明与差异描述。
    ("必填", &["required"]),
    ("可选", &["optional"]),
    ("默认", &["default"]),
    ("顺序", &["order"]),
    ("请求体", &["body"]),
    ("大小", &["size"]),
    ("类型谓词", &["type", "predicate"]),
    ("谓词", &["predicate"]),
    ("类型守卫", &["type", "guard"]),
    ("守卫", &["guard"]),
    ("形式", &["form"]),
    ("声明", &["declare", "declaration"]),
    ("区别", &["difference"]),
    ("避免", &["avoid"]),
    ("新增", &["add"]),
    ("合并", &["merge"]),
    ("配置项", &["configuration"]),
    ("字段", &["field"]),
    ("别名", &["alias"]),
    ("名称", &["name"]),
    ("对象", &["object"]),
    ("调用", &["call"]),
    ("结果", &["result"]),
    ("自定义", &["custom"]),
    ("特性", &["feature"]),
    ("参数名", &["parameter", "name"]),
];

/// 按最长匹配从 CJK 文本中提取受控英文检索词，每个术语仅输出一次。
fn glossary_expansions(text: &str) -> Vec<String> {
    let chars: Vec<char> = text.chars().collect();
    let mut expansions: Vec<String> = Vec::new();
    let mut index = 0;
    while index < chars.len() {
        let mut best: Option<(usize, &[&str])> = None;
        for (key, translations) in CJK_TECH_GLOSSARY {
            let key_chars: Vec<char> = key.chars().collect();
            let end = index + key_chars.len();
            if end <= chars.len()
                && chars[index..end] == key_chars[..]
                && best.is_none_or(|(length, _)| key_chars.len() > length)
            {
                best = Some((key_chars.len(), translations));
            }
        }
        if let Some((length, translations)) = best {
            for term in translations {
                if !expansions.iter().any(|existing| existing == term) {
                    expansions.push((*term).to_string());
                }
            }
            index += length;
        } else {
            index += 1;
        }
    }
    expansions
}

/// 为文本补充标识符和 CJK 双字词项，提升技术文档检索召回。
///
/// 原文保持不变；对包含驼峰边界的片段追加拆分词（如 `CancellationToken` 追加
/// `Cancellation Token`），并为连续 CJK 字符追加重叠双字词项（如 `优雅关闭` 追加
/// `优雅 雅关 关闭`）。若没有变体，返回原文副本。
#[must_use]
pub fn expand_identifiers(text: &str) -> String {
    let mut extras: Vec<String> = Vec::new();
    let mut run = String::new();
    for ch in text.chars().chain(std::iter::once(' ')) {
        if ch.is_alphanumeric() {
            run.push(ch);
            continue;
        }
        if !run.is_empty() {
            let parts = split_camel_case(&run);
            if parts.len() > 1 {
                extras.extend(parts);
            }
            for phrase in cjk_bigrams(&run) {
                if !extras.contains(&phrase) {
                    extras.push(phrase);
                }
            }
            run.clear();
        }
    }
    if extras.is_empty() {
        text.to_string()
    } else {
        format!("{text}\n{}", extras.join(" "))
    }
}

/// 将正文拆分为句子，并忽略行内代码中的标点。
///
/// 句末标点仅在后接空白或文本结尾时生效，避免切开版本号、路径和字段名。
#[must_use]
pub fn split_sentences(text: &str) -> Vec<&str> {
    let mut sentences = Vec::new();
    let mut start = 0_usize;
    let mut inline_ticks = 0_usize;
    let mut chars = text.char_indices().peekable();

    while let Some((index, character)) = chars.next() {
        if character == '`' {
            let mut tick_count = 1_usize;
            while chars.peek().is_some_and(|(_, next)| *next == '`') {
                chars.next();
                tick_count += 1;
            }
            if inline_ticks == 0 {
                inline_ticks = tick_count;
            } else if inline_ticks == tick_count {
                inline_ticks = 0;
            }
            continue;
        }
        if inline_ticks != 0 {
            continue;
        }
        let is_terminal = character == '\n'
            || (matches!(character, '.' | '?' | '!')
                && chars.peek().is_none_or(|(_, next)| next.is_whitespace()));
        if is_terminal {
            let end = index + character.len_utf8();
            let sentence = text[start..end].trim();
            if !sentence.is_empty() {
                sentences.push(sentence);
            }
            start = end;
        }
    }
    let remaining = text[start..].trim();
    if !remaining.is_empty() {
        sentences.push(remaining);
    }
    sentences
}

fn push_query_term(terms: &mut Vec<String>, term: String, max_terms: usize) {
    if term.chars().count() < 2
        || STOPWORDS.contains(&term.as_str())
        || terms.contains(&term)
        || terms.len() >= max_terms
    {
        return;
    }
    terms.push(term);
}

/// 对连续中日韩字母/表意文字按字符对切分，兼容 FTS5 的空格分词。
fn cjk_bigrams(text: &str) -> Vec<String> {
    let chars: Vec<char> = text.chars().collect();
    let mut phrases = Vec::new();
    let mut start = 0;
    while start < chars.len() {
        if !is_cjk(chars[start]) {
            start += 1;
            continue;
        }
        let mut end = start + 1;
        while end < chars.len() && is_cjk(chars[end]) {
            end += 1;
        }
        for pair in chars[start..end].windows(2) {
            phrases.push(pair.iter().collect());
        }
        start = end;
    }
    phrases
}

/// 分词与 SAG2 扩展共用的中日韩文字范围。
#[must_use]
pub fn is_cjk(ch: char) -> bool {
    matches!(
        ch as u32,
        0x1100..=0x11ff
            | 0x2e80..=0x2fff
            | 0x3040..=0x30ff
            | 0x3100..=0x312f
            | 0x3130..=0x318f
            | 0x31a0..=0x31bf
            | 0x31f0..=0x31ff
            | 0x3400..=0x4dbf
            | 0x4e00..=0x9fff
            | 0xac00..=0xd7af
            | 0xf900..=0xfaff
            | 0x20000..=0x2fa1f
            | 0x30000..=0x323af
    )
}

/// 按驼峰边界拆分一个字母数字片段。
#[must_use]
pub fn split_camel_case(run: &str) -> Vec<String> {
    let chars: Vec<char> = run.chars().collect();
    let mut parts = Vec::new();
    let mut start = 0_usize;
    for index in 1..chars.len() {
        let previous = chars[index - 1];
        let current = chars[index];
        let next_is_lower = chars.get(index + 1).is_some_and(|c| c.is_lowercase());
        let boundary = (previous.is_lowercase() && current.is_uppercase())
            || (previous.is_uppercase() && current.is_uppercase() && next_is_lower);
        if boundary {
            parts.push(chars[start..index].iter().collect::<String>());
            start = index;
        }
    }
    parts.push(chars[start..].iter().collect());
    parts
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn query_terms_filters_stopwords_duplicates_and_limits() {
        assert_eq!(
            query_terms("How to cancel a CancellationToken?", 16),
            vec!["cancel", "cancellationtoken", "cancellation", "token"]
        );
        assert_eq!(
            query_terms("graceful shutdown graceful shutdown", 16),
            vec!["graceful", "shutdown"]
        );
        assert_eq!(query_terms("the of and", 16), Vec::<String>::new());
        assert_eq!(query_terms("alpha beta gamma", 2), vec!["alpha", "beta"]);
        assert_eq!(query_terms("a b c", 16), Vec::<String>::new());
    }

    #[test]
    fn expand_identifiers_appends_camel_case_parts() {
        let expanded = expand_identifiers("CancellationToken in HTTPResponse");
        assert!(expanded.starts_with("CancellationToken in HTTPResponse"));
        let extra = expanded.split_once('\n').expect("expanded text has extras");
        assert_eq!(extra.1, "Cancellation Token HTTP Response");
    }

    #[test]
    fn query_terms_prefers_glossary_and_falls_back_to_cjk_bigrams() {
        let terms = query_terms("优雅关闭", 16);
        assert_eq!(terms, vec!["graceful", "shutdown", "优雅", "雅关", "关闭"]);
        assert_eq!(expand_identifiers("优雅关闭"), "优雅关闭\n优雅 雅关 关闭");
    }

    #[test]
    fn query_terms_keep_identifiers_before_cjk_bigrams_within_budget() {
        // 中文叙述在前、英文标识符在后时，标识符与术语表扩展不能因预算被 CJK 二元词挤出。
        let query = "在 FastAPI 0.115.0 中，如何声明一个必填的查询参数？与默认值为 None 的可选参数有什么区别";
        let terms = query_terms(query, 16);
        for expected in [
            "fastapi",
            "required",
            "query",
            "parameter",
            "optional",
            "default",
        ] {
            assert!(
                terms.iter().any(|term| term == expected),
                "missing {expected} in {terms:?}"
            );
        }
        assert!(terms.len() <= 16);
        // 技术词项已经足够时不再追加 CJK 二元词。
        assert!(!terms.iter().any(|term| term == "如何"));
        // 纯中文短查询仍保留双字词兜底。
        let terms = query_terms("优雅关闭", 16);
        assert!(terms.iter().any(|term| term == "优雅"));
        // 中英混写（无空格分隔）同样保留英文标识符。
        let terms = query_terms("zod的flatten方法", 16);
        assert!(terms.iter().any(|term| term == "zod"));
        assert!(terms.iter().any(|term| term == "flatten"));
    }

    #[test]
    fn query_terms_expands_chinese_questions_with_controlled_english_glossary() {
        let terms = query_terms("如何优雅关闭 Tokio 运行时并设置超时？", 16);
        for expected in ["graceful", "shutdown", "runtime", "timeout", "tokio"] {
            assert!(
                terms.iter().any(|term| term == expected),
                "missing {expected} in {terms:?}"
            );
        }
        // 最长匹配优先：多字术语不应再拆出短词重复扩展。
        let terms = query_terms("优雅关闭", 16);
        assert!(!terms.iter().any(|term| term == "close"));
        // 纯英文查询不受术语表影响。
        assert_eq!(
            query_terms("graceful shutdown", 16),
            vec!["graceful", "shutdown"]
        );
    }

    #[test]
    fn split_sentences_keeps_versions_and_inline_code_together() {
        assert_eq!(
            split_sentences("Use version 1.2.3 and `foo. bar()` today. Next sentence!"),
            vec![
                "Use version 1.2.3 and `foo. bar()` today.",
                "Next sentence!"
            ]
        );
    }

    #[test]
    fn expand_identifiers_keeps_plain_text_unchanged() {
        let text = "graceful shutdown: 2 seconds";
        assert_eq!(expand_identifiers(text), text);
        assert_eq!(expand_identifiers("snake_case_name"), "snake_case_name");
    }
}
