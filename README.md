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

`segments/*.slx` 是带魔数的长度前缀二进制文件。v1 使用绝对位置，v2 使用首位置加差分位置；v3 在 v2 布局上追加该段写入时的同义词图版本，无同义词的段仍写为 v2，旧读取器面对的字节布局不变。三者由同一生产读取器校验文档序、位置序和偏移数量。`examples/make_v1.rs` 是真实 v1 写入入口。清单先写不可变的 `manifests/manifest-*.txt`，再以原子替换更新 `CURRENT`。生产 API 的 `FaultPoint` 只暴露稳定的发布边界，便于验证段已落盘但清单未推进、以及清单推进后进程停止的恢复结果。

## 版本化同义词图

`analysis::synonym` 提供按版本注册的同义词图（`SynonymGraph` / `SynonymRegistry`）。规则是对称的：`dog ⇔ [domestic, canine]` 同时支持单词展开成多词短语、以及多词短语收缩回单词；多词规则也可以出现在更长短语的中间（`from nyc this` ⇔ `from new york this`）。

- **写入时盖章**：`Catalog::register_synonyms` 注册图，`Catalog::set_synonym_version` 选择后续新段使用的版本（0 表示无同义词）。每个段把当时的版本号持久化进段头；旧段永远按写入时的规则查询，切换版本不回溯改写历史段。
- **查询时按段重写**：`SearchOptions.synonyms` 携带注册表，执行器对每个段用该段自己的版本重写表达式（`analysis::apply_synonyms`）。重写只产生同一字段内的词项或短语候选，短语仍走真实位置 posting 的严格递增匹配，因此短语查询不会跨字段，也不可能借展开产生倒退位置；前缀查询不参与同义词展开。
- **只信原文**：索引不写入任何合成词位。同义词命中的评分使用真实命中 posting 的词频和全快照文档频率，高亮始终是原始字段 UTF-8 字节范围，`matched_terms` 只包含文档中真实出现的词。
- **跨段去重**：同一文档键在一次搜索中只返回一次；跨段证据按（字段，词）合并频次后统一计算 BM25。合并（merge）按当前规则重写为新段并盖新版本章。

同义词注册表是会话内对象：重新打开目录后需要重新注册图，段中只保存版本号；短语候选枚举有界（`MAX_PHRASE_PATHS`），字面路径始终优先保留。

## 查询语法

- `rust`：所有字段的词项。
- `title:rust`：字段词项。
- `body:"term positions"`：字段内精确短语。
- `pre*`：有界词典前缀展开。
- `a AND b`、`a OR b`、`NOT a` 和括号。相邻主表达式等价于 `AND`。

输入文档的 key 和字段名不可为空，同批 key、同文档字段名必须唯一。当前基线有意不提供在线 schema 变更、游标持久化和 Top-K 上界剪枝；这些是冻结源码上的独立扩展空间。

## 验证

```bash
cargo test --all-targets
cargo run --example make_v1 -- fixtures/legacy-v1.slx
cargo run -- demo /tmp/segmentlex-demo
```

