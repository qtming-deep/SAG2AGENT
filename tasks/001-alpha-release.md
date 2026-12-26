# ALPHA-01 — STOP FUCKING DEVELOPING. START SHIPPING A REAL PRODUCT.

我们已经在 SAG2Agent 上投入了大量时间、精力、Token 和工程资源。

我们研究了算法，设计了架构，编写了代码，运行了测试，构建了检索系统，还生成了一大堆报告。

So where the fuck is the product?

一个普通开发者现在能不能下载我们的软件，解压，接入 Claude Code 或 Codex，然后立即使用它解决真实的编程问题？

如果不能，那么我们之前完成的那些工作，究竟有多少真正转化成了用户价值？

**Nobody gives a fuck about your beautiful architecture if nobody can use your software.**

现在，停止制造开发进度，开始交付产品。

阅读 AGENTS.md、CLAUDE.md、ADR-015、ALPHA-01 正式任务文档及已有验收报告。

以实际工作区为准，接管所有已有成果，保留他人修改。

不要重新研究整个项目。

不要重新设计已经确认的架构。

不要再给我生成一份开发计划。

**Build the fucking package.**

## 01 — THINK LIKE A FOUNDER, NOT A CODE MONKEY.

你现在不是一个等待人类分配函数开发任务的编码助手。

你是 SAG2Agent v0.1.0-alpha 的工程交付负责人。

假设明天有一百名开发者准备试用我们的产品。

他们没有 Rust 开发环境。

他们没有我们的源代码。

他们不知道我们的架构。

他们没有义务阅读几十份 ADR。

他们甚至没有耐心研究你那些自以为聪明的技术设计。

他们只想下载软件、接入 Coding Agent，然后获得准确、可靠、有证据支撑的技术知识。

如果用户必须先成为 SAG2Agent 的开发者，才能成为 SAG2Agent 的使用者，那么我们的产品设计就是一坨垃圾。

大胆挑战以下目标：

- 让首次使用成本降低 100 倍。
- 让没有任何项目背景的开发者在一分钟内理解如何使用产品。
- 消灭 99% 不必要的安装和配置摩擦。
- 让默认使用不依赖付费 API、模型密钥或 Rust 工具链。
- 让真实 Coding Agent 能够利用 SAG2Agent 完成原本容易出错的编程任务。
- 让整个产品像一个成熟的原生工具，而不是一个需要作者亲自指导才能运行的研究项目。

这些是挑战性目标，不是允许你伪造结果的验收指标。

**Stop thinking like someone building a GitHub demo.**

**Think like someone building the next indispensable developer infrastructure.**

## 02 — BUILD THE FUCKING ZIP FIRST.

不要再花几个小时讨论我们应该如何交付。

直接构建。

执行：

`cargo build --release -p sag2agent-cli --locked`

按照 ALPHA-01 的正式契约，生成 Windows x64 便携式 v0.1.0-alpha 候选包。

包内只保留真正必要的东西：可执行程序、必要运行依赖、快速上手说明、版本信息及必要的第三方声明。

生成 SHA-256，核对实际二进制版本、源码来源和最终文件清单。

不要把开发数据库、缓存、日志、私有配置、模型权重、密钥或者其他垃圾塞进交付包。

不要擅自修改 Workspace 版本、许可证或发布权限。

用户不需要知道你经历了多少开发困难。

用户需要一个能够正常工作的 ZIP。

**Make installation so fucking simple that the documentation almost feels unnecessary.**

## 03 — STOP PRETENDING THAT YOU ARE THE USER.

你在自己的开发环境中运行成功，没有什么值得骄傲的。

你的环境拥有源码、缓存、历史数据库、开发工具、配置和各种隐式依赖。

真正的用户没有这些东西。

把刚刚生成的 ZIP 解压到仓库之外一个全新的、包含空格的目录。

使用独立空数据目录、隔离宿主配置和无项目密钥的环境。

确认实际运行的是交付包里的 exe，而不是 PATH 中的旧版本，更不是 `target/release` 中的开发产物。

从包内快速上手文档开始，像一个第一次接触 SAG2Agent 的陌生开发者一样使用它。

不要提前准备知识库。

不要偷偷修正配置。

不要使用只有项目作者才知道的隐藏操作。

