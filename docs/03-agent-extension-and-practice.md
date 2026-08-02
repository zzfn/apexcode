# 让 Agent 变强的扩展与实践

> 系列第 3 篇 / 共 3 篇
>
> [第 1 篇](01-agent-request-journey.md)讲请求链路，[第 2 篇](02-agent-thinking-and-memory.md)讲决策与记忆。这一篇讲怎么给 Agent 扩展能力（Skill、MCP、ACP、Hooks、Subagent / Multi-Agent），以及日常使用中的注意事项。

## 本篇讲什么

- Skill：可复用的指令、流程和资源如何被激活和使用
- MCP：Agent 如何连接外部工具和业务系统
- ACP：前端如何连接 Agent（与 MCP 相对）
- Hooks：主程序如何把运行时机开放给外部干预
- Subagent 与 Multi-Agent：多个 Agent 如何分工协作
- 日常使用注意事项：提示词、上下文、权限、成本的实用建议

## Skill 的生命周期

Skill 是一组可复用的指令、流程、工具约束和资源。它不是模型，也不是一次工具调用。

```text
安装 / 配置
    -> 发现 Skill 并建立元数据索引
    -> 收到用户任务
    -> 匹配候选 Skill
    -> 第一次模型请求前激活
    -> 注入指令、资源和工具定义
    -> Agent Loop 持续使用
    -> 按需调用 Skill 中的工具或脚本
    -> 任务变化时重新匹配
    -> 任务结束后释放激活状态
```

具体时序：

```text
用户任务：生成一份演示文稿
    -> 匹配 presentation
    -> 读取 Skill 指令
    -> 注册相关工具
    -> 注入 system / developer context
    -> 第一次请求业务模型
```

注意这里的注册时机：安装/配置阶段只做"发现 Skill 并建立元数据索引"，**不会注册任何工具或指令**。真正的注册发生在收到任务、匹配到候选 Skill 之后、第一次模型请求之前——此时才把 Skill 声明的工具注册进可用工具列表，并把指令注入 system / developer context。任务变化时会重新匹配并重新注册，任务结束后释放激活状态。

Skill 中的脚本和资源不会因为 Skill 被激活就自动执行。只有模型生成对应工具调用，主程序才会真正执行。

Subagent 是否继承 Skill 需要显式决定：

```text
显式继承：使用主 Agent 的 Skill
显式指定：使用另一个 Skill
完全隔离：不加载主 Agent 的 Skill
```

## MCP 的介入时机

MCP 是 Agent 连接外部工具和资源的协议层：

```text
主程序
    -> MCP Client
        -> MCP Server
            -> 搜索、数据库、文件、文档或业务系统
```

MCP 有两个关键时机：

```text
Agent 启动或会话建立
    -> 连接 MCP Server
    -> 发现 tools / resources / prompts
    -> 注册可用能力

Agent Loop 某一轮
    -> 模型选择 MCP tool
    -> MCP Client 转发调用
    -> MCP Server 访问外部系统
    -> 结果带着 tool_call_id 回到 Context
```

MCP 与 Skill 的注册时机不同：MCP 在 Agent 启动或会话建立时注册一次（会话级），Skill 在每次任务匹配后、第一次模型请求前注册（任务级）。任务切换时 Skill 会重新匹配注册，MCP 则沿用会话已注册的能力。

MCP Server 不会自动执行所有工具。只有模型生成对应调用，主程序才会真正执行：

```text
response = model(messages, discovered_tools)
result = mcp_client.call(
    server="analytics",
    tool="query_database",
    arguments=response.tool_call.arguments
)
messages.append(tool_result(response.tool_call.id, result))
```

```text
MCP       = 工具连接协议
Tool Use  = 调用工具的行为
Agent Loop = 组织调用的运行机制
```

## ACP（Agent 客户端协议）

MCP 解决"Agent 连工具"，ACP（Agent Client Protocol）解决"前端连 Agent"：

```text
编辑器 / IDE
    -> ACP Client
        -> ACP Agent
            ->（内部仍是 Agent Loop，通过 MCP 连工具）
```

没有 ACP 之前，每个编辑器都要为每个 Agent 写一套专属集成；有了 ACP，同一套编辑器可以接入不同的 Agent，同一个 Agent 也能被不同的编辑器调用——前端和 Agent 互相解耦。

与 MCP 的分工：

```text
MCP  = Agent 向下连接工具和资源，能力可插拔
ACP  = 前端向上连接 Agent，Agent 本身可插拔
```

