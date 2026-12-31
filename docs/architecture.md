# Fulling 系统架构

[产品与技术设计](data-agent.md) · [交互与看板](design.md)

本文定义目标模块与实现约束，具体目录随交付阶段建立。所有自研应用代码使用 Rust。进程内允许引入受控的第三方 Rust 基础库，但模型理解、视觉、嵌入、重排统一使用第三方推理接口，不引入独立的第三方文档解析/OCR 服务、外部权限服务或本地推理进程。持久化只依赖 PostgreSQL 和对象存储。

V1 只交付 HTTP API，不交付 Web、CLI、MCP 或专用 SDK。运行时第三方基础服务仅 PostgreSQL 与 OSS，推理经模型网关访问获准供应商。匿名 GET `/api/v1/` 后按[发现协议](api-reference.md)获取规范和身份能力，执行与结果释放分别鉴权。看板仅作为 API 资源。

## 1. 进程和依赖方向

```mermaid
flowchart TB
    Caller["External Agent"] --> API["Rust API"]
    API --> Identity["Identity and policy"]
    Identity --> Agent["Agent planner"]
    Agent --> Plan["Typed plan validation"]
    Plan --> Engine["SQL and Rust execution"]
    API --> Jobs["PostgreSQL job queue"]
    Jobs --> Worker["Rust workers"]
    Worker --> Ingest["Model-driven ingestion"]
    Worker --> Plan
    Ingest --> Catalog["Semantic catalog and indexes"]
    Engine --> Catalog
    Ingest --> Gateway["Model gateway"]
    Agent --> Gateway
    Engine --> Gateway
    Gateway --> Models["Third-party inference"]
    Catalog --> PG[("PostgreSQL")]
    Ingest --> Objects[("Object storage")]
    Engine --> Objects
```

API 负责短事务、任务登记、任务状态轮询和交互预览。Worker 采用**双优先级队列（交互高优队列 vs 后台批量队列）与每租户并发上限**实现公平调度，防止单租户批量入库饿死其他租户的交互请求。API 和 Worker 都通过相同的权限库访问资源，网关再次验证外发策略。调用方只接收展示所需数据，不接触数据库凭据或模型密钥。

