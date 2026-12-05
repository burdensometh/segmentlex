# SegmentLex

SegmentLex 是一个小型、可嵌入、无第三方运行依赖的全文索引。它把文档写入不可变段，保存字段内词位、原文 UTF-8 偏移和字段长度；目录代负责原子发布、删除视图与固定快照；查询支持词项、字段、前缀、布尔和短语；BM25 只使用当前快照的活文档统计；合并把活文档重写为新段并通过单次清单切换发布。

## 快速演示

```bash
cargo run -- demo /tmp/segmentlex-demo
cargo run -- query /tmp/segmentlex-demo 'body:"term positions" OR title:merge'
cargo run -- merge /tmp/segmentlex-demo
```

库入口是 `Catalog`、`IndexWriter`、`Snapshot::search` 和 `merge::Merger`。`Snapshot` 固定创建时的清单和 tombstone，后续删除不会改变旧快照。结果先按 BM25 降序、再按稳定文档键排序；高亮范围始终是原始字段 UTF-8 字节范围。

## 持久格式与故障边界

`segments/*.slx` 是带魔数的长度前缀二进制文件。v1 使用绝对位置，v2 使用首位置加差分位置；两者由同一生产读取器校验文档序、位置序和偏移数量。`examples/make_v1.rs` 是真实 v1 写入入口。清单先写不可变的 `manifests/manifest-*.txt`，再以原子替换更新 `CURRENT`。生产 API 的 `FaultPoint` 只暴露稳定的发布边界，便于验证段已落盘但清单未推进、清单已落盘但指针未切换、以及清单推进后进程停止的恢复结果。

## CURRENT 丢失后的恢复

`CURRENT` 丢失或写坏时，目录里仍保留各代清单。`segmentlex recover INDEX` 先只读扫描：逐代校验段文件与删除视图、列出发布证据，并给出唯一候选；`segmentlex recover INDEX --apply N` 在明确确认后恢复。只有段文件可验证、删除视图一致、且曾成功发布的版本才可选——发布证据是 `CURRENT` 指向该代（其 rename 完成即代表该代及更早各代都已发布），或存在更晚的完好清单（写出它的进程必然先完成了更早各代的发布）。看似完整但从未发布的链顶清单不会被启用；候选无法唯一确认时保持现状并列出证据。指针切换与发布路径共用一把文件锁，确认期间若有其他进程发布了新代，恢复会放弃而不是覆盖；恢复后查询与高亮与所选版本完全一致。库入口是 `recover::inspect` 与 `recover::apply`。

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

