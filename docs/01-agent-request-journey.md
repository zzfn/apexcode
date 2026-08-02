# 一次 Agent 请求的完整旅程

> 系列第 1 篇 / 共 3 篇
>
> 本系列从"一次 Agent 请求"讲起，聊聊 Agent 的工作机制。[第 2 篇](02-agent-thinking-and-memory.md)讲模型如何决策与记忆，[第 3 篇](03-agent-extension-and-practice.md)讲 Skill、MCP、ACP、Hooks、多代理与日常实践。

## 本篇讲什么

- 给 Agent 一个任务后，后台到底发生了什么
- Agent Loop（代理循环）如何驱动整个执行过程
- 模型、工具、状态、策略、事件，各自负责什么

给 Claude Code、Codex、Copilot 或 Grok 一个任务：

```text
修复用户登录失败的 bug，定位原因、修改代码并运行测试验证。
```

用户看到的不是一次代码生成，而是一条连续的执行链：

```text
理解问题
    -> 搜索代码和日志
    -> 读取调用链
    -> 定位原因
    -> 修改文件
    -> 运行测试
    -> 读取失败信息
    -> 再次修改和验证
    -> 汇总结果
```

同样的结构也适用于资料研究、数据分析、内容生产和业务自动化。变化的是工具和权限，可以概括为：模型不断根据环境反馈做下一步决策。

## Agent Loop（代理循环）

上面的执行链在系统中就是一个 Agent Loop：

```text
接收任务
    -> 请求模型
    -> 检查模型是否要调用工具
    -> 执行工具
    -> 把结果写回上下文
    -> 再次请求模型
    -> 结束或继续
```

最小实现：

```text
messages = [system_message, user_task]

while true:
    response = model(messages, tools)
    messages.append(response)

    if response.tool_calls is empty:
        return response.text

    for call in response.tool_calls:
        approve_if_needed(call)
        result = dispatch(call)
        messages.append(tool_result(call.id, result))
```

Agent Loop 由这些部分组成：

```text
Model     生成下一步决策
Tools     读取或改变外部环境
State     保存消息、调用和结果
Policy    控制权限、审批和停止条件
Events    展示过程并记录执行轨迹
```

对应的运行流程：

```mermaid
flowchart TD
    U["用户输入任务"]
    M["Model 生成下一步决策"]
    Q{"需要调用工具？"}
    P["Policy 控制权限、审批和停止条件"]
    T["Tools 读取或改变外部环境"]
    S["State 保存消息、调用和结果"]
    E["Events 展示过程并记录执行轨迹"]
    Z["输出结果"]

    U --> M
    M --> Q
    Q -- 否 --> Z
    Q -- 是 --> P
    P --> T
    T --> S
    S --> E
    E --> M
```

## LLM API（模型接口）

Agent 每一轮都会调用 LLM API。先把两个角色说清楚：模型负责思考，主程序（运行 Agent 的应用，比如 Claude Code 的命令行程序，或你自己写的调用 LLM 的脚本）负责行动。下面以 OpenAI 系列的 Chat Completions 接口为例（新一代 Responses API 结构类似）。请求体里包含用户目标、历史消息、系统指令和工具定义：

```json
{
  "model": "gpt-4o",
  "messages": [
    {"role": "system", "content": "Inspect before editing and verify changes."},
    {"role": "user", "content": "Fix the login failure and run tests."}
  ],
  "tools": [
    {
      "type": "function",
      "function": {
        "name": "search",
        "description": "Search text in the workspace",
        "parameters": {
          "type": "object",
          "properties": {
            "pattern": {"type": "string"},
            "path": {"type": "string"}
          },
          "required": ["pattern"]
        }
      }
    }
  ],
  "tool_choice": "auto",
  "stream": true
}
```

模型可能返回普通文本，也可能返回结构化工具调用。OpenAI 把这套机制叫做 function calling，返回字段是 `tool_calls`，`role` 为 `assistant`：

