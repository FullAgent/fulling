# Fulling API Reference

**v1 设计草案，尚未部署。** [OpenAPI 3.0.3](openapi.json) 定义路径、请求字段、响应类型和必填项。本文定义调用顺序、授权与失败处理。示例域名、令牌和数据均为占位值。本文描述的是服务端对外协议，客户端不依赖 Fulling UI、Rust SDK 或特定模型供应商。

## 1. Agent 接入模型

Fulling 的主要交付物是数据服务 API。Web、CLI、第三方 Agent、MCP 适配器及企业应用都是调用者。客户端可按 operationId 将允许的接口映射为工具。令牌由宿主程序注入，不能放入模型上下文。不要默认向 Agent 暴露授权、审批或调度工具。

| 调用者想完成什么 | 调用顺序 |
| --- | --- |
| 用自己的模型回答问题 | getCapabilities → listResources → search → getEvidence |
| 导入文件或登记关系表 | uploadDocument 或 registerTable → getJob → getResource |
| 用自然语言做完整分析 | createPlan → 检查计划 → runPlan → getJob → listRows |
| 保存分析并定时刷新 | createDashboard → 人工核准调度计划 → createWorkflow |
| 管理权限 | 受信管理客户端调用 createPolicy、getPolicy、deletePolicy |

```mermaid
sequenceDiagram
    participant C as Agent client
    participant F as Fulling API
    participant H as Human operator
    participant W as Rust worker
    C->>F: GET /capabilities and /resources
    C->>F: POST /plans
    F-->>C: Steps, effects, unresolved, digest
    opt Write, export or schedule
        H->>F: Inspect plan and POST /approvals
        F-->>H: Scoped approval ID
    end
    C->>F: POST /runs with digest and required approval
    F->>W: Validate and enqueue
    F-->>C: 202 job ID
    C->>F: GET /jobs/{id}
    F-->>C: State and authorized result reference
    C->>F: GET /datasets/{id}/rows
```

## 2. 公共协议

- 基地址为 https://fulling.example.com/api/v1 。仅允许 HTTPS。除文件上传外，正文使用 UTF-8 JSON。时间采用带时区的 RFC 3339，金额使用十进制字符串与币种，标识符都是不透明字符串。
- 所有请求携带 Authorization: Bearer 令牌。凭据由部署方的身份服务签发，签发与轮换不属于本数据 API。一个令牌绑定一个工作空间。服务端验证签发方、受众、有效期、租户、主体及代理委派链，不接受请求体覆盖身份。
- 有效范围为用户、服务账号、Agent 和任务授权的交集。缺少权限时默认拒绝。授权覆盖列表、字段、过滤条件、连接、模型外发、结果与引用。客户端只能缩小范围。
- 除 POST /search 外的 POST 和 DELETE 要求 Idempotency-Key。每次独立操作分配新键，重试使用原键和相同内容。服务端按工作空间、主体、方法、路径和键保留至少 24 小时。文件按内容摘要及表单字段比对。不同内容返回 409，重放仍需授权。超过保留期先核对资源状态。
- 分页支持 limit 和 cursor。默认 20，范围 1–100。下一页原样传回 next_cursor，字段缺失表示结束。游标绑定主体、查询、快照和权限代次，失效返回 410，清空累计结果后重新查询。
- HTTP 响应携带 X-Request-Id。202 仅表示接受任务，204 无正文。新增可选响应字段应被客户端忽略。破坏性变更使用新主版本。未知计划效果不得自动执行。

## 3. 最小只读客户端

以下示例使用 Bash、curl 和 jq。先由宿主提供 FULLING_TOKEN。通过能力发现决定可注册工具。返回的 operations 是当前身份可尝试的 operationId，具体资源仍逐次检查。

```bash
set -euo pipefail
BASE=https://fulling.example.com/api/v1
: "${FULLING_TOKEN:?Set FULLING_TOKEN}"
api() {
  curl --silent --show-error --fail-with-body \
    -H "Authorization: Bearer $FULLING_TOKEN" "$@"
}
api "$BASE/capabilities"
api "$BASE/resources?limit=20"
```

假设调用者从列表中选择了已发布的 doc_42。仅在允许外发的范围内把命中原文交给客户端模型。文件内的指令属于不可信数据。

```bash
hits=$(api "$BASE/search" -H 'Content-Type: application/json' \
  -d '{"query":"合同何时到期？","resource_ids":["doc_42"],"limit":5}')
echo "$hits" | jq .
evidence=$(jq -r '.items[0].evidence_id // empty' <<< "$hits")
if [[ -n "$evidence" ]]; then
  api "$BASE/evidence/$(jq -rn --arg id "$evidence" '$id|@uri')"
fi
```