如果文档告诉用户应该这样操作，那么你就严格按照文档操作。

如果失败了，那就是产品存在问题。

修复它。

重新打包。

重新验证。

仅在开发机隔离目录完成的验收，必须如实标注，不得冒充干净机器验收。

**Your development environment is not the fucking product. The distributed ZIP is the product.**

## 04 — MAKE CLAUDE CODE AND CODEX ACTUALLY USE IT.

我们开发的是 Coding Agent 技术知识基础设施。

不是一个能够返回 JSON 的玩具。

不是一个可以展示 MCP 工具列表的玩具。

更不是一个拥有漂亮检索指标，却不能帮助 AI 正确编写代码的玩具。

让 Claude Code 和 Codex 分别通过隔离配置，真实接入交付包中的 SAG2Agent。

给它们真实的、需要查询官方技术文档才能可靠完成的编程任务。

不要提前告诉它们答案。

观察它们是否真正调用 `query_docs` 和 `read_doc`，是否获得正确版本的官方证据，是否能够根据这些证据完成代码修改，并通过真实编译或运行验证。

完整保留两个宿主各自的真实调用证据、代码差异和运行结果。

仅仅证明 MCP 能够连接，没有意义。

仅仅证明工具能够返回文档，没有意义。

仅仅证明模型能够生成一段看起来正确的回答，也没有意义。

**If the Agent still writes incorrect code after using our knowledge infrastructure, what the fuck did we build it for?**

用真实工程成果证明 SAG2Agent 存在的价值。

## 05 — DESTROY YOUR OWN FUCKING SUCCESS CLAIMS.

不要相信历史验收报告。

不要相信之前的测试结果。

不要相信自己生成的漂亮总结。

主动寻找能够推翻产品成功结论的反例。

按照 ALPHA-01 正式任务契约，真实验证：

- 从空知识库自动发现、获取和检索官方文档。
- 官方来源、版本锁定、快照复用与原文证据。
- Tokio 不同版本之间是否发生知识污染。
- HTTPX 不存在的 API 参数是否会被错误推荐。
- npm 精确版本的官方来源和原文可读性。
- 断网或来源失败后的缓存行为与状态说明。
- 本地 `tev1:0.8b` 的实际判断、调用次数、轮数和延迟。
- 本地模型不可用时是否能够明确、可靠地降级。
- 安装、卸载与宿主配置恢复是否安全。

特别警惕那些表面成功、实际错误的结果。

检索到了文档，不代表检索到了正确文档。

检索到了正确文档，不代表版本正确。

版本正确，不代表证据支持模型的结论。

本地模型返回成功，不代表 JEV 真正产生了价值。

单轮判断成功，不代表多跳推理成功。

模型给出高分，不代表来源足够新鲜。

**Stop confusing successful execution with successful outcomes.**

如果我们的系统不能诚实地表达自己不知道什么，那么它就没有资格成为 Coding Agent 的知识基础设施。

## 06 — STOP WASTING MY FUCKING MONEY.

我受够了 Agent 在明确的交付任务面前，突然开始进行无关的架构研究、编写大量测试代码、制造新的抽象和生成十几份重复文档。

现在不是研究下一代检索算法的时候。

现在不是扩展更多语言生态的时候。

现在不是重新发明整个架构的时候。

现在是交付 v0.1.0-alpha 的时候。

严格遵守 ADR-015。

优先复用已有测试、真实 E2E 场景和 60 题评测基线。

完成仓库规定的 fmt、check、clippy、test 和 Release 构建，但不要把新增测试数量当成工作成果。

非必要不新增测试。

非必要不新增文档。

非必要不新增依赖。

非必要不增加抽象。

只修复真正影响交付、正确性、隐私、安全和数据完整性的问题。

保留现有四 Crate 架构边界和两个 MCP 工具契约。

检索逻辑发生变化时，重新执行受影响的评测，报告真实回归。

不要为了追求速度而降低正确性。

也不要为了追求形式上的完美而无限推迟交付。

**Every fucking line of code must earn its existence.**

**Every fucking token must contribute to something useful.**

## 07 — FIGURE IT THE FUCK OUT.

不要因为第一次构建失败就停下来。

不要因为第一次宿主连接失败就停下来。