以下为 Cargo workspace 权威模块划分（[产品设计](data-agent.md#2-rust-模块边界) 与此保持一致）：

| Cargo 模块组 | 输入 | 输出与限制 |
| --- | --- | --- |
| core、resource、catalog | 基础类型、租户日历、资源引用与版本 | 受租户约束的资源树、类型、权限域与血缘 |
| identity、permission、audit | 已认证主体、动作、资源与权限域 | 规范化授权计划、决策 ID、分层策略版本 |
| storage、database | 授权计划及类型化请求 | 限定范围的对象流、托管表 RLS 事务与外部源连接器 |
| file_adapter、ingestion | 只读范围、表格映射规则与模型响应 | 可追溯知识单元、Rust 流式加载数据行与复核任务 |
| model_gateway | 指定能力、提示词版本与允许的内容 | 已验证响应、响应快照引用、精确模型版本与费用 |
| indexing、search | 发布代次或授权查询 | 可插拔向量/全文索引、编号短路、候选证据与排名解释 |
| agent、planner、expression | 意图、目录、费用配额及历史上下文 | 可检查的操作图、费用预估与缺失参数 |
| executor、dataset、lineage | 已验证计划与授权范围 | 结果批次、派生表、CAS 写回快照及来源映射 |
| dashboard、workflow | 视图定义、类型化补丁、调度与触发条件 | 可重放运行记录、按权限展示结果 |

Crate 依赖严格遵循单向分层 DAG，底层类型与权限引擎不反向依赖执行层或模型层：

```mermaid
flowchart BT
    Core["core · resource · catalog"]
    Perm["identity · permission · audit"] --> Core
    Store["storage · database"] --> Perm
    Ingest["file_adapter · ingestion"] --> Store
    Gateway["model_gateway"] --> Perm
    Ingest --> Gateway
    Search["indexing · search"] --> Store
    Search --> Gateway
    Planner["agent · planner · expression"] --> Perm
    Planner --> Search
    Planner --> Gateway
    Exec["executor · dataset · lineage"] --> Store
    Exec --> Gateway
    Exec --> Planner
    App["dashboard · workflow · api · worker"] --> Exec
    App --> Ingest
```

建议采用 Tokio、Axum、SQLx、Serde、Reqwest、rust_decimal。进程内允许引入受控的第三方 Rust 基础库（网络、编码、ZIP/XML 容器解码、电子表格原始值读取、PDF 页面切片与图像栅格化、中文分词/BM25 等），但文档语义结构与实体关系仍由统一模型协议决定。**禁止引入独立的第三方文档解析/OCR 服务、外部权限决策服务或本地推理进程。**

## 2. 数据模型

```mermaid
erDiagram
    TENANT ||--o{ SECURITY_DOMAIN : defines
    TENANT ||--o{ RESOURCE : owns
    SECURITY_DOMAIN ||--o{ RESOURCE : classifies
    RESOURCE ||--o{ RESOURCE_VERSION : versions
    RESOURCE_VERSION ||--o{ KNOWLEDGE_UNIT : contains
    KNOWLEDGE_UNIT ||--o{ SOURCE_SPAN : cites
    INDEX_GENERATION ||--o{ EMBEDDING : partitions
    KNOWLEDGE_UNIT ||--o{ EMBEDDING : represents
    KNOWLEDGE_UNIT ||--o{ MENTION : references
    ENTITY ||--o{ MENTION : identifies
    RESOURCE_VERSION ||--o{ REVIEW_TASK : triggers
    REVIEW_TASK ||--o{ MANUAL_OVERRIDE : resolves
    PRINCIPAL ||--o{ POLICY : receives
    RESOURCE ||--o{ POLICY : protects
    RUN ||--o{ LINEAGE_EDGE : records
    RESOURCE_VERSION ||--o{ LINEAGE_EDGE : supplies
```

所有租户数据都以 tenant_id 作为复合键的一部分，外键也必须包含它。金额与高精度数值统一采用 PostgreSQL `NUMERIC` 与 Rust `rust_decimal`，按币种小数位与显式舍入规则（如 Half-up）存储与聚合。以下列名描述关键约束，省略通用的时间、租户和审计字段。

| 表 | 关键字段与不变量 |
| --- | --- |
| security_domains | id、name、classification_level、allowed_providers。权限域一等对象，用于派生数据 $O(1)$ 权限传播 |
| calendar_configs | tenant_id、fiscal_start_month、timezone、calendar_kind。定义租户财年与自然日边界 |
| resources | id、kind、parent_id、domain_id、owner_id、active_version、deleted_at。目录移动先检查环和继承权限变化 |
| resource_versions | resource_id、version、object_key、hash、status。内容不可原位覆盖 |
| external_sources | id、connector_kind、secret_ref、sync_mode、watermark、last_synced_at。显式区分托管表与外部库 |
| knowledge_units | version_id、unit_id、parent_id、kind、raw_ref、context、domain_id。父节点属于同版本 |
| source_spans | unit_id、locator、quote_hash。坐标或行键可回到特定版本 |
| index_generations | id、representation、model_revision、dimension、physical_table、state。路由向量物理分表 |
| embeddings（按代次/维度分表） | unit_id、generation_id、domain_id、vector。不同模型与维度独立物理表，旧代次直接 `DROP TABLE` 零 VACUUM 回收 |
| entities、mentions、relations | 规范实体、候选别名、来源、起止时间、复核状态。合并保留历史引用 |
| review_tasks、manual_overrides | resource_version、target_ref、quote_hash、override_value、approved_by、reason、carryover_policy。持久化人工复核决策 |
| metrics | expression、grain、unit、time_field、dimensions、visibility_mode、min_group_size、approved_by、revision |
| policies、memberships | principal、action、resource、effect、predicate、columns、validity、scope_revision。配合租户撤权纪元实现精确失效 |
| plans、runs、lineage_edges | 计划版本、执行主体、来源快照、依赖 domain 集合、参数、输出版本、依赖字段和决策记录 |
| writeback_audit_snapshots | run_id、target_table、row_key、before_image、after_image、cas_hash。支持写回冲突校验与补偿回滚 |
| jobs | unique_key、queue_tier、tenant_id、state、attempt、lease_until、checkpoint、last_error。双优先级队列与每租户并发上限 |

### 托管表与外部数据源边界

系统严格区分**托管表（Managed Tables）**与**外部数据源（External Sources）**：
- **托管表**位于 Fulling 控制的 PostgreSQL 中，具备完整版本快照、RLS 第二层防线与单库 SQL 下推 Join。
- **外部数据源**（企业现有 PostgreSQL 等）通过 `external_sources` 受控接入，连接密钥只存受保护引用。**一期默认采用按变更水位同步至托管层**，以统一享受 RLS、快照重放与单库 Join；仅在明确配置联邦直连模式时才向外部库下推已编译的授权谓词，此时不假定外部库启用 RLS，跨源 Join 由 Rust Worker 在授权边界和扫描预算内分批执行，并在不支持历史快照时明确标注不可重现限制。

对象存储键由服务端生成，下载时通过资源 ID 重新授权。

## 3. 权限判定算法

策略以主体、动作、资源、范围、效果五元组表达。角色负责常用授权集合，部门和时间属于属性条件，所有者和项目成员属于关系条件。可参考 Zanzibar、OpenFGA 与 Cedar 的概念，策略解释、图遍历、缓存和执行约束全部由 Rust 自研。

```json
{
  "principal": {"group": "east_sales"},
  "resource": "customers",
  "action": "write",
  "effect": "allow",
  "scope": {
    "all": [
      {"eq": ["row.region", "华东"]},
      {"eq": ["row.owner_id", "subject.id"]}
    ],
    "columns": ["follow_up_status"]
  }
}
```

1. 认证服务建立租户与主体上下文。展开有效用户组及显式继承边，遇到环、条件缺失或超限时拒绝受影响的请求。
2. 按资源路径和动作查找有效策略。对每个请求列，合并允许访问该列的行条件，再排除拒绝规则。缺省拒绝，未知值不能产生授权。
3. 将调用者、Agent 及调度身份的可见集合相交。读、写、管理分别计算。管理只允许委派可转授的范围。无法证明子范围合法时拒绝委派。
4. 生成绑定主体、租户、资源版本、受影响主体/资源策略版本、租户撤权纪元、截止时间与**规范化 AST 哈希（`scope_hash`）**的 `ResolvedScope`。服务端内部传递，不能接受客户端或模型声称已授权的范围。同一权限组用户若计算得到相同的只读 `scope_hash`，可安全复用共享查询与看板缓存。
5. 连接前约束各输入，检查投影、筛选、分组、HAVING、排序、聚合及关联字段。若某列仅在部分行可见，严格查询取所有必需列对应范围的交集。对于“仅可见汇总指标、不可见明细列”的业务需求，须通过语义目录中显式授权的**受控聚合指标（`visibility_mode = controlled_aggregate`）**提供，执行器强制附加最小分组基数阈值（`min_group_size`）防止通过小样本分组反推明细。当右表因无权限不可见导致关联失败或跨区歧义时，统一按未匹配/策略跳过处理，不得区分“不存在”与“无权限”。
6. 派生数据集与跨文档摘要在生成时记录所依赖的 `security_domains` 集合与行条件合取；后续读取时仅需验证调用者对目标域集合具备完整权限即可实现 $O(1)$ 级判定，避免逐条遍历海量源文档血缘。
7. 更新检查变更字段及前后行，插入检查新行，删除检查原行和删除限制。提交前复核策略、租户撤权纪元与目标行旧值（CAS），冲突则中止。
8. 管理共享链接、导出及模型外发还受附加限制。未解析完成的混合密级文档默认按最高密级阻止外发至低合规供应商。跨域数据不能因缓存、摘要、自动化或管理员角色扩大可见范围。

**交叉授权回归用例**。甲可读华东客户名称和华南客户金额。查询华东金额必须拒绝，同时查询两列也不能拼出任意地区的完整行。若乙通过共享看板只获得定义的读取权，乙看不到甲运行时的数据和缓存；仅当丙与甲具有完全一致的规范化 `scope_hash` 且策略版本未过期时，才允许复用同一只读缓存快照。

### 数据库防线与撤权

托管表运行角色为非表所有者、无超级用户与 `BYPASSRLS` 权限。应用在每次事务开始时必须通过 **`SET LOCAL app.tenant_id = ...`** 设置事务级租户上下文（严禁使用会话级 `SET`，防止在 `sqlx` 连接池或 PgBouncer 事务池中跨请求串用）。未设置时 `nullif(..., '')` 返回 `NULL`，比较结果为假（fail-closed），须纳入自动化隔离测试。同时在压测中单独验证 RLS 谓词与 `pgvector` HNSW 索引的查询计划交互。

```sql
ALTER TABLE knowledge_units ENABLE ROW LEVEL SECURITY;
ALTER TABLE knowledge_units FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_boundary ON knowledge_units
USING (tenant_id = nullif(current_setting('app.tenant_id', true), '')::uuid)
WITH CHECK (tenant_id = nullif(current_setting('app.tenant_id', true), '')::uuid);
```

租户上下文不充当身份凭据。连接归还前结束事务。禁止模型执行任意 SQL。策略更新采用**分层版本失效**：常规策略修改仅递增受影响主体或资源的 `scope_revision`（避免无关权限变动引发全租户缓存雪崩）；紧急撤权同步递增租户级 `revocation_epoch`，与策略变更同事务提交。每次发放结果、下一批流式输出或重试外发前读取可信代次；过期计划重新授权。已交付的文件或已发往供应商的数据无法靠撤权收回，因此外发前必须验证保留、地域和可发送范围。

## 4. 从自然语言到可重放计划

```mermaid
sequenceDiagram
    actor U as User
    participant A as Agent
    participant P as Policy
    participant E as Executor
    participant D as Data
    U->>A: Describe the result
    A->>P: Resolve visible catalog
    P-->>A: Allowed metadata
    A->>E: Propose typed plan
    E->>P: Check every source, column and action
    P-->>E: Scoped predicates and revision
    E->>D: Run bounded operations
    D-->>E: Rows and evidence
    E->>P: Recheck before release
    E-->>U: Result and coverage
```

模型提出意图、参数和逻辑操作图。防间接提示词注入坚持**数据平面与控制平面隔离**：检索与解析得到的文档文本只能作为数据引用，模型无权提交脚本或隐式触发写操作，只能引用已授权目录 ID 与字面量。Rust 编译器逐节点推导字段类型、可空性、主键、粒度、单位、权限域、数据范围和来源，并通过 **Cost Estimator（费用预估器）** 根据租户月配额、单任务预算与单查询预算预估模型调用和扫描开销，超阈值需用户确认。拒绝循环依赖、未知字段、单位不兼容、超预算扫描和未声明的多对多关联。表名及列名来自目录 ID，值由驱动绑定。

| 执行位置 | 算子 | 校验重点 |
| --- | --- | --- |
| 托管 PostgreSQL | Scan、Filter、Select、Join、GroupBy、Aggregate、Sort | 先限权，过滤下推，金额用 `NUMERIC` 定点数 |
| Rust Worker | TableStreamLoad、Union、Deduplicate、Transform、Pivot、FederatedJoin、Export、Materialize | 规则化大表全量流式加载、分批背压、检查点、冲突键与 CAS 写回 |
| 模型网关 | InferSchema、Extract、Classify、Summarize、Enrich | 允许的内容、结构校验、未覆盖项、费用预估与响应快照留存 |

优化器只移动语义等价的操作。例如先限定合同季度，再调用模型处理符合条件的附件。不可把授权过滤推迟到重排之后。每次写入先产生差异预览，记录确认的计划摘要和行级旧值哈希；提交时执行行级 CAS（`WHERE key = $1 AND old_cols = $2`）并把变更前镜像写入 `writeback_audit_snapshots`，支持并发冲突拦截与业务级补偿回滚 Patch。

### 任务恢复、公平调度与重放语义

- 以 PostgreSQL 短事务领取有期限的任务租约，并拆分**交互高优队列**（预览、小文件上传）与**后台批量队列**（大批量入库、重索引、定时刷新），叠加**每租户并发上限**防止大租户占满 Worker。长任务通过心跳续租，失去租约的 Worker 不可发布结果。网络调用在事务外执行。
- 区分**确定性重放**与**重新推理**：网关将第三方模型的精确快照标识（`provider_model_snapshot`）、提示词版本与原始响应快照存入对象存储。确定性重放直接复用已存响应，重跑 Rust 校验与 SQL 计算以保证字节级一致；需要更新模型或提示词时走重新推理，生成新版本并输出与旧版本的 Diff。
- 每步记录输入版本、幂等键、输出引用与覆盖范围。超时后先检查已完成的副作用。供应商不支持幂等时记录不确定调用，避免盲目重复计费。
- 对象先写临时不可变键，校验哈希后在 PostgreSQL 切换可见指针。发布失败留下的孤立对象按保留期清理。
- 关系数据先进行一致性全量读取，再按变更水位增量同步。水位缺口触发重新对账。删除事件先屏蔽可见性，再清理索引、缓存与下游依赖。
- 模型升级构建独立 `index_generations` 物理表。影子查询比较指标后切换指针，旧代次表直接 `DROP TABLE` 零 `VACUUM` 成本回收。回退保留最新权限代次，不回退撤权事件。

## 5. 容量与评测

假设每份文档 50 个单元，每个单元 4 个向量，每向量 1024 维、每维 2 字节。原始容量为文档数 × 409600 字节，采用十进制单位。以下是估算，不含索引、行开销、原文、日志、备份及副本。

| 文档 | 单元 | 向量 | 原始向量容量 |
| ---: | ---: | ---: | ---: |
| 1 万 | 50 万 | 200 万 | 4.096 GB |
| 10 万 | 500 万 | 2000 万 | 40.96 GB |
| 100 万 | 5000 万 | 2 亿 | 409.6 GB |
| 1000 万 | 5 亿 | 20 亿 | 4.096 TB |

PostgreSQL `pgvector` HNSW 索引内存占用通常为原始向量的 1.5 至 2 倍，单库实用上限建议控制在千万级向量内（需结合 `halfvec` / 二值量化实测内存与召回权衡）。初期中文全文检索以 PostgreSQL 生态的 **`pg_search`（ParadeDB / Rust Tantivy BM25）** 或 **`pg_bigm`（2-gram）/`zhparser`** 配合规范化字段 B-tree 为基线（原生 `tsvector` 不支持中文分词，`pg_trgm` 对中文双字词召回不足）。`indexing/search` 层抽象独立的 `VectorIndex` Trait，小权限集合先过滤后精确计算，共享近似索引过滤后候选不足时评估迭代扫描、分区与精确回退；超过单库容量的大租户按数据量或权限域独立分库，或通过同一 Trait 演进至分片向量引擎。不要按用户复制全部向量，重点监控最大租户与高选择性过滤下的尾延迟。

| 发布评估 | 试点目标或检查方式 |
| --- | --- |
| 权限 | 跨租户、列越权、撤权后访问、RLS 上下文泄漏、未知条件放行均为 0 |
| 语义 | Recall@20 初始目标 95%，同时报告 nDCG@10 及语言分组 |
| 精确 | 编号 Hit@1 和引用定位准确率初始目标各 99% |
| 计算 | 固定定点数金额、日期边界和关联基数回归集精确通过，缺失项不得静默忽略 |
| 延迟 | 混合检索 P95 试点目标 1 秒以内（口径：含缓存未命中的 Query Embedding 与 20–40 条重排，不含答案生成；精确编号短路与关键词目标 200 毫秒以内） |
| 成本 | 每千页入库、每千次查询、重索引和每租户存储分别计量，并验证高费用任务预估拦截 |

按真实语料构建授权后的相关性标注。固定硬件、并发、缓存状态与供应商区域，分别记录纯全文、纯向量、混合、增加问题表示、增加重排的结果。权限选择率按 0.1%、1%、10%、100% 分桶。报告样本数和失败率，所有目标须经实测再作为服务承诺。