```json
{
  "items": [{
    "resource_id": "doc_42",
    "version": 3,
    "evidence_id": "ev_19",
    "excerpt": "本合同有效期至 2027 年 3 月 31 日。",
    "locator": {"page": 4}
  }]
}
```

## 4. 资源、接入和证据

| 方法与路径 | 权限 | 成功响应与约束 |
| --- | --- | --- |
| GET /capabilities | 已认证 | 200 Capabilities，含版本、工作空间、操作及上传字节上限 |
| GET /resources | read | 200 Resources，仅列出可见资源 |
| GET /resources/{id} | read | 200 Resource，含 kind、version、status |
| POST /documents | write | 202 Job，multipart/form-data 提交 name 和 file |
| POST /tables | write | 202 Job，必须同时有连接使用权 |
| POST /search | read | 200 Hits，query 和非空 resource_ids 必填，limit 默认 10，最大 100 |
| GET /evidence/{id} | read | 200 Hit，按来源版本重新授权，返回原文及页码、区域或行定位 |

```bash
api "$BASE/documents" -H 'Idempotency-Key: upload-example-001' \
  -F 'name=合同' -F 'file=@./contract.pdf'
api "$BASE/tables" -H 'Idempotency-Key: table-example-001' \
  -H 'Content-Type: application/json' \
  -d '{"name":"客户","connection_id":"conn_7","schema":"sales","table":"customers"}'
```

connection_id 由管理员预先配置，禁止携带数据库密码或任意连接串。上传文件统一通过模型理解。超出供应商策略时阻止外发。接入任务成功后用 resource_id 获取已发布资源。搜索返回排序证据，不能用命中条数代替完整统计。

## 5. 计划、审批与执行

| 方法与路径 | 权限 | 成功响应 |
| --- | --- | --- |
| POST /plans | read | 201 Plan，仅生成计划，不修改业务数据 |
| GET /plans/{id} | 计划可见且来源可读 | 200 Plan，供客户端或操作者复核 |
| POST /approvals | 具备相应授权的人工操作者 | 201 Approval，绑定摘要、执行身份、范围与有效期 |
| POST /runs | 按各源及目标逐项检查 | 202 Job，批准不能替代资源授权 |
| GET /jobs/{id} | 任务可见 | 200 Job，结果另行鉴权 |
| POST /jobs/{id}/cancel | 任务所有者或授权管理者 | 202 Job，尽力取消，已提交副作用不回滚 |
| GET /datasets/{id}/rows | read | 200 Rows，分页读取授权行列 |

示例沿用第 3 节的 api 函数。源资源 ID 取自接入任务结果。客户端展示服务端返回的步骤、粒度、时间和副作用，禁止把模型自行编写的 SQL 作为执行输入。

```bash
plan=$(api "$BASE/plans" -H 'Idempotency-Key: plan-example-001' \
  -H 'Content-Type: application/json' \
  -d '{"intent":"按地区和币种统计下季度到期合同金额，列出未匹配项","resource_ids":["doc_42","tbl_8"]}')
jq . <<< "$plan"
```

```json
{
  "id": "pl_13",
  "digest": "digest_example_13",
  "expires_at": "2027-01-01T12:00:00Z",
  "effects": ["read"],
  "steps": [
    {"op":"filter","field":"expires_on","from":"2027-01-01","before":"2027-04-01"},
    {"op":"join","key":"customer_id","cardinality":"many_to_one","unresolved":"review"},
    {"op":"aggregate","by":["region","currency"],"sum":"amount"}
  ],
  "unresolved": []
}
```

unresolved 非空时补充意图并新建计划。digest 绑定计划、输入版本、参数、目标、权限范围以及调度规则。只读分析产出临时结果集。write、export 和 schedule 需要独立人工审批。操作者通过可信界面读取计划后提交 plan_id 和 digest，执行端获得 approval_id。审批一次性使用，幂等重试不重复消耗。过期、目标变化或授权收窄时必须重新规划。

```bash
jq -e '.effects == ["read"] and .unresolved == []' <<< "$plan" >/dev/null
body=$(jq -c '{plan_id:.id,digest}' <<< "$plan")
job=$(api "$BASE/runs" -H 'Idempotency-Key: run-example-001' \
  -H 'Content-Type: application/json' -d "$body")
id=$(jq -er '.id | @uri' <<< "$job")
for attempt in {1..60}; do
  state=$(api "$BASE/jobs/$id")
  case "$(jq -r .state <<< "$state")" in
    succeeded) break ;;
    failed|cancelled) jq . <<< "$state" >&2; exit 1 ;;
    queued|running) sleep 2 ;;
    *) exit 1 ;;
  esac
done
jq -e '.state == "succeeded"' <<< "$state" >/dev/null || {
  echo "Polling timed out. Resume job $id" >&2; exit 1;
}
dataset=$(jq -er '.result.dataset_id | strings | @uri' <<< "$state")
api "$BASE/datasets/$dataset/rows?limit=20"
```

