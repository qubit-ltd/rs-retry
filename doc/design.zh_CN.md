# Qubit Retry 设计文档

[English](design.md) · [用户指南](user_guide.zh_CN.md) · [README](../README.zh_CN.md) · [API 文档](https://docs.rs/qubit-retry/0.27/qubit_retry/)

本文记录 **qubit-retry ^0.27** 的长期维护契约。公开 API 的使用方法见用户指南；内部实现变更应遵守这里的不变量。

## 范围与依赖方向

引擎分离配置验证、流程计量和执行机制。本轮不引入 worker 池、熔断器或异步执行器，也不引入父子取消树。
SSE 和自定义重连循环可以直接使用预算与退避，无须构造虚拟操作执行器。

```mermaid
flowchart TD
    subgraph executors [执行门面]
        F1[Retry]
        F2[AsyncRetry]
        F3[TokioRetry]
        F4[WorkerRetry]
    end
    SESS[RetrySession]
    F1 --> CFG[RetryConfig]
    F2 --> CFG
    F3 --> CFG
    F4 --> CFG
    SESS --> CFG
    CFG --> C[RetryFlowController]
    C --> S[RetryFlowState / RetryBudgetState]
    CFG --> P[RetryPolicy / BackoffState]
    CFG --> O[RetryRules / RetryObservers 控制回调]
    F1 --> R[RetryConfig::complete]
    F2 --> R
    F3 --> R
    F4 --> R
    SESS --> R
    R --> D[完成观察者与附加诊断]
    F1 --> W[计时器 / 阻塞等待 / worker 协议]
    F2 --> W
    F3 --> W
    F4 --> W
    SESS --> C
    SESS --> TC[会话 timer.clock]
    ES[外部调度器] -. "在同一时钟域等待 RetryAt" .-> TC
    ES -. "提供操作" .-> SESS
    B[独立 RetryBudget] --> S
```

- `RetryPolicy` 只负责校验次数、预算与退避，可通过 `serde` 序列化，并在多个
  `RetryConfig` 之间复用。
- `RetryConfig` 将策略与有序规则、观察者和 fallback 绑定到一种业务错误类型。
  它不含运行时资源；克隆时通过引用计数共享回调集合。
- `RetryConfigBuilder` 转发 `RetryPolicyBuilder` 的全部 API，允许在一条链上调用
  `.max_attempts(...)`、`.backoff(...)`、`.rule(...)`。仅当策略已预先构建
  （JSON、共享变量或 `retry_once_policy()` 等 helper）时才使用 `.policy(prebuilt)`。
- 执行门面（`Retry`、`AsyncRetry`、`TokioRetry`、`WorkerRetry`）接收 `&RetryConfig`，持有每次
  run 的运行时选项（timer、随机源、取消令牌、硬超时、worker 栈大小等），并将
  流程决策委托给控制器。
- 对外有四种 `run` 执行门面，另有一个由外部驱动的 `RetrySession`。各门面统一经
  `RetryConfig` 分派完成通知；`TokioRetry` 复用 `AsyncRetry` 流程，因此只分派一次；
  `RetrySession` 到达终态时也只分派一次。
- `policy`、`backoff`、`budget` 验证配置并计算是否允许继续，不调用业务回调，也不负责调度操作执行。
- `executor/internal/flow/retry_flow_controller.rs` 负责一次流程的决策及最后失败；状态快照和计划将准备与准入提交分开。
- 异步结果、worker 事件和 waker 类型保持私有。
- `AsyncRetry` 默认使用 `StdTimer` 和标准库 future 轮询；`TokioRetry` 复用相同
  流程但默认使用 `TokioTimer`。两者都接受注入的 `Arc<dyn Timer>`，支持确定性
  测试和自定义 timer 后端。
- `RetryConfig::complete` 是唯一完成通知入口，在执行器返回冻结结果后调用，不属于控制器，也不重新进入控制流程。
- `internal/retry_panic_from_payload.rs` 是已捕获载荷的唯一解码器，规则、控制/完成观察者、worker 和 reaper join 失败共同使用。

每次 run 都创建独立计量与退避状态。克隆 `RetryConfig`、规则集合或观察者集合只共享引用计数管理的回调对象，
不要求 `E: Clone`；每次运行中的可变状态保存在执行器上，不会随配置克隆而共享。

## 准入与计量协议

一次尝试经过准备与提交：

1. 验证当前时间，检查流程超时、取消和软预算，再通知 before-attempt 观察者；该通知不计操作次数。
2. 控制回调正常返回后刷新时间并检查取消；准备有效绝对截止时间，在准入前注册 timer。
3. worker 模式先在启动闸门后创建 worker 与 reaper，任一创建失败都不增加已准入次数。
4. 提交时重新检查准入条件，只增加一次 attempts，然后放行操作。`AsyncRetry::run_with_attempt`
   与 `TokioRetry::run_with_attempt` 共用此异步循环，并将提交后的 1 起始序号传给操作工厂；
   每次运行的序号重新从 1 开始。原有 `run` 入口通过忽略该序号适配到同一循环。
5. 完成后提交从准入到完成结算的已准入尝试耗时，再按终态清理活动状态。计量使用配置时钟，
   不是 CPU 时间；不含重试退避与控制回调。worker 模式还计入准入后的调度、TLS 析构、退出确认，
   以及终态快照前观察到的清理时间。失败时保留业务错误、超时或 panic，供后续决策使用。
6. 通知失败观察者，选择第一个明确规则，计算退避并检查预算；仅当前允许继续时通知调度观察者。
   回调结束及实际等待后，下一次准入还要复查。

异步退避延迟为零时，每次当前获准继续的重试都会先通过标准库 `Future` 和 waker
协作挂起一次。恢复后再检查取消；此时取消归因于 `Backoff`。这一步不请求墙上时钟等待，
也不保证固定等待时长、某个指定任务的优先级，或抢占阻塞中的 `poll`。Future 遵守标准
契约：返回 `Pending` 后，必须通过传入的 waker 安排唤醒，之后才能在再次 poll 时完成。

`RetrySession` 将这些边界交给外部调度器处理。它只读取 `timer.clock()`，不会注册
timer，也不会等待 timer。`record_result` 返回
`RetryAt(due)` 后，由调用方负责等待，并且必须使用会话 timer 对应的单调时钟域。
截止时间尚未到达时，`begin_attempt` 返回可恢复的
`Ok(RetrySessionAdmission::Waiting(due))`；它不会运行观察者、准入新尝试或重新计算退避。
每次检查先验证并刷新时钟，再以 `Backoff` 阶段检查取消，最后判断 `due` 是否已到。
到达截止时间后，才进入正常的尝试前回调与准入提交检查。取消或无效时钟会以对应的结构化终态结束会话。

只有提交成功才增加 `attempts`。`current_attempt` 是上下文覆盖字段，可以标识尚未准入的 before-attempt 回调，
或清理宽限期结束后仍活动的 worker，不能用它代替实际操作计数。
控制回调后的非活动取消会清除该覆盖字段，保留已提交次数、最后失败，以及适用的 next delay。

`operation_time_budget` 累计已准入操作耗时，`total_time_budget` 还包含单调流程时间、控制回调与退避。
两者是续试预算，不会撤销已准入操作的成功。独立 `RetryBudget` 将线性 token 绑定到唯一预算身份，
重叠操作和外来 token 都是错误。丢弃 token 会让该流程无法继续准入；快照不会为尚活动的操作伪造已完成耗时。
worker 的失败清理若在终态快照前观察到，会计入操作耗时；宽限截止时间使用标准 `Instant`，
耗时值仍使用配置的计时器时钟。结果冻结后残存 worker 消耗的时间不再追踪。失败尝试的退出等待可能耗尽预算、
阻止下一次尝试；已准入成功仍遵守软限制合同。

## 控制回调边界与优先级

四个正常控制返回边界为 BeforeAttempt、AttemptFailed、RuleDecision、RetryScheduled，统一调用刷新 helper：

1. 从配置时钟采样，验证并刷新计量。
2. 验证失败时以最后有效状态返回 `Infrastructure::Clock`。
3. 已取消时，用刚刷新的快照构造终态。
4. 否则继续本阶段的规则、超时或预算决策。

BeforeAttempt 回调后的取消归为 `BeforeAttempt`，其余三处归为 `Backoff`。
回调 panic 不走正常返回路径：`CallbackFailed` 保持主因，只尽力刷新时间，刷新失败不能替换主因或伪造耗时。
0.22 的顺序还意味着，规则正常返回 Abort 后若时钟无效，时钟错误优先于该 Abort 决策。

不同阶段有不同优先级，不建立跨阶段的单一全序：

| 观察位置 | 优先级 |
| --- | --- |
| 常规准入 | 时钟有效性 → 流程超时 → 取消 → 软预算 |
| 控制回调正常返回 | 时钟有效性 → 取消 → 本阶段决策 |
| 控制回调 panic | CallbackFailed，时间只尽力刷新 |
| sync 操作返回 Ok | 完成计量有效后返回成功，软预算/取消不撤销成功 |
| async 同一次 poll 多分支就绪 | 操作结果 → 取消 → timer；选中的 Err 进入失败处理 |
| worker 等待操作完成和退出 | 取消 → timer → 已收集结果且确认 join |
| 退避取消与等待结束同时就绪 | 取消 → 等待结束 |
| 有效单次/流程截止时间相等 | 归因到 Attempt |

sync 无法抢占闭包。async 使用 biased 轮询，无法抢占阻塞 poll 或同步回调。
流程超时可截短退避等待，但不限制完成回调和 worker 清理宽限期。

## 时钟与 timer 有效性

控制计量使用注入 timer 所关联的单调时钟，样本必须保持相同时间域和单调顺序。
timer 注册失败发生在尝试提交前；活动 timer 失败与非活动退避 timer 失败保留不同的上下文覆盖状态。
软耗时预算不要求构造可表示的绝对截止时间，硬超时准备则有这一要求。

手动时钟适合确定性验证操作、回调、准入和等待边界。worker 清理独立使用 `std::time::Instant`，
不受注入时钟停滞影响；但若当前 `Instant` 加上 grace 无法表示截止时间，清理会无界等待，
而不是应用有限超时。正常回调后的时间包含该回调耗时；完成观察者耗时不计入已经冻结的终态快照。

## worker 与 reaper 生命周期

`WorkerAttemptExecutor` 每次创建一个 worker 和一个分离的 reaper。worker 在准入成功前等待启动闸门。
reaper 独占 join handle，调用重试的线程不直接阻塞于 join。共享通道传递三类私有 `WorkerEvent`：

| 事件 | 含义 |
| --- | --- |
| Completed | 操作已返回或已捕获其 panic，TLS 析构可能仍在运行 |
| Joined | reaper 完成 join，包括 TLS 析构；join panic 可在没有 Completed 时提供失败 |
| Wake | 取消或 timer future 需要再次轮询 |

Completed 和 Joined 的到达顺序不固定，正常完成必须同时具备结果与退出证明。
waker 使用弱 sender，不能掩盖 worker/reaper sender 均已消失的情况。
协议未完整时通道断开是基础设施错误，不是成功退出证明。

取消、超时或活动 timer 失败后，先取消单次尝试令牌，再用真实单调时间观察退出。
无关事件不能重置可表示的截止时间；清理阶段的 join 标记本身可以证明退出。
截止时间可表示时，宽限期耗尽返回带 Cancellation、AttemptTimeout、FlowTimeout 或 TimerFailure 触发源的 `WorkerStillRunning`。
若当前标准 `Instant` 加上 grace 无法表示截止时间，清理将无界等待线程退出；`Duration::MAX` 属于这种情况，即使已触发取消或硬超时也适用，活动 timer 失败同样如此。
不承诺跨平台的最大有限宽限值。线程退出包括 TLS 析构。通道失败仍归为结构性失败。
旧 worker 可能存活时，同一流程绝不创建下一次尝试。不配合的操作或 TLS 析构可能让 worker/reaper 继续存活；未设置超时也未取消时，正常退出等待也可能没有上限。

## panic 隔离与完成结果所有权

只有 worker 捕获操作 panic。sync/async 的操作创建或轮询 panic 向外传播，绕过完成通知。
规则和控制观察者捕获各自 panic，形成终止性的 `CallbackFailed`，不再执行后续控制回调。
完成观察者则捕获附加诊断，继续按注册顺序执行，不能改变已冻结的成功或失败。

解码已捕获载荷时保留静态字符串、String 或 NonString 分类。释放非字符串载荷时有保护边界：
若析构再次 panic，原分类仍为 NonString，只遗忘二次载荷，防止递归析构。
这不保证任意业务结果/错误值析构、panic hook、进程 abort 或 TLS 析构双重 panic 的安全性。

`RetrySuccess::into_parts` 返回包含完成诊断的三元组；`RetryError::into_parts`
返回原因、最后一次失败、上下文和完成诊断四个元素。不存在有损的失败消费别名。
`into_value_discarding_diagnostics` 会同时丢弃上下文。`map_error` 只消费已保留的业务错误，
`FnOnce` 映射函数调用零次或一次，其他数据全部保留，不额外要求 Clone/Send/static。

四种 run 执行门面在 `run_inner` 返回后恰好经 `RetryConfig::complete` 分派一次；
`TokioRetry` 复用 `AsyncRetry` 流程，不会重复分派。`RetrySession` 到达终态时也只分派一次。
异步 run future 被丢弃、向外展开栈或进程 abort 时不保证通知；完成观察者失败不会再触发第二次完成事件。

## 退避数值与提示契约

基础策略、提示解析、抖动与最终 cap 是不同层次。均匀插值在样本为零/一时直接返回精确端点，
避开浮点 Duration 往返，其他合法样本结果约束到闭区间内。自定义随机源必须返回有限且在范围内的值，
NaN 等非法输入不属于公共恢复协议。指数增长采用饱和处理。

`maximum_delay` 仅指基础延迟。Full/bounded 抖动及优先/最小提示可能改变有效范围。
普通 hint 不对服务端值抖动，jittered hint 明确允许。`limit_delay` 最后执行，可能截短最小提示。
`BackoffStep` 保留来源标签、基础和有效延迟；服务端最短等待能否截短由领域适配层决定。
serde DTO 拒绝未知或无关字段，并区分 ratio 缺失与 null。

## 下游所有权边界

下列行为描述已于 2026-10-29 按当前下游源码核对；带日期的依赖列仍是历史快照。本次源码核对不代表本地 path 集成已通过。

| 消费者 | 终态转换与诊断 | 依赖事实（2026-10-28） | 验证状态 |
| --- | --- | --- |
| rs-http | 借用原错误投影领域 kind/message 和 HTTP 字段，将完整 RetryError 移入 source，保留原 HttpError/后端链及完成诊断 | manifest `0.26`（`tokio`）；lock `0.26.0`，crates.io registry | 只读核对 manifest/lock；本轮未重跑当前本地 path 集成 |
| rs-cas | 消费 `RetryError`，映射为 CAS 自有终态、上下文和 `CasAttemptFailure`；完成回调失败转换为 `CasDiagnostic`。`into_last_failure` 只返回保留的失败并丢弃其余元数据。 | manifest `0.26`；lock `0.26.0`，crates.io registry | 只读核对 manifest/lock；本轮未重跑当前本地 path 集成 |
| rs-event-bus | `PublishError::Retry` 与 `DeliveryError::Retry` 完整持有 `Box<RetryError<...>>`，包括终态上下文和完成诊断；这两个领域错误不提供旧描述中的 `Clone`/`Eq` 合同。 | manifest `^0.26`（`worker, async`）；lock `0.26.0`，crates.io registry | 只读核对 manifest/lock；本轮未重跑当前本地 path 集成 |
| rs-event-bus-redis | 与重试相关的行为主要通过 EventBus 消费端测试覆盖；本轮仅记录声明依赖事实 | manifest `0.26`；lock `0.26.0`，crates.io registry | 只读核对 manifest/lock；本轮未重跑当前本地 path 集成 |
| rs-http SSE | 独立组合 RetryBudget 和 BackoffState，执行领域 1ms 下限/服务端 cap，不转换完成观察者诊断 | 同上，使用 `rs-http` manifest/lock | 只读核对 manifest/lock；本轮未重跑当前本地 path 集成 |

2026-10-08 的依赖快照保留为历史记录：当时记载 `rs-http`、`rs-cas` 和 `rs-http` SSE
依赖 `0.25`，`rs-event-bus` 使用本地 `0.26` 集成。本轮 2026-10-28 的事实仅来自四仓
当前 manifest 与 lockfile 的只读核查；没有重跑当前本地 path 集成，因此不代表本地集成通过。

HTTP 的 method、URL、status、preview、`retry_after`、`log_redactor` 均保留，source 所有权不复制。EventBus 在领域层 Retry 变体中直接保留完整重试终态错误。
内置适配层成功路径当前不注册完成观察者，明确丢弃空诊断；未来增加注册入口必须在同次变更提供成功诊断出口。

## 验证契约

公开行为位于 root tests，仅私有协议测试保留 inline。测试模块按职责归位，纯注释镜像不代表覆盖。
优先使用手动时钟、poll 和通道构造确定性回归，验证优先级、payload Drop panic、区间端点、诊断所有权和 worker 退出证明。
不使用依赖调度运气的 sleep 或绝对耗时阈值替代正确性断言。

GitHub Actions 的 `validate-feature-matrix` 作业校验 `.infra/ci/cargo-matrix.json`；其中 Cargo 检查覆盖
no-default-features、serde-only、async-only、worker-only、tokio-only 和 all-features clippy。
`rust-ci` 作业覆盖严格 rustdoc、doctest 与 benchmark 编译。独立的 `verify-scripts` 作业运行校验器回归测试、
双语可执行示例和 worker feature gate。本地可显式运行
`python3 -B -m unittest scripts/check_doc_examples_tests.py scripts/check_worker_feature_gate_tests.py scripts/migrate_retry_config_api_tests.py`、
`python3 -B scripts/check_doc_examples.py --fetch` 和
`python3 -B scripts/check_worker_feature_gate.py --fetch`。Fetch 为每个临时消费者预备依赖后再离线运行，
消费者和共享 Cargo target 目录均位于仓库外。
文档代码块显式标注 feature，在引用当前 path 依赖的临时消费 crate 中运行，并保留原文件与行号定位。
benchmark 比较具有代表性的同步成功、重试、完成观察者和 worker 成本；性能测量独立于正确性测试。

覆盖率豁免必须有具体不可达插桩证据及独立行为测试，不通过 coverage cfg 改变生产路径。
执行 alignment 后检查 diff，再执行完整 CI 和必要 feature 检查。HTTP、CAS、EventBus 分别验收，核实锁文件依赖来源。
