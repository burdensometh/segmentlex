# SegmentLex

SegmentLex 是一个小型、可嵌入、无第三方运行依赖的全文索引。它把文档写入不可变段，保存字段内词位、原文 UTF-8 偏移和字段长度；目录代负责原子发布、删除视图与固定快照；查询支持词项、字段、前缀、布尔和短语；BM25 只使用当前快照的活文档统计；合并把活文档重写为新段并通过单次清单切换发布。每个段还派生一份块级分数上界索引，用于在 Top-K 搜索时跳过不可能上榜的文档块。

## 快速演示

```bash
cargo run -- demo /tmp/segmentlex-demo
cargo run -- query /tmp/segmentlex-demo 'body:"term positions" OR title:merge'
cargo run -- merge /tmp/segmentlex-demo
```

库入口是 `Catalog`、`IndexWriter`、`Snapshot::search` 和 `merge::Merger`。`Snapshot` 固定创建时的清单和 tombstone，后续删除不会改变旧快照。结果先按 BM25 降序、再按稳定文档键排序；高亮范围始终是原始字段 UTF-8 字节范围。

## 持久格式与故障边界

`segments/*.slx` 是带魔数的长度前缀二进制文件。v1 使用绝对位置，v2 使用首位置加差分位置；两者由同一生产读取器校验文档序、位置序和偏移数量。`examples/make_v1.rs` 是真实 v1 写入入口。清单先写不可变的 `manifests/manifest-*.txt`，再以原子替换更新 `CURRENT`。生产 API 的 `FaultPoint` 只暴露稳定的发布边界，便于验证段已落盘但清单未推进、以及清单推进后进程停止的恢复结果。

## 查询语法

- `rust`：所有字段的词项。
- `title:rust`：字段词项。
- `body:"term positions"`：字段内精确短语。
- `pre*`：有界词典前缀展开。
- `a AND b`、`a OR b`、`NOT a` 和括号。相邻主表达式等价于 `AND`。

输入文档的 key 和字段名不可为空，同批 key、同文档字段名必须唯一。当前基线有意不提供在线 schema 变更、同义词图和游标持久化；这些是冻结源码上的独立扩展空间。

## 块级分数上界与提前停止

取前十条时，引擎不再对每个候选都计算完整 BM25，而是按文档序号把每个段切成固定宽度（32）的块，并为每个 posting list 记录块内分数组件极值：最大/最小词频、字段长度最小/最大值。查询时 `query::BoundTree` 递归为词项、短语、前缀、AND、OR 和 NOT 组合出每块的分数上界 `upper` 与候选掩码 `present`：

- 上界与精确分使用同一 BM25 公式，只把逐文档值替换为块内极值，因此覆盖字段 boost（含负 boost 的反向极值）、词频饱和、字段长度归一以及多分支合分；
- 块按上界降序处理，全局 Top-K 堆按「分数降序、稳定文档 key 升序」维护；当某块的 `(upper, 块内最小 key)` 不可能超过当前第 K 名时整块跳过，块内文档不做完整评分，也不构造高亮；
- 块上界是不可变段内容的派生数据，不写入磁盘，旧 v1/v2 段在加载时同样获得该索引；IDF、全局文档频率、平均字段长度、删除视图等查询期量全部取自当前快照，所以删除和混合段统计不会让上界失真；
- `query::execute_profiled` 返回 `SearchProfile`（总块数、不可达块、阈值剪枝块、完整评分数等），可直接验证剪枝效果。上界有效性由单元测试和端到端测试断言：每个存活块的上界都不小于块内任一文档的精确分，剪枝前后结果、分数与高亮逐项一致。

## 验证

```bash
cargo test --all-targets
cargo run --example make_v1 -- fixtures/legacy-v1.slx
cargo run -- demo /tmp/segmentlex-demo
```

