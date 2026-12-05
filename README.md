# SegmentLex

SegmentLex 是一个小型、可嵌入、无第三方运行依赖的全文索引。它把文档写入不可变段，保存字段内词位、原文 UTF-8 偏移和字段长度；目录代负责原子发布、删除视图与固定快照；查询支持词项、字段、前缀、布尔和短语；BM25 只使用当前快照的活文档统计；合并按段字节、删除比例和层级选择输入，把活文档重写为单个新段并通过单次清单切换发布。

## 快速演示

```bash
cargo run -- demo /tmp/segmentlex-demo
cargo run -- query /tmp/segmentlex-demo 'body:"term positions" OR title:merge'
cargo run -- merge /tmp/segmentlex-demo
```

库入口是 `Catalog`、`IndexWriter`、`Snapshot::search` 和 `merge::Merger`。`Snapshot` 固定创建时的清单和 tombstone，后续删除不会改变旧快照。结果先按 BM25 降序、再按稳定文档键排序；高亮范围始终是原始字段 UTF-8 字节范围。

## 分层合并

`merge::MergePolicy` 按段字节、删除比例和层级决定一段是否参与合并，`Merger::plans`/`plan` 选择输入，`execute` 一次只发布一个完整结果，`compact` 反复规划直到没有层级可合并。

- **按字节**：`target_segment_bytes` 定义第 0 层目标大小；第 `L` 层达到 `target_segment_bytes << L` 即可晋升到下一层。单段已越过阈值时只改清单里的层号（`rewrite == false`），不重写文档。
- **按删除比例**：一段的已删除文档达到 `deletion_ratio` 时重写，去掉 tombstone；整段都被删除的输入直接退役，不产生空段。
- **按层级**：同一层有多个段时合并为一个输出；`max_inputs` 限制单次输入数。
- **单结果发布**：每次发布只把一份完整输出（或退役一组全删输入）装进清单，输入段从不原地修改。
- **逐层推进**：已发布的输出若越过下一层阈值，下一次规划会把它当作输入继续规划；尚未发布的暂存输出永不作为输入——规划只看已发布清单。
- **并发保留**：合并期间新提交的段和删除都保留，发布时基于当前清单而非计划时快照，只移出自己的输入。
- **中断与恢复**：任何 `FaultPoint` 中断后重开，只能看到完整旧代或完整新代。
- **旧快照与清扫**：旧快照继续读原文件；`collect_garbage` 在存在快照租约或进行中的段写入时拒绝运行，不删除仍被引用的段。

## 持久格式与故障边界

`segments/*.slx` 是带魔数的长度前缀二进制文件。v1 使用绝对位置，v2 使用首位置加差分位置；两者由同一生产读取器校验文档序、位置序和偏移数量。`examples/make_v1.rs` 是真实 v1 写入入口。清单先写不可变的 `manifests/manifest-*.txt`，再以原子替换更新 `CURRENT`：v2 清单额外记录每段的字节数与层级，v1 清单仍可读取并就地补全字节数。生产 API 的 `FaultPoint` 只暴露稳定的发布边界，便于验证段已落盘但清单未推进、以及清单推进后进程停止的恢复结果。

## 查询语法

- `rust`：所有字段的词项。
- `title:rust`：字段词项。
- `body:"term positions"`：字段内精确短语。
- `pre*`：有界词典前缀展开。
- `a AND b`、`a OR b`、`NOT a` 和括号。相邻主表达式等价于 `AND`。

输入文档的 key 和字段名不可为空，同批 key、同文档字段名必须唯一。当前基线有意不提供在线 schema 变更、同义词图、游标持久化和 Top-K 上界剪枝；这些是冻结源码上的独立扩展空间。

## 验证

```bash
cargo test --all-targets
cargo run --example make_v1 -- fixtures/legacy-v1.slx
cargo run -- demo /tmp/segmentlex-demo
```