一个是"Agent 有什么能力"，一个是"谁在操作 Agent"。两条协议正交，共同构成 Agent 生态的标准化底座。

## 事件钩子（Hooks）

Agent Loop 运行时会产生一系列事件：工具调用前、工具执行后、需要人工确认、任务完成……主程序把这些时机暴露成"钩子"，允许外部脚本介入：

```text
工具调用前 -> 校验参数，拦截或放行
工具执行后 -> 检查结果，记录审计日志
任务完成   -> 通知，触发后续流程
```

钩子不改变 Agent 的决策逻辑，只在特定时点插入外部行为。它把可观测性（Events）和可控性（Policy）开放给了外部系统——企业的安全策略、审计、自动化流水线，很多都建立在钩子上：比如"禁止模型执行某些危险命令"这类规则，不必改 Agent 本体，写个钩子就能拦下来。

## Subagent 与 Multi-Agent（多代理协作）

### Subagent（子代理）

Subagent 是主 Agent 委派的独立任务执行单元。它拥有自己的 Context 和 Agent Loop：

```text
主 Agent
    -> 创建任务描述
    -> 选择模型、Skill 和工具
    -> 传入必要上下文
    -> Subagent 独立执行
    -> 返回结构化结果摘要
    -> 主 Agent 写回 Context 并继续决策
```

```text
function run_subagent(task, context, tools):
    state = [subagent_prompt, task, context]
    while true:
        response = model(state, tools)
        if response.has_no_tool_call:
            return response.text
        result = execute_tools(response.tool_calls)
        state.append(result)
```

### Multi-Agent（多代理协作）

Multi-Agent 是多个 Agent 之间的协作系统：

```text
Coordinator
    -> Researcher
    -> Analyst
    -> Writer
    -> Reviewer
Coordinator -> 汇总并决定是否继续
```

独立任务可以并行：

```text
Researcher A ─┐
Researcher B ─┼-> Coordinator 汇总
Researcher C ─┘
```

有依赖的任务需要串行传递：

```text
Research -> Analyst -> Writer -> Reviewer
```

协调器的核心逻辑：

```text
plan = coordinator.split(goal)

if plan.tasks_are_independent:
    results = parallel_run(plan.tasks)
else:
    results = sequential_run(plan.tasks)

return coordinator.summarize(results)
```

Subagent 关注一次委派和上下文隔离；Multi-Agent 关注多个 Agent 的角色分工、通信和协调。代价是通信、状态同步、重复工作和错误处理都会增加。

## 常见场景

代码 Agent 只是 Agent Loop 的一个具体应用：

```text
代码开发：搜索、读取、编辑、测试
资料研究：搜索、读取、筛选、引用
数据分析：查询、计算、校验、解释
业务自动化：查询、操作、确认、回写
测试与质量：生成用例、定位失败、修复回归
内容生产：检索素材、起草、校对、润色
```

每个场景更换工具和权限，基本链路不变：

```text
模型决策 -> 调用工具 -> 获取结果 -> 写回 Context -> 再次决策
```

LangGraph、DeepAgents 可以作为 Agent Loop 的工程化实现，但这条基本链路仍然成立。

## 日常使用注意事项

### 提示词

除了描述想要的结果，最好再给出范围、约束和验收条件：

```text
目标：修复登录失败问题
范围：只修改 auth 模块
约束：保持现有 API，不引入新依赖
验证：运行登录相关测试并检查 diff
输出：说明原因、修改文件和验证结果
```

任务越复杂，越应该明确"做到什么算完成"，而不是只说"帮我处理一下"。

### 上下文和缓存

- 先让 Agent 搜索定位，再提供或读取相关内容，避免一开始塞入整个项目
- 保持稳定的系统指令和工具定义，减少无意义的前缀变化
- 动态信息放在上下文后部，便于服务端复用稳定前缀
- 别想当然地认为每个 API 都会命中 Prompt Cache，缓存命中需要服务端支持并实际观测
- 压缩上下文时保留目标、约束、关键结果和未完成事项

KV Cache 或 Prompt Cache 优化的是重复计算，不等于模型拥有长期记忆。

### 工具和权限

- 读操作和写操作分开授权
- shell、数据库写入、发送消息等副作用操作需要审批或沙箱
- MCP Server 只开放任务需要的工具和数据范围
- 工具返回结果要包含清晰的状态、错误和证据
- 模型说"完成"不等于真的完成，最好检查一下真实结果

### Skill 和 Memory

- Skill 只加载当前任务需要的能力，避免把无关指令全部注入上下文
- 外部 Skill、MCP 工具和脚本要先确认来源和权限
- 临时任务信息不要默认写入长期 Memory
- 读取 Memory 后要检查是否过期、冲突或不适用于当前任务