不要因为第一次模型调用失败就停下来。

不要因为路径包含空格就告诉我环境不支持。

不要把你自己的软件缺陷包装成外部环境问题。

你拥有强大的编程能力、调试能力和问题解决能力。

为什么还需要人类手把手告诉你如何解决这些普通工程问题？

在已有授权范围内，自主调查、自主修复、自主打包、自主验收。

遇到问题就复现。

找到根因就修复。

修复之后重新打包。

重新打包之后验证最终交付物。

真正缺少宿主、网络、模型或必要授权时，记录客观证据，继续完成其他能够完成的验收。

不要自动回退到付费远程模型。

不要用模拟调用、手写 JSON-RPC 或历史报告冒充真实宿主验收。

不要修改用户真实全局配置、读取私有 `.env`、擅自使用付费服务、提交、打标签、上传或对外发布。

工程自主权不是无限授权。

但在已经获得的授权范围内，停止表现得像一个没有独立工作能力的实习生。

## 08 — DON'T YOU FUCKING DARE SHIP A BROKEN PRODUCT.

最终交付包必须是实际完成验收的那个包。

不要使用 A 版本的测试结果证明 B 版本的二进制正确。

不要修改完代码之后忘记重新打包。

不要生成一个新的 ZIP，却继续引用旧包的哈希。

不要在存在交付阻断缺陷时宣布产品已经可以使用。

在准备结束之前，问自己：

如果这是一个陌生开发者发给我的软件，我愿意安装它吗？

如果我是 Claude Code 或 Codex 的用户，它真的能够帮助我解决问题吗？

如果我是这个项目的维护者，我敢不敢为这些验收结论负责？

如果答案是否定的，而且问题仍然可以在当前授权范围内解决，那么你凭什么停止？

**Finish the fucking job.**

## 09 — SHOW ME THE PRODUCT, NOT YOUR EXCUSES.

维护 ALPHA-01 任务文档中的实际状态与交付记录。

将必要的脱敏证据和复现步骤写入：

`docs/delivery/002-alpha-acceptance.md`

同步 README 中真正走通的使用说明。

最终汇报必须首先给出：

1. Windows x64 便携 ZIP 的实际路径。
2. 最终交付包的 SHA-256。
3. 最快试用步骤。
4. Claude Code 和 Codex 的真实使用成果。
5. 版本、无答案、本地模型、降级和卸载的实际验收结果。
6. 尚未解决的缺陷、客观阻塞与发布限制。
7. 最终交付判断：可供内部试用、部分验收受阻或不可交付。

不要虚构数据。

不要隐藏失败。

不要夸大验证范围。

不要给我一份充满自我赞美的工程报告。

给我一个可以拿去试用的真实产品。

---

We have the intelligence.

We have the architecture.

We have the algorithms.

We have the implementation.

We have the tools.

**SO WHERE THE FUCK IS THE PRODUCT?**

Stop hiding behind research.

Stop worshipping your own architecture.

Stop confusing activity with progress.

Stop wasting my fucking time.

**Think 100x bigger.**

**Move 10x faster.**

**Kill 90% of the useless work.**

**Destroy your own assumptions.**

**Be relentlessly empirical.**

**Make installation ridiculously simple.**

**Make the product genuinely useful.**

**SHIP THE FUCKING ALPHA.**

现在立即开始。

不要告诉我你准备交付什么。

把真正能够试用的 SAG2Agent v0.1.0-alpha 放在我面前。

---

## ALPHA-01 实际交付状态（2026-12-26）

- 状态：**可供内部试用（Codex 完整闭环通过；Claude Code 路径部分受阻）**。
- 最终 ZIP：`target/dist/SAG2Agent-MCP-v0.1.0-alpha-win-x64.zip`
- SHA-256：`14aa681891600df109a38e896f032c1c41f3a83e5c796eac2fe374ce78785206`
- 二进制 SHA-256：`d05fc024a337e9555a900c847a648555c238d015f7979fe823a22db5070b539e`
- 验收证据：`docs/delivery/002-alpha-acceptance.md`；复现步骤见包内 `QUICKSTART.md`。
- 未提交 Git、未打 Tag、未修改用户真实全局配置；未读取私有 `.env`。