```json
{
  "role": "assistant",
  "tool_calls": [
    {
      "id": "call_001",
      "type": "function",
      "function": {
        "name": "search",
        "arguments": "{\"pattern\":\"login\",\"path\":\".\"}"
      }
    }
  ]
}
```

流式模式下，响应内容不是一次性返回，而是一小段一小段推过来（每个片段叫 delta），文本和工具调用的参数都可能被拆散。主程序需要先把所有片段组装成完整消息，才能判断模型是输出文本还是调用工具，再决定下一步。

## Tool Use（工具调用）

模型不会直接读文件或执行命令，只负责提出结构化调用。主程序负责分发和执行：

```text
读取 tool_call.function.name
    -> 查找工具定义
    -> 解析 JSON 参数
    -> 校验参数和访问范围
    -> 检查风险和审批策略
    -> 执行工具
    -> 得到结果或错误
```

```text
function dispatch(call):
    tool = registry.find(call.function.name)
    if tool is null:
        return error("unknown tool")

    args = parse_json(call.function.arguments)
    validate(args, tool.schema)

    if tool.is_mutating:
        require_approval(call)

    return tool.execute(args)
```

搜索、读取、修改和测试可能分别对应不同工具：

```text
search(pattern, path)
read_file(path)
apply_patch(path, old_text, new_text)
execute(command)
```

工具结果必须使用原来的 `tool_call_id` 写回上下文：

```json
{
  "role": "tool",
  "tool_call_id": "call_001",
  "content": "src/auth/login.ts:18: function login(...)"
}
```

然后发起下一轮请求：

```text
messages = [
    system_message,
    user_message,
    assistant_tool_call,
    tool_result
]

next_response = model(messages, tools)
```

完整关系是：

```text
Model -> Tool -> Result -> Model -> Tool -> Result
```

## Human-in-the-loop（人工确认）

并非所有工具调用都自动执行。高风险动作会让 Agent Loop 挂起，等待人工确认后再继续：

```text
模型提出调用
    -> 主程序判断是否需要确认
    -> 挂起，等待人工批准 / 拒绝 / 修改参数
    -> 结果写回上下文
    -> 继续下一轮
```

```text
function dispatch(call):
    if tool.requires_approval(call.args):
        decision = wait_human(call)      # approve / reject / edit
        if decision.is_reject:
            return tool_result(call.id, "rejected by human")
        if decision.is_edit:
            call.args = decision.args
    return tool.execute(call.args)
```

典型触发场景：

```text
- 不可逆 / 高影响：删除数据、git push、发布上线、付款、给真实用户发消息
- 外部副作用：写生产环境、调用真实系统的写接口
- 成本敏感：长时间运行、token 消耗大、费用高的调用
- 权限 / 安全边界：执行 shell、读取敏感文件、超出工作区范围
- 低置信度 / 歧义：模型不确定或任务目标模糊
```

人工确认不是非黑即白，权限通常分几档：

- 只读模式：只能搜索和读取，不能修改任何东西
- 半自动模式：普通操作自动执行，只有高风险动作（删除、推送、发布）才停下来确认
- 全自动模式：按预设规则放行，比如把可信命令加入白名单后直接执行

档位由任务性质和信任程度决定。大致可以理解为：风险越高，确认越严格。

所以人工确认并不是打断 Agent，而是把模型提出的动作放进人的边界内：模型负责提出，人负责决定是否放行。

## 本篇小结

读到这里，整条链路就串起来了：

```text
任务 -> Agent Loop 反复运转
    -> 每轮调用 LLM API（模型接口）
    -> 模型提出 Tool Use（工具调用）
    -> 高风险动作由人工确认把关
    -> 结果写回上下文，进入下一轮
```

下一篇《Agent 是怎么"想"和"记"的》回答两个问题：模型如何根据结果改变下一步（ReAct、Planning），以及上下文和记忆如何组织（Prompt / Context / Harness、Memory）。