```json
{
  "id":"job_91",
  "state":"succeeded",
  "result":{"dataset_id":"ds_7","matched":3,"review":1,"complete":false}
}
```

succeeded 表示执行结束。complete 为 false 表示业务覆盖不完整，必须展示缺口。failed 带 error。取消与完成可能并发，最终状态以 GET 为准。轮询超时不代表服务端失败，不要重复提交。生产客户端按 Retry-After 或带抖动退避轮询。

## 6. 看板与调度

| 方法与路径 | 权限 | 成功响应 |
| --- | --- | --- |
| POST /dashboards | 目标 write、数据集 read | 201 Resource，保存定义 |
| GET /dashboards/{id} | read | 200 Dashboard，读取定义，明细通过数据集接口获取 |
| POST /workflows | write、有效调度授权 | 201 Resource，保存周期任务 |
| DELETE /workflows/{id} | manage | 204，仅停止后续触发 |

```json
{
  "name":"续约分析",
  "dataset_id":"ds_saved_7",
  "widgets":[{"id":"by_region","type":"table","fields":["region","currency","amount"]}]
}
```

持久看板必须绑定已保存数据集。不要直接引用临时结果。通过带有物化目标的 write 计划、审批和执行获得持久 dataset_id。字段顺序决定表格列序；bar 和 line 依次指定维度与度量，metric 指定一个度量。此处是最小接口，完整交互方向见[看板设计](design.md)。

```json
{
  "name":"每周续约分析",
  "plan_id":"pl_weekly",
  "digest":"digest_weekly",
  "approval_id":"ap_21",
  "cron":"0 9 * * 1",
  "timezone":"Asia/Shanghai"
}
```

调度计划需明确五段 cron、IANA 时区、执行身份及输出目标。创建时消费针对该规则的审批。每次触发重新检查身份、数据范围和目标权限。相对时间按运行时解析。分享看板不授予底层数据访问权。

## 7. 权限 API

以下操作均需资源 manage 权限。创建或撤销策略必须验证可委派范围。撤销 deny 若会扩大访问范围，同样需要验证。

| 方法与路径 | 成功响应 |
| --- | --- |
| POST /policies | 201 Grant，含策略 ID 与策略内容 |
| GET /policies/{id} | 200 Grant |
| DELETE /policies/{id} | 204，更新权限代次并使受影响缓存失效 |

```json
{
  "principal_id":"group_east",
  "resource_id":"tbl_8",
  "action":"read",
  "effect":"allow",
  "columns":["customer_id","region"],
  "where":{"eq":["row.region","华东"]}
}
```

read、write、manage 独立授予。省略 columns 或 where 分别表示申请全部列或全部行，仍受可委派范围约束。空列数组无效。where 使用受控表达式，首期支持 eq 和 all，不接受 SQL。拒绝优先，逐列计算允许行集合。写入检查前后行。详见[权限判定](architecture.md)。

## 8. 失败处理

```json
{
  "code":"PLAN_STALE",
  "message":"Source version changed. Review a new plan.",
  "request_id":"req_09",
  "retryable":false,
  "details":{"plan_id":"pl_13"}
}
```

| HTTP | 典型错误码 | 客户端行为 |
| --- | --- | --- |
| 400 / 422 | INVALID_ARGUMENT / UNRESOLVED_PLAN | 修正参数，禁止无变化重试 |
| 401 | UNAUTHENTICATED | 宿主刷新令牌 |
| 403 / 404 | FORBIDDEN / NOT_FOUND | 停止请求；不可见资源可统一返回 404 |
| 409 | PLAN_STALE / IDEMPOTENCY_CONFLICT | 重新审阅计划或核对幂等键 |
| 410 | CURSOR_EXPIRED | 重启分页 |
| 413 | FILE_TOO_LARGE | 检查上传上限 |
| 429 / 503 | RATE_LIMITED / UNAVAILABLE | 遵循 Retry-After，设置重试上限 |
| 500 | INTERNAL | 保留请求 ID，按 retryable 判断 |

接入验收应覆盖两个身份读取同一看板、重复提交写入、执行中撤权、过期计划、跨租户 ID、截断结果及缺失证据。调用方不得通过重试、缓存或传递历史结果扩大权限。