### Planning 和 Multi-Agent

- 简单任务直接执行，复杂任务再拆计划
- 只有相互独立的子任务才适合并行
- 子 Agent 接收最小必要上下文，并返回结构化结果
- 主 Agent 负责汇总、去重和最终验证，对子 Agent 的结果要验证，别无条件相信

### 成本和可靠性

- 限制最大回合数、重复调用和工具输出长度
- 记录 Token、延迟、工具调用次数和重试次数
- 对关键任务保留 diff、日志、测试结果或引用来源
- 把"完成"定义为通过验证，而不是模型输出最终回答

## 总结（全系列）

三篇合起来，基本覆盖了 Agent 的主要概念：

```text
LLM API       负责请求和响应
Agent Loop    负责持续运行
Tool Use      负责连接外部能力
ReAct         负责行动、观察和再行动
Planning      负责拆分任务阶段
Context       负责当前回合的信息
Memory        负责跨任务复用的信息
Harness       负责权限、状态和执行边界
Skill         负责复用指令和流程
MCP           负责连接外部系统
ACP           负责连接前端与 Agent
Hooks         负责在运行时机插入外部干预
Subagent      负责一次委派和上下文隔离
Multi-Agent   负责多个 Agent 的分工协作
```

可以把 Agent 理解成一个在受控环境中持续获得反馈、采取行动并验证结果的系统，而不是一次生成答案就结束。

### 读完可以做点什么

- 下次用 Agent 时，观察它在工具调用前后的判断：它通常先搜索定位、再读取内容、再动手修改，而不是一次生成完。
- 试试用"范围 + 约束 + 验收条件"的写法下任务（见"日常使用注意事项"），对比输出质量的变化。

## 附：KV Cache 与部署权衡

正文没有展开推理层的性能细节，因为它不影响"Agent 怎么工作"的理解。如果你关心部署和成本，继续往下看。

Transformer 每层 Attention 会为 Token 计算 `Q`、`K`、`V`：

```text
Q = 当前 Token 用来查询什么
K = 当前 Token 可以被怎样匹配
V = 当前 Token 实际提供什么内容
```

生成下一个 Token 时，历史 Token 的 `K` 和 `V` 不需要重新计算，因此推理引擎会缓存它们：

```text
第 1 个 Token -> K1, V1
第 2 个 Token -> K2, V2
第 3 个 Token -> K3, V3

生成第 4 个 Token：
Q4 读取 [K1, K2, K3]，并使用 [V1, V2, V3]
```

KV Cache 存的是模型内部的浮点张量，不是原始文本，通常位于推理服务的 GPU 显存，也可能分页到 CPU 内存：

```text
KV Cache
├── 每层 Transformer 的 K 张量
├── 每层 Transformer 的 V 张量
├── Attention Head 对应的数据
└── 已处理 Token 的位置
```

近似占用量：

```text
2 × 层数 × Token 数 × KV Head 数 × Head 维度 × 每元素字节数
```

同一个生成请求内，KV Cache 会持续复用。跨请求是否复用前缀，取决于服务端的 Prompt Cache 实现；普通 API 不保证一定命中。

### 部署的权衡

KV Cache 可以理解为用显存换时间：省去历史 Token 的重复计算，代价是显存占用随上下文长度线性增长。

```text
优点：历史 Token 不重算，生成更快
代价：2 × 层数 × Token 数 × KV Head 数 × Head 维度 × 每元素字节数
     上下文越长、并发越高，显存越紧张
```

KV Cache 是推理服务内部的有状态数据，这让部署多了几层约束：

```text
- 缓存常驻 GPU 显存，长上下文 + 高并发容易吃爆显存
- 有状态请求不能随意调度到其他机器，影响负载均衡
- 量化 KV Cache（FP8 / INT8）和 GQA / MQA 缩减 KV Head 数
- PagedAttention 按页分配显存，减少碎片浪费
- Sliding Window 截断过旧的历史 Token
```

部署时值得注意的不是快慢，而是显存预算：上下文越长、并发越高，越要在显存里精打细算。

与 Memory 的区别：

```text
Context
    = 应用发送给模型的消息和结构化数据

KV Cache
    = 推理引擎为这些 Token 计算出的 K / V 缓存

Memory
    = 应用主动保存，并在未来检索回 Context 的信息
```

KV Cache 优化重复计算；Context Engineering 决定发送哪些信息；Memory 解决跨任务复用哪些信息。
